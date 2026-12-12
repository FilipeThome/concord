//! Merge-time validation.
//!
//! Admission is a prediction; this is the proof. For a branch about to land,
//! [`verify`] classifies what it really changed, audits that against the
//! granted write set, cross-checks both sides of the merge for semantic
//! conflicts git cannot see, selects the tests to run and checks the fencing
//! token. Nothing here edits a file or the work tree.

use anyhow::{Context, Result};
use concord_core::{ChangeKind, EdgeKind, Policy, SymbolKey, SymbolKind, impact_closure};
use concord_graph::{Graph, SymbolChange, diff, flyway_key, flyway_version, git};
use concord_store::{Coordinator, LeaseRecord, LeaseStore, Woken};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

/// Supplies the graph of a git tree (built or cached by the caller).
pub type GraphSource<'a> = dyn FnMut(&str) -> Result<Arc<Graph>> + 'a;

/// Input of [`verify`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerifyRequest {
    /// Branch or commit about to be merged.
    pub branch: String,
    /// Branch it merges into.
    pub target: String,
    /// Lease the branch was written under. Without one every write is
    /// undeclared.
    #[serde(default)]
    pub lease: Option<String>,
    /// Fencing token of that lease.
    #[serde(default)]
    pub token: Option<u64>,
    /// Release the lease when the check passes.
    #[serde(default)]
    pub release: bool,
    /// Run the selected tests through `verify.test_command`.
    #[serde(default)]
    pub run_tests: bool,
}

/// A change made outside the granted write set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndeclaredWrite {
    pub symbol: SymbolKey,
    pub change: ChangeKind,
    /// Agent of the lease the branch was verified against, if any.
    pub agent: Option<String>,
    pub reason: String,
}

/// What kind of semantic conflict was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// A contract changed on one side; a caller was added or modified on the
    /// other.
    StaleCaller,
    /// A symbol was deleted or renamed on one side; the other side references it.
    LiveReference,
    /// A reference written on one side does not resolve in the merge result.
    UnresolvedReference,
    /// Both sides added a migration with the same version.
    DuplicateMigration,
}

/// A conflict that merges cleanly in git but breaks the result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticConflict {
    pub kind: ConflictKind,
    /// The symbol whose contract changed or which disappeared.
    pub symbol: SymbolKey,
    /// `branch` or `target`: the side that changed `symbol`.
    pub changed_by: String,
    /// The symbol on the other side that depends on it.
    pub dependent: SymbolKey,
    pub dependent_file: String,
    pub edge: EdgeKind,
    pub confidence: f64,
    pub explanation: String,
}

/// Result of [`verify`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerifyReport {
    /// False when the merge must not proceed.
    pub ok: bool,
    /// Why `ok` is false.
    pub failures: Vec<String>,
    pub branch_commit: String,
    pub target_commit: String,
    pub merge_base: String,
    /// Every symbol the branch changed since the merge base.
    pub changes: Vec<SymbolChange>,
    pub undeclared_writes: Vec<UndeclaredWrite>,
    pub semantic_conflicts: Vec<SemanticConflict>,
    /// Files git cannot merge; they are excluded from the semantic check.
    pub textual_conflicts: Vec<String>,
    /// Test classes whose subjects lie in either side's impact closure.
    pub tests: Vec<String>,
    /// Test classes that cover a changed symbol and do not exist after the
    /// merge. With `run_tests` they fail the check unless the lease declared
    /// their removal: a branch must not pass its tests by deleting them.
    pub removed_tests: Vec<String>,
    /// Argument vector that runs them, when a runner is configured.
    pub test_command: Option<Vec<String>>,
    /// Exit code of the test run, when `run_tests` was set.
    pub test_exit_code: Option<i32>,
    pub fencing_error: Option<String>,
    pub released: bool,
    pub woken: Vec<Woken>,
}

/// Result of checking staged changes in the commit hook.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StagedReport {
    pub ok: bool,
    pub failures: Vec<String>,
    pub changes: Vec<SymbolChange>,
    pub undeclared_writes: Vec<UndeclaredWrite>,
    pub fencing_error: Option<String>,
}

/// Child to containers, over all the graphs. A key declared in several files
/// (a migration version, a build dependency) has several containers.
type Parents<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;

fn parents_of<'a>(graphs: &[&'a Graph]) -> Parents<'a> {
    let mut out = Parents::new();
    for g in graphs {
        for (container, children) in g.index.all_children() {
            for child in children {
                out.entry(child).or_default().insert(container);
            }
        }
    }
    out
}

/// The symbol itself, then every class and file that encloses it, nearest
/// first.
fn ancestry(key: &str, parents: &Parents) -> Vec<SymbolKey> {
    let mut out = vec![key.to_string()];
    let mut next = 0;
    while next < out.len() {
        for parent in parents.get(out[next].as_str()).into_iter().flatten() {
            if !out.iter().any(|k| k == parent) {
                out.push(parent.to_string());
            }
        }
        next += 1;
    }
    out
}

/// Changes that are not merely the echo of a nested change: a class or file
/// whose only difference is a changed member is left out.
fn leaf_changes<'a>(
    changes: &'a [SymbolChange],
    containers: &Parents,
    before: &Graph,
) -> Vec<&'a SymbolChange> {
    let mut parents: BTreeSet<SymbolKey> = BTreeSet::new();
    for c in changes {
        for key in std::iter::once(&c.symbol).chain(&c.new_symbol) {
            parents.extend(ancestry(key, containers).into_iter().skip(1));
        }
    }
    let deleted: BTreeSet<&str> = changes
        .iter()
        .filter(|c| c.change == ChangeKind::Delete)
        .map(|c| c.symbol.as_str())
        .collect();
    // A file that gains or loses symbols is likewise an echo, whatever its
    // own change kind (a new file holding a declared new class). A file that
    // goes away is an echo only when everything in it was deleted with it:
    // when its symbols live on elsewhere they were moved, and the removal of
    // the file is a change of its own.
    let echo = |c: &SymbolChange| {
        if c.symbol.starts_with("file:") {
            !c.change.removes()
                || before
                    .index
                    .children(&c.symbol)
                    .iter()
                    .all(|k| deleted.contains(k.as_str()))
        } else {
            c.change == ChangeKind::Body
        }
    };
    changes
        .iter()
        .filter(|c| !(echo(c) && parents.contains(&c.symbol)))
        .collect()
}

/// Scope audit: compares the actual writes with the granted write set.
///
/// A change is covered in one of two ways.
///
/// By a grant on the symbol or on its class. A contract change needs a
/// `contract`, `delete` or `rename` grant; a delete or rename of the symbol
/// needs `delete` or `rename` on it, or `contract` on its class. The grant is
/// reached through the classes the symbol had before the change. A key
/// declared in several files is never covered this way.
///
/// Otherwise by grants on files, and then on every file involved: each file
/// that gained the symbol needs a grant of any kind (`add` for a new file),
/// and each file that held it before and was edited or lost it needs a grant
/// as strong as the change (`delete` or `rename` when the file is gone). So
/// moving a class into a new file does not cover what was done to it, and a
/// key declared in several files (a build dependency, a class name used by
/// two modules) is not covered by the grant on one of them when another was
/// written too.
///
/// In both cases a renamed symbol that lands in another file needs a grant
/// on that file.
///
/// With no lease every change is undeclared.
pub fn audit(
    changes: &[SymbolChange],
    before: &Graph,
    after: &Graph,
    lease: Option<&LeaseRecord>,
) -> Vec<UndeclaredWrite> {
    let was_in = parents_of(&[before]);
    let is_in = parents_of(&[after]);
    let containers = parents_of(&[after, before]);
    let changed: BTreeSet<&str> = changes.iter().map(|c| c.symbol.as_str()).collect();
    // Old file to new file, for renamed files.
    let renamed: BTreeMap<&str, &str> = changes
        .iter()
        .filter(|c| c.change == ChangeKind::Rename && c.symbol.starts_with("file:"))
        .filter_map(|c| Some((c.symbol.as_str(), c.new_symbol.as_deref()?)))
        .collect();
    let agent = lease.map(|l| l.agent.clone());
    let mut out = Vec::new();
    for c in leaf_changes(changes, &containers, before) {
        let report = |reason: String| UndeclaredWrite {
            symbol: c.symbol.clone(),
            change: c.change,
            agent: agent.clone(),
            reason,
        };
        let Some(lease) = lease else {
            out.push(report("no lease was presented".into()));
            continue;
        };
        let strong = c.change.changes_contract();
        let grant = |k: &SymbolKey| lease.resolved.writes.get(k).copied();
        // What a grant must be to cover this change. On the symbol itself a
        // delete or rename needs `delete` or `rename`: `contract` promises
        // the name stays. On a class or file that contains it, `contract` is
        // enough, because losing a member is a contract change of the
        // container. A file that goes away needs `delete` or `rename` too.
        let enough = |k: &SymbolKey, kind: ChangeKind| {
            if !strong {
                true
            } else if (*k == c.symbol && c.change.removes()) || !after.index.contains(k) {
                kind.removes()
            } else {
                kind.changes_contract()
            }
        };
        let is_file = |k: &SymbolKey| k.starts_with("file:");
        let old = ancestry(&c.symbol, &was_in);
        let new = if after.index.contains(&c.symbol) {
            ancestry(&c.symbol, &is_in)
        } else {
            Vec::new()
        };
        let files_before: Vec<&SymbolKey> = old.iter().filter(|k| is_file(k)).collect();
        let files_after: Vec<&SymbolKey> = new.iter().filter(|k| is_file(k)).collect();

        // A grant on the symbol or its class. Not for a key declared in
        // several files (a build dependency, a class name used by two
        // modules): a grant on the key does not say which file is written,
        // so those are covered through their files only.
        let shared = files_before.len().max(files_after.len()) > 1;
        let by_symbol = !shared
            && old
                .iter()
                .chain(if strong { &[][..] } else { &new[..] })
                .filter(|k| !is_file(k))
                .any(|k| grant(k).is_some_and(|kind| enough(k, kind)));

        // Grants on files: every file involved must carry one.
        // An existing file with no change of its own gained nothing: it
        // only shares the name (the same class in another module).
        let gained = files_after.iter().filter(|f| {
            !files_before.contains(f) && (!before.index.contains(f) || changed.contains(f.as_str()))
        });
        let held = files_before
            .iter()
            .filter(|f| !files_after.contains(f) || changed.contains(f.as_str()));
        let mut missing: Option<&SymbolKey> = gained
            .clone()
            .find(|f| grant(f).is_none())
            .or_else(|| {
                held.clone()
                    .find(|f| !grant(f).is_some_and(|kind| enough(f, kind)))
            })
            .copied();
        let by_files = missing.is_none() && (gained.count() + held.count()) > 0;

        // A renamed symbol may land in another file. That file is written:
        // it needs a grant, unless it is the new name of the symbol's own
        // file.
        let landing: Option<SymbolKey> = match &c.new_symbol {
            Some(to) if c.change == ChangeKind::Rename && !is_file(&c.symbol) => {
                ancestry(to, &is_in).into_iter().find(|f| {
                    is_file(f)
                        && !files_before.contains(&f)
                        && grant(f).is_none()
                        && !files_before
                            .iter()
                            .any(|old| renamed.get(old.as_str()) == Some(&f.as_str()))
                })
            }
            _ => None,
        };
        if (by_symbol || by_files) && landing.is_none() {
            continue;
        }
        if by_symbol || by_files {
            missing = landing.as_ref();
        }

        let change = c.change.as_str();
        let declared = old
            .iter()
            .chain(&new)
            .find_map(|k| grant(k).map(|kind| (k, kind)));
        out.push(report(match (missing, declared) {
            (Some(file), _) if grant(file).is_some() => format!(
                "declared `{}` on {file}, but the change is `{change}`",
                grant(file).map_or("", ChangeKind::as_str)
            ),
            (Some(file), Some(_)) => format!(
                "{file} was written too and is not in the write set of lease {}",
                lease.lease_id
            ),
            (None, Some((via, kind))) => format!(
                "declared `{}` on {via}, but the change is `{change}`",
                kind.as_str()
            ),
            _ => format!("not in the write set of lease {}", lease.lease_id),
        }));
    }
    out
}

/// Keys a side touched: old keys, and new keys of renames and re-signatures.
fn touched(changes: &[SymbolChange]) -> BTreeSet<&SymbolKey> {
    changes
        .iter()
        .flat_map(|c| std::iter::once(&c.symbol).chain(&c.new_symbol))
        .collect()
}

struct Side<'a> {
    name: &'static str,
    graph: &'a Graph,
    changes: &'a [SymbolChange],
}

/// Semantic cross-check of one direction: `changer` changed contracts,
/// `other` wrote code against the old ones.
fn cross_check(
    changer: &Side,
    other: &Side,
    merged: &Graph,
    conflicted: &BTreeSet<&str>,
    out: &mut Vec<SemanticConflict>,
) {
    let theirs = touched(other.changes);
    let ours = touched(changer.changes);
    let file_of = |key: &str| {
        other
            .graph
            .index
            .get(key)
            .map(|s| s.file.clone())
            .unwrap_or_default()
    };
    let seen = |out: &Vec<SemanticConflict>, dep: &str, sym: &str| {
        out.iter().any(|c| c.dependent == dep && c.symbol == sym)
    };

    for change in changer
        .changes
        .iter()
        .filter(|c| c.change.changes_contract())
    {
        if other
            .graph
            .index
            .get(&change.symbol)
            .is_none_or(|s| s.sym.kind == SymbolKind::File)
        {
            continue;
        }
        for (dep, edge, confidence) in other.graph.dependents_of(&change.symbol) {
            let file = file_of(&dep);
            // Only callers the other side added or modified, and that this
            // side did not itself update.
            if !theirs.contains(&dep)
                || ours.contains(&dep)
                || conflicted.contains(file.as_str())
                || seen(out, &dep, &change.symbol)
            {
                continue;
            }
            let (kind, what) = if change.change.removes() {
                (
                    ConflictKind::LiveReference,
                    format!("{} was {}d", change.symbol, change.change.as_str()),
                )
            } else {
                (
                    ConflictKind::StaleCaller,
                    format!("the contract of {} changed", change.symbol),
                )
            };
            out.push(SemanticConflict {
                kind,
                symbol: change.symbol.clone(),
                changed_by: changer.name.into(),
                dependent: dep.clone(),
                dependent_file: file,
                edge,
                confidence,
                explanation: format!(
                    "{what} on {}; {dep} on {} {} it and was written against the old version",
                    changer.name,
                    other.name,
                    edge.as_str()
                ),
            });
        }
    }

    // Every reference the other side wrote must still have a target.
    for dep in theirs {
        let file = file_of(dep);
        if conflicted.contains(file.as_str()) || !merged.index.contains(dep) {
            continue;
        }
        for (to, edge, confidence) in other.graph.dependencies_of(dep) {
            if merged.index.contains(&to) || seen(out, dep, &to) {
                continue;
            }
            out.push(SemanticConflict {
                kind: ConflictKind::UnresolvedReference,
                symbol: to.clone(),
                changed_by: changer.name.into(),
                dependent: dep.clone(),
                dependent_file: file.clone(),
                edge,
                confidence,
                explanation: format!(
                    "{dep} on {} {} {to}, which does not exist in the merge result",
                    other.name,
                    edge.as_str()
                ),
            });
        }
    }
}

/// Files per Flyway version in a graph.
/// Migration files by (directory, version). One version in two directories
/// is a normal layout: one directory per database vendor, or per service.
fn migrations(g: &Graph) -> BTreeMap<(String, String), Vec<String>> {
    let mut out: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for s in g.index.iter().filter(|s| s.sym.kind == SymbolKind::File) {
        if let Some(version) = flyway_version(&s.file) {
            let dir = s.file.rsplit_once('/').map_or("", |(d, _)| d).to_string();
            out.entry((dir, version)).or_default().push(s.file.clone());
        }
    }
    out
}

/// Two migration files with one version in one directory merge cleanly in
/// git (different names) and then fail at start-up. Reported unless the target already had
/// the duplicate.
fn duplicate_migrations(target: &Graph, merged: &Graph, out: &mut Vec<SemanticConflict>) {
    let before = migrations(target);
    for (key, files) in migrations(merged) {
        if files.len() < 2 || before.get(&key).is_some_and(|f| f.len() >= files.len()) {
            continue;
        }
        let known = before.get(&key).cloned().unwrap_or_default();
        let (dir, version) = key;
        let added = files
            .iter()
            .find(|f| !known.contains(f))
            .unwrap_or(&files[1]);
        out.push(SemanticConflict {
            kind: ConflictKind::DuplicateMigration,
            symbol: flyway_key(added, &version),
            changed_by: "branch".into(),
            dependent: format!("file:{added}"),
            dependent_file: added.clone(),
            edge: EdgeKind::References,
            confidence: 1.0,
            explanation: format!(
                "migration version {version} is defined by {} files in `{dir}` after the merge: {}",
                files.len(),
                files.join(", ")
            ),
        });
    }
}

/// Tests that cover the changes.
struct Selection {
    /// Test classes to run: they exist after the merge.
    run: Vec<String>,
    /// Covering test classes that do not exist after the merge, each with
    /// the keys through which a lease can declare the removal: the test, its
    /// class and its file.
    removed: BTreeMap<String, BTreeSet<SymbolKey>>,
}

/// Selects the tests that reach a changed symbol directly, or a contract
/// change through the impact closure, in the base or merged graph (`graphs`,
/// the merged one last).
fn select_tests(all: &[&SymbolChange], graphs: &[&Graph], policy: &Policy) -> Selection {
    let mut run = BTreeSet::new();
    let mut removed: BTreeMap<String, BTreeSet<SymbolKey>> = BTreeMap::new();
    let merged = graphs.last().copied();
    for g in graphs {
        let present = |k: &&SymbolKey| g.index.contains(k);
        let changed: Vec<&SymbolKey> = all
            .iter()
            .flat_map(|c| std::iter::once(&c.symbol).chain(&c.new_symbol))
            .filter(present)
            .collect();
        let origins: Vec<SymbolKey> = all
            .iter()
            .filter(|c| c.change.changes_contract())
            .flat_map(|c| std::iter::once(&c.symbol).chain(&c.new_symbol))
            .filter(present)
            .cloned()
            .collect();
        let mut reached: BTreeSet<SymbolKey> =
            impact_closure(*g, &origins, policy.max_hops, policy.min_confidence)
                .into_keys()
                .collect();
        for k in changed {
            reached.insert(k.clone());
            reached.extend(g.dependents_of(k).into_iter().map(|(dep, _, _)| dep));
        }
        for k in reached {
            let Some(s) = g
                .index
                .get(&k)
                .filter(|s| s.sym.is_test && s.sym.kind != SymbolKind::File)
            else {
                continue;
            };
            let class = g.index.enclosing_class(&k);
            let name = class.map_or(&s.sym.fqn, |c| &c.sym.fqn).clone();
            if merged.is_some_and(|m| m.index.contains(&k)) {
                run.insert(name);
            } else {
                let via = removed.entry(name).or_default();
                via.insert(k.clone());
                via.extend(class.map(|c| c.sym.key.clone()));
                via.insert(format!("file:{}", s.file));
            }
        }
    }
    Selection {
        run: run.into_iter().collect(),
        removed,
    }
}

fn policy_at(repo: &Path, rev: &str) -> Result<Policy> {
    // Policy always comes from the target branch: a branch under
    // verification must not be able to relax its own check.
    match git::show_file(repo, rev, "concord.toml")? {
        Some(text) => Policy::from_toml(&text).with_context(|| format!("concord.toml at {rev}")),
        None => Ok(Policy::default()),
    }
}

/// Merge-time validation of `req.branch` against `req.target`.
pub fn verify<S: LeaseStore>(
    repo: &Path,
    req: &VerifyRequest,
    graphs: &mut GraphSource,
    coordinator: &mut Coordinator<S>,
    now: i64,
) -> Result<VerifyReport> {
    let branch = git::resolve_commit(repo, &req.branch)?;
    let target = git::resolve_commit(repo, &req.target)?;
    let base = git::merge_base(repo, &target, &branch)?;
    let policy = policy_at(repo, &target)?;
    let mut graph_of = |rev: &str| -> Result<Arc<Graph>> { graphs(&git::tree_of(repo, rev)?) };
    let (g_base, g_branch, g_target) = (graph_of(&base)?, graph_of(&branch)?, graph_of(&target)?);

    let mut report = VerifyReport {
        branch_commit: branch.clone(),
        target_commit: target.clone(),
        merge_base: base,
        ..Default::default()
    };
    report.changes = diff(&g_base, &g_branch);
    let target_changes = diff(&g_base, &g_target);

    // Scope audit and fencing against the presented lease.
    let lease = match &req.lease {
        Some(id) => match coordinator.lease(id, now) {
            Ok(l) => Some(l),
            Err(e) => {
                report.fencing_error = Some(e.to_string());
                None
            }
        },
        None => None,
    };
    report.undeclared_writes = audit(&report.changes, &g_base, &g_branch, lease.as_ref());
    if let Some(l) = &lease {
        let symbols: BTreeSet<SymbolKey> = touched(&report.changes).into_iter().cloned().collect();
        let checked = match req.token {
            Some(token) => coordinator
                .check_fencing(&l.lease_id, token, &symbols, now)
                .map_err(|e| e.to_string()),
            None => Err("a lease was presented without its fencing token".to_string()),
        };
        report.fencing_error = checked.err();
    }

    // Trial merge in memory, then the semantic cross-check on its result.
    let merge = git::merge_tree(repo, &target, &branch)?;
    let g_merged = graphs(&merge.tree)?;
    report.textual_conflicts = merge.conflicts.clone();
    let conflicted: BTreeSet<&str> = merge.conflicts.iter().map(String::as_str).collect();
    let on_branch = Side {
        name: "branch",
        graph: &g_branch,
        changes: &report.changes,
    };
    let on_target = Side {
        name: "target",
        graph: &g_target,
        changes: &target_changes,
    };
    let mut conflicts = Vec::new();
    cross_check(
        &on_target,
        &on_branch,
        &g_merged,
        &conflicted,
        &mut conflicts,
    );
    cross_check(
        &on_branch,
        &on_target,
        &g_merged,
        &conflicted,
        &mut conflicts,
    );
    duplicate_migrations(&g_target, &g_merged, &mut conflicts);
    report.semantic_conflicts = conflicts;

    // Targeted re-verification.
    let both: Vec<&SymbolChange> = report.changes.iter().chain(&target_changes).collect();
    let selection = select_tests(&both, &[&g_base, &g_merged], &policy);
    report.tests = selection.run;
    report.removed_tests = selection.removed.keys().cloned().collect();
    if req.run_tests {
        let declared = |k: &SymbolKey| {
            lease
                .as_ref()
                .and_then(|l| l.resolved.writes.get(k))
                .is_some_and(|kind| kind.removes())
        };
        let silent: Vec<&str> = selection
            .removed
            .iter()
            .filter(|(_, via)| !via.iter().any(declared))
            .map(|(name, _)| name.as_str())
            .collect();
        if !silent.is_empty() {
            report.failures.push(format!(
                "tests covering the change no longer exist and their removal was not \
                 declared: {}",
                silent.join(", ")
            ));
        }
    }
    report.test_command = policy.verify.test_argv(&report.tests);
    if req.run_tests
        && !report.tests.is_empty()
        && let Some(argv) = &report.test_command
    {
        // Argument vector, no shell: test names can never be interpreted.
        // The runner gets no stdin and its output goes to stderr: stdout
        // carries the JSON report, and under MCP the protocol stream.
        let status = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(repo)
            .stdin(Stdio::null())
            .stdout(Stdio::from(std::io::stderr()))
            .status();
        report.test_exit_code = Some(
            status
                .with_context(|| format!("cannot run test command `{}`", argv[0]))?
                .code()
                .unwrap_or(-1),
        );
    }

    if !report.textual_conflicts.is_empty() {
        report.failures.push(format!(
            "{} file(s) with textual conflicts",
            report.textual_conflicts.len()
        ));
    }
    if !report.semantic_conflicts.is_empty() {
        report.failures.push(format!(
            "{} semantic conflict(s)",
            report.semantic_conflicts.len()
        ));
    }
    if let Some(e) = &report.fencing_error {
        report.failures.push(e.clone());
    }
    if policy.strict && !report.undeclared_writes.is_empty() {
        report.failures.push(format!(
            "{} undeclared write(s) under strict policy",
            report.undeclared_writes.len()
        ));
    }
    if report.test_exit_code.is_some_and(|c| c != 0) {
        report.failures.push("selected tests failed".into());
    }
    report.ok = report.failures.is_empty();

    if report.ok
        && req.release
        && let Some(l) = &lease
    {
        report.woken = coordinator.release(&l.lease_id, &policy, now)?;
        report.released = true;
    }
    Ok(report)
}

/// Commit-hook check: staged changes against the presented lease.
///
/// `head` and `staged` are the graphs of `HEAD` and of the index. The audit
/// compares the two directly: `before` is `HEAD`, the state the index was
/// derived from, and `after` is what the commit will contain. No merge base
/// is involved; the comparison with the target branch is `verify`'s job.
/// Undeclared writes fail only under strict policy; a fencing error always
/// fails.
pub fn check_staged<S: LeaseStore>(
    head: &Graph,
    staged: &Graph,
    lease: Option<(&str, Option<u64>)>,
    coordinator: &mut Coordinator<S>,
    policy: &Policy,
    now: i64,
) -> Result<StagedReport> {
    let mut report = StagedReport {
        changes: diff(head, staged),
        ..Default::default()
    };
    let mut record = None;
    if let Some((id, token)) = lease {
        let symbols: BTreeSet<SymbolKey> = touched(&report.changes).into_iter().cloned().collect();
        let checked = match token {
            Some(t) => coordinator
                .check_fencing(id, t, &symbols, now)
                .map_err(|e| e.to_string()),
            None => Err("CONCORD_LEASE is set without CONCORD_TOKEN".to_string()),
        };
        report.fencing_error = checked.err();
        record = coordinator.lease(id, now).ok();
    }
    report.undeclared_writes = audit(&report.changes, head, staged, record.as_ref());
    if let Some(e) = &report.fencing_error {
        report.failures.push(e.clone());
    }
    if policy.strict && !report.undeclared_writes.is_empty() {
        report.failures.push(format!(
            "{} undeclared write(s) under strict policy",
            report.undeclared_writes.len()
        ));
    }
    report.ok = report.failures.is_empty();
    Ok(report)
}
