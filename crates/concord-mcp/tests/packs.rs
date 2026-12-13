//! Language packs as the operations see them: pins come from the policy ref
//! only, a pinned pack that cannot run fails closed, and the adapters follow
//! the ref as it moves.
//!
//! The worker is `concord-mcp-test-worker` (`tests/support/worker.rs`), a
//! binary of this package: Cargo builds it for these tests and passes its
//! path in `CARGO_BIN_EXE_concord-mcp-test-worker`, which it does not do for
//! binaries of other packages such as the stub worker of `concord-packs`.

use concord_mcp::ops::{PackConfig, QueryKind, QueryRequest, Repo};
use concord_packs::{Cache, Timeouts};
use concord_store::{GraphStore, SqliteGraphStore};
use std::path::{Path, PathBuf};
use std::process::Command;

const WORKER: &str = env!("CARGO_BIN_EXE_concord-mcp-test-worker");

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &Path, path: &str, text: &str) -> String {
    std::fs::write(dir.join(path), text).unwrap();
    git(dir, &["add", "--", path]);
    git(dir, &["commit", "-q", "--no-verify", "-m", path]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A repository on `main` with one `.py` file and state in `.concord/`.
fn repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.name", "t"]);
    git(dir, &["config", "user.email", "t@example.com"]);
    std::fs::write(dir.join(".git/info/exclude"), ".concord/\n").unwrap();
    commit(dir, "hello.py", "hello\n");
    tmp
}

fn cache(dir: &Path) -> Cache {
    Cache::new(dir.join(".concord").join("languages"))
}

/// Puts a pack's two files in the cache; returns their hashes.
fn install(dir: &Path, flavour: &str) -> (String, String) {
    let cache = cache(dir);
    let grammar = cache
        .insert(format!("grammar {flavour}").as_bytes())
        .unwrap();
    let tags = cache.insert(format!("tags {flavour}").as_bytes()).unwrap();
    (grammar, tags)
}

fn pin((grammar, tags): &(String, String)) -> String {
    format!(
        "[languages.py]\n\
         extensions = [\".py\"]\n\
         grammar = \"https://example.com/py.wasm\"\n\
         grammar_sha256 = \"{grammar}\"\n\
         tags = \"https://example.com/tags.scm\"\n\
         tags_sha256 = \"{tags}\"\n"
    )
}

fn packs() -> PackConfig {
    PackConfig {
        worker_exe: Some(PathBuf::from(WORKER)),
        extractor_version: 1,
        timeouts: Timeouts::default(),
    }
}

fn open(dir: &Path) -> Repo {
    Repo::open_with(dir, packs()).unwrap()
}

/// Symbols `pattern` matches at `rev`.
fn matched(repo: &mut Repo, pattern: &str, rev: &str) -> Vec<String> {
    repo.query(&QueryRequest {
        kind: QueryKind::Resolve,
        symbol: pattern.into(),
        rev: Some(rev.into()),
        hops: None,
    })
    .unwrap()
    .matched
}

#[test]
fn pins_are_read_from_the_policy_ref_and_never_from_an_agent_branch() {
    let tmp = repo();
    let dir = tmp.path();
    git(dir, &["checkout", "-q", "-b", "agent"]);
    // Pinned on the agent's branch and in its work tree, never installed:
    // reading it would fail with `lang sync`.
    let fake = ("a".repeat(64), "b".repeat(64));
    commit(dir, "concord.toml", &pin(&fake));
    std::fs::write(dir.join("concord.toml"), pin(&fake) + "\n").unwrap();

    let mut repo = open(dir);
    assert!(repo.policy().languages.is_empty());
    assert!(matched(&mut repo, "py:hello", "HEAD").is_empty());
    assert_eq!(matched(&mut repo, "hello.py", "HEAD"), ["file:hello.py"]);
}

#[test]
fn a_pinned_pack_missing_from_the_cache_fails_closed() {
    let tmp = repo();
    let dir = tmp.path();
    let fake = ("a".repeat(64), "b".repeat(64));
    commit(dir, "concord.toml", &pin(&fake));
    let err = Repo::open_with(dir, packs()).err().unwrap();
    assert!(
        format!("{err:#}").contains("run `concord lang sync`"),
        "{err:#}"
    );
}

#[test]
fn a_pinned_pack_without_a_worker_fails_closed() {
    let tmp = repo();
    let dir = tmp.path();
    commit(dir, "concord.toml", &pin(&install(dir, "one")));
    let err = Repo::open(dir).err().unwrap();
    assert!(
        format!("{err:#}").contains("pack worker is unavailable"),
        "{err:#}"
    );
}

#[test]
fn the_adapters_follow_the_policy_ref_and_a_bad_policy_stops_every_operation() {
    let tmp = repo();
    let dir = tmp.path();
    let mut repo = open(dir);
    assert!(matched(&mut repo, "py:hello", "HEAD").is_empty());

    commit(dir, "concord.toml", &pin(&install(dir, "one")));
    assert_eq!(matched(&mut repo, "py:hello", "HEAD"), ["py:hello"]);
    assert_eq!(repo.policy().languages.len(), 1);

    // A policy that no longer parses is an error, not the old adapters.
    commit(dir, "concord.toml", "nonsense = 1\n");
    let err = repo.status().err().unwrap();
    assert!(
        format!("{err:#}").contains("concord.toml at main"),
        "{err:#}"
    );
    assert!(repo.index(None).is_err());

    // A pin whose files are gone is an error too, until it is installed.
    let two = ("c".repeat(64), "d".repeat(64));
    commit(dir, "concord.toml", &pin(&two));
    let err = repo.index(None).err().unwrap();
    assert!(format!("{err:#}").contains("lang sync"), "{err:#}");

    commit(dir, "concord.toml", "");
    assert!(matched(&mut repo, "py:hello", "HEAD").is_empty());
    assert!(repo.policy().languages.is_empty());
}

#[test]
fn two_repos_on_one_state_dir_build_the_same_graph_of_a_tree_after_a_pin_lands() {
    let tmp = repo();
    let dir = tmp.path();
    let mut before = open(dir);
    let base = git(dir, &["rev-parse", "HEAD"]);
    let unpinned = before.index(Some(&base)).unwrap();

    commit(dir, "concord.toml", &pin(&install(dir, "one")));
    let mut after = open(dir);
    let a = before.index(Some(&base)).unwrap();
    let b = after.index(Some(&base)).unwrap();
    assert_eq!(
        (a.tree.as_str(), a.symbols, a.edges),
        (b.tree.as_str(), b.symbols, b.edges)
    );
    assert_eq!(a.symbols, unpinned.symbols + 1);
    assert_eq!(
        matched(&mut before, "py:*", &base),
        matched(&mut after, "py:*", &base)
    );
    assert_eq!(matched(&mut after, "py:hello", &base), ["py:hello"]);
}

#[test]
fn one_tree_under_two_pack_sets_has_two_snapshots() {
    let tmp = repo();
    let dir = tmp.path();
    let base = git(dir, &["rev-parse", "HEAD"]);
    let tree = git(dir, &["rev-parse", "HEAD^{tree}"]);
    let mut repo = open(dir);
    repo.index(Some(&base)).unwrap();
    commit(dir, "concord.toml", &pin(&install(dir, "one")));
    repo.index(Some(&base)).unwrap();
    commit(dir, "concord.toml", &pin(&install(dir, "two")));
    repo.index(Some(&base)).unwrap();
    drop(repo);

    let store = SqliteGraphStore::open(&dir.join(".concord").join("graph.db")).unwrap();
    let snapshots: Vec<String> = store
        .keys("snap/")
        .unwrap()
        .into_iter()
        .filter(|k| k.ends_with(&format!("/{tree}")))
        .collect();
    assert_eq!(snapshots.len(), 3, "{snapshots:?}");
}

#[test]
fn no_worker_starts_for_a_tree_without_files_of_the_pack() {
    let tmp = repo();
    let dir = tmp.path();
    let (grammar, tags) = install(dir, "one");
    git(dir, &["rm", "-q", "hello.py"]);
    commit(dir, "concord.toml", &pin(&(grammar.clone(), tags)));
    // The worker records each start next to the grammar it was given.
    let starts = PathBuf::from(format!(
        "{}.starts",
        cache(dir).path(&grammar).unwrap().display()
    ));

    let mut repo = open(dir);
    repo.index(None).unwrap();
    assert!(!starts.exists());

    commit(dir, "hello.py", "hello\n");
    repo.index(None).unwrap();
    assert!(starts.exists());
}

/// Architecture fitness: the operations and the MCP server never link the
/// downloader, the WebAssembly runtime or the grammar extractor; those live
/// in the worker the CLI starts.
#[test]
fn concord_mcp_links_no_downloader_and_no_wasm_runtime() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args([
            "tree",
            "-p",
            "concord-mcp",
            "-e",
            "normal",
            "--prefix",
            "none",
        ])
        .current_dir(workspace)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8_lossy(&out.stdout);
    let names: Vec<&str> = tree
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert!(names.contains(&"concord-packs"), "{tree}");
    for banned in ["ureq", "wasmtime", "concord-lang-generic"] {
        assert!(
            !names.iter().any(|n| n.starts_with(banned)),
            "concord-mcp depends on {banned}:\n{tree}"
        );
    }
}
