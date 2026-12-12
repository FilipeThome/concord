//! Git access. This is the only module that spawns `git`.
//!
//! Arguments are always passed as an argument vector, never through a shell.
//! Revisions are validated before use and separated from options with
//! `--end-of-options`; path listings use NUL-terminated output.

use anyhow::{Context, Result, anyhow, bail};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};

/// Oldest git that has `merge-tree --write-tree`.
const MIN_GIT: (u32, u32) = (2, 38);

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C")
        .arg(repo)
        .args(["-c", "core.quotepath=off"])
        .stdin(Stdio::null());
    c
}

fn run(mut cmd: Command, what: &str) -> Result<Output> {
    cmd.output().with_context(|| {
        format!(
            "cannot run git ({what}); git {}.{} or later must be on PATH",
            MIN_GIT.0, MIN_GIT.1
        )
    })
}

fn stdout_ok(out: Output, what: &str) -> Result<String> {
    if !out.status.success() {
        bail!(
            "git {what} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Fails with a clear message when git is missing or older than 2.38.
pub fn check_version() -> Result<()> {
    let mut c = Command::new("git");
    c.arg("--version").stdin(Stdio::null());
    let text = stdout_ok(run(c, "--version")?, "--version")?;
    let mut nums = text
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<u32>().unwrap_or(0));
    let version = (nums.next().unwrap_or(0), nums.next().unwrap_or(0));
    if version < MIN_GIT {
        bail!(
            "git {}.{} or later is required (found `{text}`)",
            MIN_GIT.0,
            MIN_GIT.1
        );
    }
    Ok(())
}

/// Top-level directory of the work tree containing `dir`.
pub fn repo_root(dir: &Path) -> Result<PathBuf> {
    let mut c = git(dir);
    c.args(["rev-parse", "--show-toplevel"]);
    let out = stdout_ok(
        run(c, "rev-parse --show-toplevel")?,
        "rev-parse --show-toplevel",
    )
    .with_context(|| format!("{} is not inside a git repository", dir.display()))?;
    Ok(PathBuf::from(out))
}

/// The repository's `.git` directory.
pub fn git_dir(repo: &Path) -> Result<PathBuf> {
    let mut c = git(repo);
    c.args(["rev-parse", "--absolute-git-dir"]);
    Ok(PathBuf::from(stdout_ok(
        run(c, "rev-parse --absolute-git-dir")?,
        "rev-parse --absolute-git-dir",
    )?))
}

/// Where git keeps `name` for this work tree, for example `hooks` or
/// `info/attributes`. Unlike a path under the git directory, this honours
/// `core.hooksPath` and resolves to the shared directory in a linked work
/// tree, which is where git itself looks.
pub fn git_path(repo: &Path, name: &str) -> Result<PathBuf> {
    let mut c = git(repo);
    c.args(["rev-parse", "--path-format=absolute", "--git-path", name]);
    Ok(PathBuf::from(stdout_ok(
        run(c, "rev-parse --git-path")?,
        "rev-parse --git-path",
    )?))
}

/// The `.git` directory shared by all work trees of the repository. State
/// stored relative to it is seen by every agent, whichever work tree it
/// runs in.
pub fn common_dir(repo: &Path) -> Result<PathBuf> {
    let mut c = git(repo);
    c.args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    Ok(PathBuf::from(stdout_ok(
        run(c, "rev-parse --git-common-dir")?,
        "rev-parse --git-common-dir",
    )?))
}

fn check_rev(rev: &str) -> Result<()> {
    if rev.is_empty()
        || rev.starts_with('-')
        || rev.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        bail!("invalid revision `{}`", rev.escape_debug());
    }
    Ok(())
}

fn rev_parse(repo: &Path, rev: &str, peel: &str) -> Result<String> {
    check_rev(rev)?;
    let mut c = git(repo);
    c.args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{rev}^{{{peel}}}"));
    let out = run(c, "rev-parse")?;
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || id.is_empty() {
        bail!("unknown revision `{rev}`");
    }
    Ok(id)
}

/// Full commit id of a revision. An unknown revision is an error.
pub fn resolve_commit(repo: &Path, rev: &str) -> Result<String> {
    rev_parse(repo, rev, "commit")
}

/// Root tree id of a commit or tree-ish.
pub fn tree_of(repo: &Path, rev: &str) -> Result<String> {
    rev_parse(repo, rev, "tree")
}

/// Resolves revisions through one long-lived `git cat-file --batch-check`
/// process. Starting git costs far more than the 100 ms an admission may
/// take (well over 100 ms per start on Windows), so a server that answers
/// many intents must not start one per request. Refs are read at each
/// lookup: a branch that moved is seen.
pub struct Resolver {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Resolver {
    pub fn new(repo: &Path) -> Result<Resolver> {
        let mut c = git(repo);
        c.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = c.spawn().context("cannot run git (cat-file)")?;
        let stdin = child.stdin.take().context("git cat-file: no stdin")?;
        let stdout = BufReader::new(child.stdout.take().context("git cat-file: no stdout")?);
        Ok(Resolver {
            child,
            stdin,
            stdout,
        })
    }

    fn lookup(&mut self, rev: &str, peel: &str) -> Result<String> {
        check_rev(rev)?;
        writeln!(self.stdin, "{rev}^{{{peel}}}")?;
        self.stdin.flush()?;
        let mut line = String::new();
        if self.stdout.read_line(&mut line)? == 0 {
            bail!("git cat-file ended unexpectedly");
        }
        match line.trim_end().rsplit_once(' ') {
            Some((id, kind)) if kind == peel && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
                Ok(id.to_string())
            }
            _ => bail!("unknown revision `{rev}`"),
        }
    }

    /// Commit id and root tree id of a revision.
    pub fn commit_and_tree(&mut self, rev: &str) -> Result<(String, String)> {
        let commit = self.lookup(rev, "commit")?;
        let tree = self.lookup(&commit, "tree")?;
        Ok((commit, tree))
    }
}

impl Drop for Resolver {
    fn drop(&mut self) {
        // Closing stdin would end it too; the process holds nothing to lose.
        // A `Resolver` exists only once `new` has returned one, so `child`
        // is always a started process here, and `kill` and `wait` return an
        // error rather than panic when it has already ended.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One entry of a tree.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TreeEntry {
    pub path: String,
    /// Blob id; for a submodule, the commit it points to.
    pub id: String,
    /// Git file mode: `100644`, `100755`, `120000` (symbolic link) or
    /// `160000` (submodule).
    pub mode: String,
}

impl TreeEntry {
    /// True for an ordinary file, whose blob holds its text.
    pub fn is_regular(&self) -> bool {
        self.mode.starts_with("100")
    }
}

/// Every entry of a tree, recursively, sorted by path. Symbolic links and
/// submodules are listed too: a change of a link target or of a submodule
/// commit is a change of the tree like any other.
pub fn ls_tree(repo: &Path, tree: &str) -> Result<Vec<TreeEntry>> {
    check_rev(tree)?;
    let mut c = git(repo);
    c.args(["ls-tree", "-r", "-z", "--end-of-options", tree]);
    let out = run(c, "ls-tree")?;
    if !out.status.success() {
        bail!(
            "git ls-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut files = Vec::new();
    for rec in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let rec = String::from_utf8_lossy(rec);
        let (meta, path) = rec
            .split_once('\t')
            .ok_or_else(|| anyhow!("unexpected ls-tree record"))?;
        let mut parts = meta.split(' ');
        let (mode, _kind, id) = (parts.next(), parts.next(), parts.next());
        files.push(TreeEntry {
            path: path.to_string(),
            id: id.unwrap_or_default().to_string(),
            mode: mode.unwrap_or_default().to_string(),
        });
    }
    files.sort();
    Ok(files)
}

/// Name of the checked-out branch; `None` on a detached HEAD.
pub fn current_branch(repo: &Path) -> Result<Option<String>> {
    let mut c = git(repo);
    c.args(["symbolic-ref", "--short", "-q", "HEAD"]);
    let out = run(c, "symbolic-ref")?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((out.status.success() && !name.is_empty()).then_some(name))
}

/// Contents of the given blobs, in order.
pub fn read_blobs(repo: &Path, ids: &[String]) -> Result<Vec<Vec<u8>>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    for id in ids {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid object id `{}`", id.escape_debug());
        }
    }
    let mut c = git(repo);
    c.args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = c.spawn().context("cannot run git cat-file")?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let request = ids.join("\n") + "\n";
    // Feed ids from another thread: git answers while we are still writing.
    let writer = std::thread::spawn(move || stdin.write_all(request.as_bytes()));
    let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut blobs = Vec::with_capacity(ids.len());
    for id in ids {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let size: usize = match header.split_whitespace().collect::<Vec<_>>()[..] {
            [_, "blob", size] => size.parse()?,
            _ => bail!("object {id} is not a blob: {}", header.trim()),
        };
        let mut data = vec![0u8; size + 1];
        reader.read_exact(&mut data)?;
        data.pop();
        blobs.push(data);
    }
    writer
        .join()
        .map_err(|_| anyhow!("git cat-file writer panicked"))??;
    child.wait()?;
    Ok(blobs)
}

/// Best common ancestor of two commits.
pub fn merge_base(repo: &Path, a: &str, b: &str) -> Result<String> {
    let (a, b) = (resolve_commit(repo, a)?, resolve_commit(repo, b)?);
    let mut c = git(repo);
    c.args(["merge-base", "--end-of-options", &a, &b]);
    stdout_ok(run(c, "merge-base")?, "merge-base").context("the branches share no history")
}

/// Result of a trial merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    /// Tree of the merge result. Conflicted files contain conflict markers.
    pub tree: String,
    /// Paths with textual conflicts.
    pub conflicts: Vec<String>,
}

/// Merges `branch` into `target` in memory with `git merge-tree
/// --write-tree`. Neither the index nor the work tree is touched.
pub fn merge_tree(repo: &Path, target: &str, branch: &str) -> Result<MergeResult> {
    let (target, branch) = (resolve_commit(repo, target)?, resolve_commit(repo, branch)?);
    let mut c = git(repo);
    c.args([
        "merge-tree",
        "--write-tree",
        "-z",
        "--name-only",
        "--end-of-options",
        &target,
        &branch,
    ]);
    let out = run(c, "merge-tree")?;
    // Exit status 0 is a clean merge, 1 a merge with conflicts.
    if !matches!(out.status.code(), Some(0) | Some(1)) {
        bail!(
            "git merge-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut fields = out
        .stdout
        .split(|b| *b == 0)
        .map(|f| String::from_utf8_lossy(f).to_string());
    let tree = fields
        .next()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow!("git merge-tree returned no tree"))?;
    let mut conflicts: Vec<String> = fields.take_while(|f| !f.is_empty()).collect();
    conflicts.sort();
    conflicts.dedup();
    Ok(MergeResult { tree, conflicts })
}

/// Tree id of the current index (the staged state), written to the object
/// database. Source files are not touched.
pub fn staged_tree(repo: &Path) -> Result<String> {
    let mut c = git(repo);
    c.arg("write-tree");
    stdout_ok(run(c, "write-tree")?, "write-tree")
}

/// Contents of `path` at `rev`, or `None` when the file does not exist there.
pub fn show_file(repo: &Path, rev: &str, path: &str) -> Result<Option<String>> {
    let commit = resolve_commit(repo, rev)?;
    if path.contains(':') || path.starts_with('-') {
        bail!("invalid path `{path}`");
    }
    let mut c = git(repo);
    c.args(["cat-file", "-p", "--end-of-options"])
        .arg(format!("{commit}:{path}"));
    let out = run(c, "cat-file")?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).to_string()))
}

/// Value of a git config key, if set.
pub fn config_get(repo: &Path, key: &str) -> Result<Option<String>> {
    let mut c = git(repo);
    c.args(["config", "--get", "--end-of-options", key]);
    let out = run(c, "config")?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// Sets a local git config key.
pub fn config_set(repo: &Path, key: &str, value: &str) -> Result<()> {
    let mut c = git(repo);
    c.args(["config", "--local", "--end-of-options", key, value]);
    stdout_ok(run(c, "config")?, "config").map(|_| ())
}
