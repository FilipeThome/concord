//! Git hooks: enforcement for agents that skip `declare`.

use anyhow::{Context, Result, bail};
use concord_graph::git;
use concord_mcp::ops::{Repo, parse_token};
use concord_verify::VerifyRequest;
use serde::Serialize;
use std::io::BufRead;
use std::path::Path;
use std::process::{Command, Stdio};

/// Marks a hook script as written by Concord.
const MARKER: &str = "# concord hook (managed by `concord hooks install`)";
const NO: u8 = 2;

/// What `hooks install` did.
#[derive(Debug, Serialize)]
pub struct Installed {
    pub hooks: Vec<String>,
    /// True when Mergiraf was found and configured as the merge driver.
    pub mergiraf: bool,
}

fn lease_from_env() -> Result<(Option<String>, Option<u64>)> {
    let lease = std::env::var("CONCORD_LEASE")
        .ok()
        .filter(|l| !l.is_empty());
    let token = match std::env::var("CONCORD_TOKEN") {
        Ok(t) if !t.is_empty() => Some(parse_token(&t)?),
        _ => None,
    };
    Ok((lease, token))
}

/// Writes the pre-commit and pre-push hooks and, when `mergiraf` is on PATH,
/// configures it as the merge driver for Kotlin and Java. Only the
/// repository's git directory is written to, never a source file.
pub fn install(repo: &Path, force: bool) -> Result<Installed> {
    // Ask git where it looks for hooks: in a linked work tree that is the
    // shared directory, and `core.hooksPath` may move it.
    let hooks_dir = git::git_path(repo, "hooks")?;
    std::fs::create_dir_all(&hooks_dir)?;
    // The hook runs this very binary, so it works without PATH changes. Git
    // runs hooks through sh, which wants forward slashes.
    let exe = std::env::current_exe()?
        .to_string_lossy()
        .replace('\\', "/");
    if exe.contains('"') || exe.contains('$') || exe.contains('`') {
        bail!("cannot install hooks: unusual characters in the executable path {exe}");
    }
    let mut hooks = Vec::new();
    for (name, args) in [("pre-commit", ""), ("pre-push", " \"$@\"")] {
        let path = hooks_dir.join(name);
        if let Ok(existing) = std::fs::read_to_string(&path) {
            if !existing.contains(MARKER) && !force {
                bail!(
                    "{} exists and was not written by concord; use --force to replace it",
                    path.display()
                );
            }
        }
        std::fs::write(
            &path,
            format!("#!/bin/sh\n{MARKER}\nexec \"{exe}\" hook {name}{args}\n"),
        )
        .with_context(|| path.display().to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        hooks.push(path.display().to_string());
    }

    let mergiraf = Command::new("mergiraf")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if mergiraf {
        git::config_set(repo, "merge.mergiraf.name", "mergiraf")?;
        git::config_set(
            repo,
            "merge.mergiraf.driver",
            "mergiraf merge --git %O %A %B -s %S -x %X -y %Y -p %P -l %L",
        )?;
        // Attributes go to the git directory, not to a tracked .gitattributes.
        let attributes = git::git_path(repo, "info/attributes")?;
        if let Some(info) = attributes.parent() {
            std::fs::create_dir_all(info)?;
        }
        let mut text = std::fs::read_to_string(&attributes).unwrap_or_default();
        for line in ["*.kt merge=mergiraf", "*.java merge=mergiraf"] {
            if !text.lines().any(|l| l.trim() == line) {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(line);
                text.push('\n');
            }
        }
        std::fs::write(&attributes, text)?;
    }
    Ok(Installed { hooks, mergiraf })
}

/// pre-commit: maps the staged changes to symbols, checks the fencing token
/// of the lease in `CONCORD_LEASE` / `CONCORD_TOKEN` and reports undeclared
/// writes. Undeclared writes fail the commit only under strict policy.
pub fn pre_commit(repo: &mut Repo) -> Result<u8> {
    let (lease, token) = lease_from_env()?;
    let report = repo.pre_commit(lease.as_deref(), token)?;
    for w in &report.undeclared_writes {
        eprintln!(
            "concord: undeclared write: {} ({}): {}",
            w.symbol,
            w.change.as_str(),
            w.reason
        );
    }
    for f in &report.failures {
        eprintln!("concord: commit rejected: {f}");
    }
    if !report.ok {
        return Ok(NO);
    }
    if !report.undeclared_writes.is_empty() {
        eprintln!("concord: declare these symbols (concord extend) before the merge check");
    }
    Ok(0)
}

/// pre-push: runs the merge-time check for every pushed commit against the
/// policy's target branch. It never releases a lease: a push is not a merge.
pub fn pre_push(repo: &mut Repo, stdin: impl BufRead) -> Result<u8> {
    let (lease, token) = lease_from_env()?;
    let target = repo.policy().verify.target.clone();
    if git::resolve_commit(repo.root(), &target).is_err() {
        // Without the target there is nothing to check against. Under strict
        // policy that is a failure, not a pass.
        if repo.policy().strict {
            eprintln!("concord: push rejected: target branch `{target}` does not exist here");
            return Ok(NO);
        }
        eprintln!(
            "concord: target branch `{target}` does not exist here; skipping the merge check"
        );
        return Ok(0);
    }
    let mut code = 0;
    for line in stdin.lines() {
        let line = line?;
        // <local ref> <local sha> <remote ref> <remote sha>
        let Some(sha) = line.split_whitespace().nth(1) else {
            continue;
        };
        if sha.chars().all(|c| c == '0') {
            continue; // a deleted ref
        }
        let req = VerifyRequest {
            branch: sha.to_string(),
            target: target.clone(),
            lease: lease.clone(),
            token,
            release: false,
            run_tests: false,
        };
        let report = repo.verify(&req)?;
        for c in &report.semantic_conflicts {
            eprintln!("concord: {}", c.explanation);
        }
        for f in &report.failures {
            eprintln!("concord: push rejected: {f}");
        }
        if !report.ok {
            code = NO;
        }
    }
    Ok(code)
}
