use anyhow::{Context, Result, anyhow, bail};
use concord_core::LanguagePin;
use concord_core::{
    ChangeKind, EdgeKind, GraphView, Intent, Mode, Policy, SymbolKey, SymbolKind, WriteDecl,
    impact_closure,
};
use concord_graph::{
    ArtifactsAdapter, BytesStore, Graph, LanguageAdapter, flyway_key, flyway_version, git,
    load_snapshot, prune,
};
use concord_lang_java::JavaAdapter;
use concord_lang_kotlin::KotlinAdapter;
use concord_packs::{Cache, Timeouts, adapters_for};
use concord_store::{
    Coordinator, DeclareOutcome, ExtendOutcome, GraphStore, LeaseState, SqliteGraphStore,
    SqliteLeaseStore, Woken,
};
use concord_verify::{StagedReport, VerifyReport, VerifyRequest, check_staged, verify};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// How this process runs language packs. Supplied by the program that opens
/// the repository, because only that program knows whether it can act as a
/// pack worker and which extractor it carries.
#[derive(Debug, Clone, Default)]
pub struct PackConfig {
    /// Program started as `<exe> pack-worker --name .. --grammar .. --tags ..`.
    /// `None`: this process cannot run packs, and a repository whose policy
    /// pins one is refused rather than indexed without it.
    pub worker_exe: Option<PathBuf>,
    /// Version of the extractor inside the worker. It is part of every pack
    /// fingerprint, so a new extractor never reuses cached facts.
    pub extractor_version: u32,
    pub timeouts: Timeouts,
}

/// The hand-written adapters, in priority order.
pub fn builtin_adapters() -> Vec<Box<dyn LanguageAdapter>> {
    vec![
        Box::new(KotlinAdapter),
        Box::new(JavaAdapter),
        Box::new(ArtifactsAdapter),
    ]
}

/// The built-in adapters followed by one adapter per pinned pack, or an
/// error: a repository that pins a pack is never indexed without it. No
/// worker is started here; each pack starts its own on its first file.
fn build_adapters(
    pins: &BTreeMap<String, LanguagePin>,
    cache: &Cache,
    packs: &PackConfig,
) -> Result<Vec<Box<dyn LanguageAdapter>>> {
    let mut adapters = builtin_adapters();
    if pins.is_empty() {
        return Ok(adapters);
    }
    let Some(worker_exe) = &packs.worker_exe else {
        let names: Vec<String> = pins.keys().map(|n| format!("`{n}`")).collect();
        bail!(
            "concord.toml pins language pack {}, but the pack worker is unavailable \
             in this process; run the `concord` command",
            names.join(", ")
        );
    };
    let pack_adapters = adapters_for(
        pins,
        cache,
        worker_exe,
        packs.extractor_version,
        packs.timeouts,
        &adapters,
    )?;
    adapters.extend(
        pack_adapters
            .into_iter()
            .map(|a| Box::new(a) as Box<dyn LanguageAdapter>),
    );
    Ok(adapters)
}

/// Lets `concord-graph` persist through `concord-store` without either crate
/// depending on the other.
struct Bridge(SqliteGraphStore);

impl BytesStore for Bridge {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.0.get(key)?)
    }
    fn put(&mut self, key: &str, value: &[u8]) -> Result<()> {
        Ok(self.0.put(key, value)?)
    }
    fn delete(&mut self, key: &str) -> Result<()> {
        Ok(self.0.delete(key)?)
    }
    fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self.0.keys(prefix)?)
    }
}

/// Snapshots by tree id: memory first (the long-lived MCP process stays
/// warm), then the on-disk cache, then a build from git. Warm graphs belong
/// to `adapters`: whoever replaces the adapters clears them.
struct Graphs {
    root: PathBuf,
    store: Bridge,
    /// In priority order: the first adapter that handles a path takes it.
    adapters: Vec<Box<dyn LanguageAdapter>>,
    warm: BTreeMap<String, Arc<Graph>>,
}

impl Graphs {
    fn at(&mut self, tree: &str) -> Result<Arc<Graph>> {
        if let Some(g) = self.warm.get(tree) {
            return Ok(g.clone());
        }
        let adapters: Vec<&dyn LanguageAdapter> = self.adapters.iter().map(|a| &**a).collect();
        let g = Arc::new(load_snapshot(&self.root, tree, &adapters, &mut self.store)?);
        self.warm.insert(tree.to_string(), g.clone());
        Ok(g)
    }
}

/// An opened repository: policy, lease coordinator and graph cache.
pub struct Repo {
    root: PathBuf,
    policy: Policy,
    /// Ref the policy is read from; `None` only before the first commit.
    policy_ref: Option<String>,
    /// Commit of `policy_ref` that `policy` and the adapters were read at.
    policy_commit: Option<String>,
    packs: PackConfig,
    /// Verified pack files, `<state dir>/languages`.
    pack_cache: Cache,
    coordinator: Coordinator<SqliteLeaseStore>,
    graphs: Graphs,
    /// Revision lookups without a git start per request.
    resolver: git::Resolver,
}

/// Result of `index`.
#[derive(Debug, Serialize, Deserialize)]
pub struct IndexReport {
    pub commit: String,
    pub tree: String,
    pub symbols: usize,
    pub edges: usize,
    /// Old snapshots removed from the cache.
    pub pruned: usize,
}

/// Input of `extend`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ExtendRequest {
    pub lease_id: String,
    #[serde(default)]
    pub writes: Vec<WriteDecl>,
    #[serde(default)]
    pub reads: Vec<String>,
}

/// Result of `heartbeat`.
#[derive(Debug, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    pub lease_id: String,
    pub expires_at: i64,
}

/// Result of `release`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReleaseResponse {
    pub lease_id: String,
    /// Queued intents granted because this lease went away.
    pub woken: Vec<Woken>,
}

/// One lease in `status`.
#[derive(Debug, Serialize, Deserialize)]
pub struct LeaseSummary {
    pub lease_id: String,
    pub agent: String,
    pub description: String,
    pub state: LeaseState,
    pub fencing_token: u64,
    pub expires_at: i64,
    pub base: String,
    pub writes: usize,
    pub reads: usize,
    pub closure: usize,
}

/// Result of `status`. Queued intents are re-checked with the policy current
/// at release time, from the resolution stored when they were declared.
#[derive(Debug, Serialize, Deserialize)]
pub struct StatusResponse {
    pub now: i64,
    pub active: Vec<LeaseSummary>,
    pub queued: Vec<LeaseSummary>,
}

/// What a `query` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryKind {
    /// Symbols a pattern matches.
    Resolve,
    /// Direct dependants.
    Callers,
    /// Direct dependencies.
    Callees,
    /// Impact closure, with paths and confidence.
    Closure,
    /// Who holds the symbol, and why.
    Holders,
}

/// Input of `query`.
#[derive(Debug, Serialize, Deserialize)]
pub struct QueryRequest {
    pub kind: QueryKind,
    /// Symbol pattern, as in an intent.
    pub symbol: String,
    /// Revision to answer at; defaults to `HEAD`.
    #[serde(default)]
    pub rev: Option<String>,
    /// Hop limit for `closure`; defaults to the policy's.
    #[serde(default)]
    pub hops: Option<usize>,
}

/// One row of a query answer.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct QueryRow {
    pub symbol: SymbolKey,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<SymbolKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// The matched symbol this row relates to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub of: Option<SymbolKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge: Option<EdgeKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    /// Rendered dependency path, for `closure`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// For `holders`: the lease, its agent and mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// Result of `query`.
#[derive(Debug, Serialize, Deserialize)]
pub struct QueryResponse {
    pub commit: String,
    /// Symbols the pattern matched.
    pub matched: Vec<SymbolKey>,
    pub rows: Vec<QueryRow>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Repo {
    /// Opens the repository containing `dir`.
    ///
    /// State lives in `.concord/` next to the repository's shared `.git`
    /// directory, so agents in different work trees of one repository share
    /// one lease table. `CONCORD_DIR` overrides the location.
    ///
    /// This process runs no language packs: a policy that pins one is an
    /// error. Use [`Repo::open_with`] to run them.
    pub fn open(dir: &Path) -> Result<Repo> {
        Repo::open_with(dir, PackConfig::default())
    }

    /// Opens the repository containing `dir`, as [`Repo::open`], with the
    /// language packs pinned at the policy ref run as `packs` says. A pinned
    /// pack that cannot run (no worker, files missing from the cache) makes
    /// this an error.
    pub fn open_with(dir: &Path, packs: PackConfig) -> Result<Repo> {
        git::check_version()?;
        let root = git::repo_root(dir)?;
        let state = state_dir_of(&root)?;
        let mut resolver = git::Resolver::new(&root)?;
        let policy_ref = select_policy_ref(&root)?;
        let policy_commit = match &policy_ref {
            Some(r) => Some(policy_commit(&mut resolver, r)?),
            None => None,
        };
        let policy = read_policy(&root, policy_ref.as_deref(), policy_commit.as_deref())?;
        let pack_cache = pack_cache_of(&state);
        let adapters = build_adapters(&policy.languages, &pack_cache, &packs)?;
        Ok(Repo {
            coordinator: Coordinator::new(SqliteLeaseStore::open(&state.join("leases.db"))?),
            graphs: Graphs {
                root: root.clone(),
                store: Bridge(SqliteGraphStore::open(&state.join("graph.db"))?),
                adapters,
                warm: BTreeMap::new(),
            },
            resolver,
            root,
            policy,
            policy_ref,
            policy_commit,
            packs,
            pack_cache,
        })
    }

    /// Policy from the committed `concord.toml` (see `select_policy_ref`),
    /// as of the last operation or [`Repo::refresh`].
    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// Re-reads the policy if the policy ref moved since it was last read,
    /// and rebuilds the adapters if the pinned language packs changed. Every
    /// operation calls this first.
    ///
    /// A failure changes nothing and is returned: the next call tries again,
    /// and no operation runs with a policy or adapters the ref no longer
    /// holds.
    pub fn refresh(&mut self) -> Result<()> {
        let (policy_ref, commit) = match &self.policy_ref {
            Some(r) => {
                let commit = policy_commit(&mut self.resolver, r)?;
                (Some(r.clone()), Some(commit))
            }
            // Without commits the work-tree file was read once; the first
            // commit decides the ref.
            None if self.resolver.commit_and_tree("HEAD").is_err() => (None, None),
            None => {
                let r = select_policy_ref(&self.root)?;
                let commit = match &r {
                    Some(r) => Some(policy_commit(&mut self.resolver, r)?),
                    None => None,
                };
                (r, commit)
            }
        };
        if policy_ref == self.policy_ref && commit == self.policy_commit {
            return Ok(());
        }
        let policy = read_policy(&self.root, policy_ref.as_deref(), commit.as_deref())?;
        // Same pins, same adapters: their warm graphs and running workers
        // stay valid, and the ref moves on every merge.
        if policy.languages != self.policy.languages {
            self.graphs.adapters =
                build_adapters(&policy.languages, &self.pack_cache, &self.packs)?;
            self.graphs.warm.clear();
        }
        self.policy = policy;
        self.policy_ref = policy_ref;
        self.policy_commit = commit;
        Ok(())
    }

    fn graph_at_rev(&mut self, rev: &str) -> Result<(String, String, Arc<Graph>)> {
        let (commit, tree) = self.resolver.commit_and_tree(rev)?;
        let graph = self.graphs.at(&tree)?;
        Ok((commit, tree, graph))
    }

    /// Builds or updates the graph for a revision (default `HEAD`) and prunes
    /// snapshots no lease refers to.
    pub fn index(&mut self, rev: Option<&str>) -> Result<IndexReport> {
        self.refresh()?;
        let (commit, tree, graph) = self.graph_at_rev(rev.unwrap_or("HEAD"))?;
        let mut keep = self.coordinator.referenced_trees()?;
        keep.push(tree.clone());
        let pruned = prune(&mut self.graphs.store, &keep)?;
        Ok(IndexReport {
            commit,
            tree,
            symbols: graph.index.len(),
            edges: graph.edge_count(),
            pruned,
        })
    }

    /// Submits an intent, resolved against the snapshot of its base commit.
    pub fn declare(&mut self, intent: &Intent) -> Result<DeclareOutcome> {
        self.refresh()?;
        if intent.agent.trim().is_empty() {
            bail!("intent.agent must not be empty");
        }
        let (_, tree, graph) = self.graph_at_rev(&intent.base)?;
        let mut intent = intent.clone();
        add_derived_writes(&mut intent.writes)?;
        Ok(self
            .coordinator
            .declare(&intent, &tree, &*graph, &self.policy, now())?)
    }

    /// Adds symbols to an active intent; the verdict covers the delta only.
    pub fn extend(&mut self, req: &ExtendRequest) -> Result<ExtendOutcome> {
        self.refresh()?;
        let lease = self.coordinator.lease(&req.lease_id, now())?;
        let graph = self.graphs.at(&lease.tree)?;
        let mut writes = req.writes.clone();
        add_derived_writes(&mut writes)?;
        Ok(self.coordinator.extend(
            &req.lease_id,
            &writes,
            &req.reads,
            &*graph,
            &self.policy,
            now(),
        )?)
    }

    /// Renews a lease.
    pub fn heartbeat(
        &mut self,
        lease_id: &str,
        ttl_seconds: Option<u64>,
    ) -> Result<HeartbeatResponse> {
        self.refresh()?;
        let expires_at = self
            .coordinator
            .heartbeat(lease_id, ttl_seconds, &self.policy, now())?;
        Ok(HeartbeatResponse {
            lease_id: lease_id.to_string(),
            expires_at,
        })
    }

    /// Ends an intent, merged or abandoned.
    pub fn release(&mut self, lease_id: &str) -> Result<ReleaseResponse> {
        self.refresh()?;
        let woken = self.coordinator.release(lease_id, &self.policy, now())?;
        Ok(ReleaseResponse {
            lease_id: lease_id.to_string(),
            woken,
        })
    }

    /// Merge-time validation. An empty target means the policy's default.
    pub fn verify(&mut self, req: &VerifyRequest) -> Result<VerifyReport> {
        self.refresh()?;
        let mut req = req.clone();
        if req.target.is_empty() {
            req.target = self.policy.verify.target.clone();
        }
        let graphs = &mut self.graphs;
        verify(
            &self.root,
            &req,
            &mut |tree| graphs.at(tree),
            &mut self.coordinator,
            now(),
        )
    }

    /// Active leases and the queue.
    pub fn status(&mut self) -> Result<StatusResponse> {
        self.refresh()?;
        let t = now();
        let mut out = StatusResponse {
            now: t,
            active: Vec::new(),
            queued: Vec::new(),
        };
        for l in self.coordinator.status(&self.policy, t)? {
            let summary = LeaseSummary {
                lease_id: l.lease_id,
                agent: l.agent,
                description: l.intent.description,
                state: l.state,
                fencing_token: l.fencing_token,
                expires_at: l.expires_at,
                base: l.intent.base,
                writes: l.resolved.writes.len(),
                reads: l.resolved.reads.len(),
                closure: l.resolved.closure.len(),
            };
            if summary.state == LeaseState::Queued {
                out.queued.push(summary)
            } else {
                out.active.push(summary)
            }
        }
        Ok(out)
    }

    /// Explains the graph: what a pattern matches, callers, callees, impact
    /// closure, or who holds a symbol.
    pub fn query(&mut self, req: &QueryRequest) -> Result<QueryResponse> {
        self.refresh()?;
        let (commit, _, graph) = self.graph_at_rev(req.rev.as_deref().unwrap_or("HEAD"))?;
        let matched = graph.resolve(&req.symbol);
        let describe = |key: &str| -> QueryRow {
            let s = graph.index.get(key);
            QueryRow {
                symbol: key.to_string(),
                kind: s.map(|s| s.sym.kind),
                file: s.map(|s| s.file.clone()),
                line: s.map(|s| s.sym.line),
                of: None,
                edge: None,
                confidence: None,
                path: None,
                lease_id: None,
                agent: None,
                mode: None,
                why: None,
            }
        };
        let mut rows = Vec::new();
        match req.kind {
            QueryKind::Resolve => rows.extend(matched.iter().map(|k| describe(k))),
            QueryKind::Callers | QueryKind::Callees => {
                for m in &matched {
                    let adjacent = if req.kind == QueryKind::Callers {
                        graph.dependents_of(m)
                    } else {
                        graph.dependencies_of(m)
                    };
                    for (other, edge, confidence) in adjacent {
                        rows.push(QueryRow {
                            of: Some(m.clone()),
                            edge: Some(edge),
                            confidence: Some(confidence),
                            ..describe(&other)
                        });
                    }
                }
            }
            QueryKind::Closure => {
                let hops = req.hops.unwrap_or(self.policy.max_hops);
                for (key, entry) in
                    impact_closure(&*graph, &matched, hops, self.policy.min_confidence)
                {
                    rows.push(QueryRow {
                        of: Some(entry.origin.clone()),
                        confidence: Some(entry.confidence),
                        path: Some(entry.path.render()),
                        ..describe(&key)
                    });
                }
            }
            QueryKind::Holders => {
                // A literal key (a symbol being added) has no graph entry.
                // A pattern that matched is not a key and is not looked up.
                let mut keys: BTreeSet<SymbolKey> = matched.iter().cloned().collect();
                if keys.is_empty() {
                    keys.insert(req.symbol.clone());
                }
                let t = now();
                let descriptions: BTreeMap<String, String> = self
                    .coordinator
                    .status(&self.policy, t)?
                    .into_iter()
                    .map(|l| (l.lease_id, l.intent.description))
                    .collect();
                for row in self.coordinator.holders(&keys, t)? {
                    let why = match (&row.origin, &row.path) {
                        (Some(origin), Some(path)) => {
                            format!("in the impact closure of {origin}: {}", path.render())
                        }
                        _ => descriptions.get(&row.lease_id).cloned().unwrap_or_default(),
                    };
                    rows.push(QueryRow {
                        confidence: Some(row.confidence),
                        lease_id: Some(row.lease_id.clone()),
                        agent: Some(row.agent.clone()),
                        mode: Some(row.mode),
                        why: Some(why),
                        ..describe(&row.symbol)
                    });
                }
            }
        }
        Ok(QueryResponse {
            commit,
            matched,
            rows,
        })
    }

    /// Commit-hook check of the staged changes against a lease.
    pub fn pre_commit(&mut self, lease: Option<&str>, token: Option<u64>) -> Result<StagedReport> {
        self.refresh()?;
        let head = match git::resolve_commit(&self.root, "HEAD") {
            Ok(commit) => self.graphs.at(&git::tree_of(&self.root, &commit)?)?,
            // First commit of a repository: everything is new.
            Err(_) => Arc::new(concord_graph::assemble("", &[])),
        };
        let staged = self.graphs.at(&git::staged_tree(&self.root)?)?;
        check_staged(
            &head,
            &staged,
            lease.map(|l| (l, token)),
            &mut self.coordinator,
            &self.policy,
            now(),
        )
    }

    /// Repository root.
    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Git config key naming the ref that `concord.toml` is read from.
const POLICY_REF_KEY: &str = "concord.policyRef";

/// Chooses the ref the policy, and with it the pinned language packs, is
/// read from.
///
/// Every agent must work under the same thresholds and the same adapters, so
/// `concord.toml` is read from one shared ref, never from an uncommitted edit
/// and never from whichever branch an agent has checked out. The ref is
/// `CONCORD_POLICY_REF`, or the git config key `concord.policyRef`, or
/// `main`, `master` or `origin/HEAD`, whichever exists first. In a
/// repository with none of these, the branch checked out at the first call
/// is recorded in `concord.policyRef`, which all work trees share. `None`
/// only in a repository without commits, which reads the work-tree file.
fn select_policy_ref(root: &Path) -> Result<Option<String>> {
    let resolves = |r: &str| git::resolve_commit(root, r).is_ok();
    let named = |source: &str, r: String| -> Result<Option<String>> {
        git::resolve_commit(root, &r).with_context(|| format!("{source}={r}"))?;
        Ok(Some(r))
    };
    let from_env = std::env::var("CONCORD_POLICY_REF")
        .ok()
        .filter(|r| !r.is_empty());
    Ok(if let Some(r) = from_env {
        named("CONCORD_POLICY_REF", r)?
    } else if let Some(r) = git::config_get(root, POLICY_REF_KEY)?.filter(|r| !r.is_empty()) {
        named(POLICY_REF_KEY, r)?
    } else if let Some(r) = ["main", "master", "origin/HEAD"]
        .into_iter()
        .find(|r| resolves(r))
    {
        Some(r.to_string())
    } else if !resolves("HEAD") {
        None
    } else if let Some(branch) = git::current_branch(root)? {
        Some(pin_policy_ref(root, &branch, PIN_ATTEMPTS)?)
    } else {
        bail!(
            "cannot tell which branch holds the policy: \
             run `git config {POLICY_REF_KEY} <branch>` or set CONCORD_POLICY_REF"
        );
    })
}

/// Concord's state directory for the repository whose root is `root`:
/// `CONCORD_DIR`, else `.concord/` beside the shared `.git` directory.
fn state_dir_of(root: &Path) -> Result<PathBuf> {
    Ok(match std::env::var_os("CONCORD_DIR") {
        Some(d) => PathBuf::from(d),
        None => {
            let common = git::common_dir(root)?;
            match common.parent() {
                Some(main) if common.file_name().is_some_and(|n| n == ".git") => {
                    main.join(".concord")
                }
                _ => common.join("concord"),
            }
        }
    })
}

/// The pack cache inside a state directory.
fn pack_cache_of(state: &Path) -> Cache {
    Cache::new(state.join("languages"))
}

/// The verified language-pack cache of the repository containing `dir`,
/// the one [`Repo::open_with`] reads pinned packs from. Opens no database.
pub fn pack_cache(dir: &Path) -> Result<Cache> {
    let root = git::repo_root(dir)?;
    Ok(pack_cache_of(&state_dir_of(&root)?))
}

/// The policy as committed on the policy ref of the repository containing
/// `dir`, the one [`Repo::open_with`] reads; the work-tree file only before
/// the first commit. Opens no database and builds no adapter, so it works
/// while a pinned pack is still missing from the cache.
pub fn committed_policy(dir: &Path) -> Result<Policy> {
    git::check_version()?;
    let root = git::repo_root(dir)?;
    let mut resolver = git::Resolver::new(&root)?;
    let policy_ref = select_policy_ref(&root)?;
    let commit = match &policy_ref {
        Some(r) => Some(policy_commit(&mut resolver, r)?),
        None => None,
    };
    read_policy(&root, policy_ref.as_deref(), commit.as_deref())
}

/// Commit the policy ref points at now. A ref that no longer resolves is an
/// error: the policy it held cannot be assumed to still apply.
fn policy_commit(resolver: &mut git::Resolver, policy_ref: &str) -> Result<String> {
    let (commit, _) = resolver
        .commit_and_tree(policy_ref)
        .with_context(|| format!("policy ref `{policy_ref}`"))?;
    Ok(commit)
}

/// Reads `concord.toml` at `commit` of `policy_ref`, or from the work tree
/// when there is no commit yet. A missing file is the default policy.
fn read_policy(root: &Path, policy_ref: Option<&str>, commit: Option<&str>) -> Result<Policy> {
    let (text, origin) = match (policy_ref, commit) {
        (Some(r), Some(c)) => (
            git::show_file(root, c, "concord.toml")?,
            format!("concord.toml at {r} ({c})"),
        ),
        (Some(r), None) => bail!("policy ref `{r}` has no commit"),
        (None, _) => {
            let path = root.join("concord.toml");
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => Some(t),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e).with_context(|| path.display().to_string()),
            };
            (text, path.display().to_string())
        }
    };
    match text {
        Some(t) => Policy::from_toml(&t).with_context(|| origin),
        None => Ok(Policy::default()),
    }
}

/// Attempts to take the policy lock, 50 ms apart, before giving up.
const PIN_ATTEMPTS: u32 = 100;

/// Records `branch` as the policy ref unless another process got there
/// first, and returns the ref that is recorded. Two agents starting at once
/// on different branches must end up with one answer, so the read and the
/// write happen under an exclusive lock on a file in the shared git
/// directory. The lock is the operating system's: it ends with the process
/// that holds it, however that process ends, so a file left behind or put
/// there by someone else locks nobody out.
fn pin_policy_ref(root: &Path, branch: &str, attempts: u32) -> Result<String> {
    let path = git::common_dir(root)?.join("concord-policy.lock");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| path.display().to_string())?;
    let mut attempt = 1;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if attempt < attempts => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => bail!(
                "another concord process is recording the policy branch \
                 ({} is locked); try again",
                path.display()
            ),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| path.display().to_string());
            }
        }
    }
    // The lock is released when `file` is dropped, on every return below.
    if let Some(recorded) = git::config_get(root, POLICY_REF_KEY)?.filter(|r| !r.is_empty()) {
        git::resolve_commit(root, &recorded)
            .with_context(|| format!("{POLICY_REF_KEY}={recorded}"))?;
        return Ok(recorded);
    }
    git::config_set(root, POLICY_REF_KEY, branch)?;
    eprintln!(
        "concord: no main or master branch; policy will be read from `{branch}` \
         (git config {POLICY_REF_KEY})"
    );
    Ok(branch.to_string())
}

/// Adds the writes implied by a new file's path. A new Flyway migration file
/// also adds its version in its directory, so two agents adding `V2__a.sql`
/// and `V2__b.sql` to one directory meet on `flyway:2@<dir>` even though the
/// paths differ. The same version in another directory is another history.
fn add_derived_writes(writes: &mut Vec<WriteDecl>) -> Result<()> {
    let mut derived = Vec::new();
    for w in writes.iter().filter(|w| w.change == ChangeKind::Add) {
        if w.symbol.starts_with("flyway:") && !w.symbol.contains('@') {
            bail!(
                "`{}` does not say which directory: declare the migration file, or `{}@<directory>`",
                w.symbol,
                w.symbol
            );
        }
        let path = w
            .symbol
            .strip_prefix("file:")
            .unwrap_or(&w.symbol)
            .replace('\\', "/");
        if let Some(version) = flyway_version(&path) {
            derived.push(flyway_key(&path, &version));
        }
    }
    for symbol in derived {
        if !writes.iter().any(|w| w.symbol == symbol) {
            writes.push(WriteDecl {
                symbol,
                change: ChangeKind::Add,
            });
        }
    }
    Ok(())
}

/// Parses a fencing token from an environment variable or flag value.
pub fn parse_token(text: &str) -> Result<u64> {
    text.trim()
        .parse()
        .map_err(|_| anyhow!("fencing token `{text}` is not a number"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    }

    /// A repository on branch `trunk` with a second branch `feature`.
    fn repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        run_git(dir, &["init", "-q", "-b", "trunk"]);
        run_git(dir, &["config", "user.name", "t"]);
        run_git(dir, &["config", "user.email", "t@example.com"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        run_git(dir, &["add", "-A"]);
        run_git(dir, &["commit", "-q", "--no-verify", "-m", "one"]);
        run_git(dir, &["branch", "feature"]);
        tmp
    }

    #[test]
    fn the_first_caller_records_the_policy_branch_and_the_next_adopts_it() {
        let tmp = repo();
        let dir = tmp.path();
        assert_eq!(pin_policy_ref(dir, "trunk", 1).unwrap(), "trunk");
        // A caller on another branch gets the recorded one, not its own.
        assert_eq!(pin_policy_ref(dir, "feature", 1).unwrap(), "trunk");
        assert_eq!(
            git::config_get(dir, POLICY_REF_KEY).unwrap().as_deref(),
            Some("trunk")
        );
        // A recorded ref that does not exist is an error, as it is when
        // read outside the lock.
        run_git(dir, &["config", POLICY_REF_KEY, "gone"]);
        let err = pin_policy_ref(dir, "feature", 1).unwrap_err();
        assert!(
            format!("{err:#}").contains("concord.policyRef=gone"),
            "{err:#}"
        );
    }

    #[test]
    fn a_lock_file_left_behind_is_harmless_and_a_held_lock_is_reported() {
        let tmp = repo();
        let dir = tmp.path();
        let path = git::common_dir(dir).unwrap().join("concord-policy.lock");
        // Left by a process that was killed, or planted: nobody holds it.
        std::fs::write(&path, "stale").unwrap();
        assert_eq!(pin_policy_ref(dir, "trunk", 1).unwrap(), "trunk");

        // Held by a live process: reported, here after one attempt.
        run_git(dir, &["config", "--unset", POLICY_REF_KEY]);
        let holder = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        holder.lock().unwrap();
        let err = pin_policy_ref(dir, "feature", 1).unwrap_err();
        assert!(err.to_string().contains("is locked"), "{err}");
        assert_eq!(git::config_get(dir, POLICY_REF_KEY).unwrap(), None);
        drop(holder);
        assert_eq!(pin_policy_ref(dir, "feature", 1).unwrap(), "feature");
    }
}
