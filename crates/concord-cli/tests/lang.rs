//! Language packs end to end: the real `concord` binary as command and as
//! pack worker, with the tree-sitter-python fixture. No network: packs are
//! installed with `--from`, and the download controls are covered by the
//! unit tests of `src/lang.rs`.

use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const GRAMMAR_SHA: &str = "16108b50df4ee9a30168794252ab55e7c93bfc5765d7fa0aa3e335752c515f47";
const TAGS_SHA: &str = "d0f3e577878167bfabc30e526e497bce58d1699b9bcabf8ab3a50698efb5ca3e";
const TOTAL: &str = "python:Order#total";

const APP_PY: &str = "class Order:
    def total(self, items):
        return sum(items)


def checkout(order):
    return order.total([1, 2])
";

/// The Python fixture laid out for `--from`: files named by their SHA-256.
fn pack_dir() -> tempfile::TempDir {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../concord-lang-generic/tests/fixtures/python");
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(fixture.join("grammar.wasm"), dir.path().join(GRAMMAR_SHA)).unwrap();
    std::fs::copy(fixture.join("tags.scm"), dir.path().join(TAGS_SHA)).unwrap();
    dir
}

struct Repo {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
}

impl Repo {
    fn new() -> Repo {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let repo = Repo { _tmp: tmp, dir };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.name", "tester"]);
        repo.git(&["config", "user.email", "tester@example.com"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.dir.join(".git/info/exclude"), ".concord/\n").unwrap();
        repo.write("app.py", APP_PY);
        repo.commit("base");
        repo
    }

    fn write(&self, rel: &str, text: &str) {
        std::fs::write(self.dir.join(rel), text).unwrap();
    }

    fn edit(&self, rel: &str, from: &str, to: &str) {
        let path = self.dir.join(rel);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{rel} does not contain {from:?}");
        std::fs::write(path, text.replace(from, to)).unwrap();
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.dir)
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

    fn commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--no-verify", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_concord"));
        c.arg("--repo")
            .arg(&self.dir)
            .env_remove("CONCORD_LEASE")
            .env_remove("CONCORD_TOKEN")
            .env_remove("CONCORD_DIR")
            .env_remove("CONCORD_POLICY_REF");
        c
    }

    fn concord(&self, args: &[&str]) -> (i32, Value, String) {
        let out = self.command().args(args).output().unwrap();
        let value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        (out.status.code().unwrap(), value, stderr)
    }

    fn ok(&self, args: &[&str]) -> Value {
        let (code, value, stderr) = self.concord(args);
        assert_eq!(code, 0, "concord {args:?} failed: {stderr}\n{value:#}");
        value
    }

    fn declare(&self, intent: Value) -> (i32, Value, String) {
        let mut child = self
            .command()
            .args(["declare", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(intent.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap(),
            serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }

    fn policy_text(&self) -> String {
        std::fs::read_to_string(self.dir.join("concord.toml")).unwrap_or_default()
    }

    /// `lang add python --from <fixture>` and a commit of the pin on main.
    fn pin_python(&self, packs: &Path) -> Value {
        let (code, added, stderr) =
            self.concord(&["lang", "add", "python", "--from", packs.to_str().unwrap()]);
        assert_eq!(code, 0, "{stderr}\n{added:#}");
        assert!(stderr.contains("inert until"), "{stderr}");
        self.commit("pin python");
        added
    }

    fn cached(&self, sha: &str) -> PathBuf {
        self.dir.join(".concord/languages").join(sha)
    }
}

fn resolve(repo: &Repo, symbol: &str) -> Value {
    repo.ok(&["query", "resolve", symbol])
}

#[test]
fn a_pinned_pack_indexes_python_symbols_once_committed() {
    let repo = Repo::new();
    let packs = pack_dir();
    let before = repo.ok(&["index"]);

    let (code, added, stderr) = repo.concord(&[
        "lang",
        "add",
        "python",
        "--from",
        packs.path().to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(added["written"], true, "{added:#}");
    assert_eq!(added["grammar"], "imported");
    assert_eq!(added["pin"]["grammar_sha256"], GRAMMAR_SHA);
    assert!(repo.policy_text().contains("[languages.python]"));
    assert!(repo.cached(GRAMMAR_SHA).is_file() && repo.cached(TAGS_SHA).is_file());

    // Uncommitted, the pin changes nothing.
    assert_eq!(repo.ok(&["index"])["symbols"], before["symbols"]);
    let rows = resolve(&repo, "python:*");
    assert!(
        !rows.to_string().contains(TOTAL),
        "an uncommitted pin must be inert: {rows:#}"
    );

    // Adding it again is a no-op.
    let again = repo.ok(&[
        "lang",
        "add",
        "python",
        "--from",
        packs.path().to_str().unwrap(),
    ]);
    assert_eq!(again["written"], false);
    assert_eq!(again["grammar"], "cached");

    repo.commit("pin python");
    let after = repo.ok(&["index"]);
    assert!(
        after["symbols"].as_u64().unwrap() > before["symbols"].as_u64().unwrap(),
        "{after:#}"
    );
    let rows = resolve(&repo, "python:Order#*");
    let text = rows.to_string();
    assert!(text.contains(TOTAL), "{rows:#}");
    let callers = repo.ok(&["query", "callers", TOTAL]);
    assert!(
        callers.to_string().contains("python:checkout"),
        "{callers:#}"
    );

    let listed = repo.ok(&["lang", "list"]);
    assert!(
        listed["builtin"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["name"] == "python")
    );
    assert_eq!(
        listed["pinned"],
        json!([{"name": "python", "extensions": [".py"], "builtin": true, "installed": true}])
    );
}

#[test]
fn a_fresh_graph_equals_the_cached_one() {
    let repo = Repo::new();
    let packs = pack_dir();
    repo.pin_python(packs.path());
    let queries: [&[&str]; 4] = [
        &["index"],
        &["query", "resolve", "python:*"],
        &["query", "callers", TOTAL],
        &["query", "callees", "python:checkout"],
    ];
    let run = || -> Vec<Value> { queries.iter().map(|q| repo.ok(q)).collect() };
    let built = run();
    let cached = run();
    std::fs::remove_file(repo.dir.join(".concord/graph.db")).unwrap();
    let fresh = run();
    assert_eq!(built, cached);
    assert_eq!(cached, fresh);
}

fn change_of<'a>(report: &'a Value, symbol: &str) -> Option<&'a Value> {
    report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["symbol"] == symbol)
        .map(|c| &c["change"])
}

#[test]
fn verify_tells_a_body_edit_from_a_signature_edit() {
    let repo = Repo::new();
    let packs = pack_dir();
    repo.pin_python(packs.path());
    repo.ok(&["index"]);

    repo.git(&["checkout", "-q", "-b", "body"]);
    repo.edit("app.py", "return sum(items)", "return sum(items) + 0");
    repo.commit("body edit");
    let (code, report, stderr) = repo.concord(&["verify", "--branch", "body"]);
    assert_ne!(code, 1, "{stderr}");
    assert_eq!(
        change_of(&report, TOTAL),
        Some(&json!("body")),
        "{report:#}"
    );

    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["checkout", "-q", "-b", "signature"]);
    repo.edit(
        "app.py",
        "def total(self, items):",
        "def total(self, items, tax):",
    );
    repo.commit("signature edit");
    let (code, report, stderr) = repo.concord(&["verify", "--branch", "signature"]);
    assert_ne!(code, 1, "{stderr}");
    assert_eq!(
        change_of(&report, TOTAL),
        Some(&json!("contract")),
        "{report:#}"
    );
}

/// A lease taken before the pin holds only `file:app.py` (the file had no
/// symbols then). A write to a symbol that appears inside it once a pack is
/// pinned also holds its containers, so it meets that lease on the file.
#[test]
fn a_file_lease_taken_before_the_pin_blocks_writes_to_its_new_symbols() {
    let repo = Repo::new();
    let packs = pack_dir();
    let (code, out, stderr) = repo.declare(json!({
        "agent": "A",
        "base": "HEAD",
        "writes": [{"symbol": "file:app.py", "change": "body"}],
    }));
    assert_eq!(code, 0, "{stderr}\n{out:#}");

    repo.pin_python(packs.path());
    let (code, out, stderr) = repo.declare(json!({
        "agent": "B",
        "base": "HEAD",
        "writes": [{"symbol": TOTAL, "change": "body"}],
    }));
    assert_eq!(code, 2, "{stderr}\n{out:#}");
    assert_eq!(out["verdict"], "block", "{out:#}");
}

#[test]
fn a_corrupt_cached_pack_fails_closed_until_synced() {
    let repo = Repo::new();
    let packs = pack_dir();
    repo.pin_python(packs.path());
    repo.ok(&["index"]);

    let path = repo.cached(GRAMMAR_SHA);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[1000] ^= 0x01;
    std::fs::write(&path, bytes).unwrap();
    // A new tree needs the worker, which refuses the changed grammar.
    repo.write("more.py", "def more():\n    return 1\n");
    repo.commit("more");
    let (code, _, stderr) = repo.concord(&["index"]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("python"), "{stderr}");
    let listed = repo.ok(&["lang", "list"]);
    assert_eq!(listed["pinned"][0]["installed"], false);

    let synced = repo.ok(&["lang", "sync", "--from", packs.path().to_str().unwrap()]);
    assert_eq!(
        synced,
        json!([{"name": "python", "grammar": "imported", "tags": "cached"}])
    );
    repo.ok(&["index"]);
    assert!(
        resolve(&repo, "python:more")
            .to_string()
            .contains("python:more")
    );
}

#[test]
fn a_missing_pack_is_refused_with_the_sync_hint() {
    let repo = Repo::new();
    let packs = pack_dir();
    repo.pin_python(packs.path());
    std::fs::remove_dir_all(repo.dir.join(".concord/languages")).unwrap();
    let (code, _, stderr) = repo.concord(&["index"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("lang sync"), "{stderr}");
    let synced = repo.ok(&["lang", "sync", "--from", packs.path().to_str().unwrap()]);
    assert_eq!(synced[0]["grammar"], "imported");
    repo.ok(&["index"]);
}

#[test]
fn files_that_do_not_match_the_pinned_hash_are_refused() {
    let repo = Repo::new();
    let bad = tempfile::tempdir().unwrap();
    std::fs::write(bad.path().join(GRAMMAR_SHA), b"not a grammar").unwrap();
    std::fs::write(bad.path().join(TAGS_SHA), b"(identifier) @name").unwrap();
    let (code, _, stderr) = repo.concord(&[
        "lang",
        "add",
        "python",
        "--from",
        bad.path().to_str().unwrap(),
    ]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("does not match"), "{stderr}");
    assert_eq!(repo.policy_text(), "");
    assert!(!repo.cached(GRAMMAR_SHA).exists());
}

#[test]
fn toml_injection_in_a_name_or_url_is_rejected_before_any_download() {
    let repo = Repo::new();
    let cases: [&[&str]; 4] = [
        &[
            "x\"]\n[evil]\nstrict = true\n#",
            "--grammar",
            "https://example.com/g.wasm",
            "--tags",
            "https://example.com/t.scm",
            "--ext",
            ".x",
        ],
        &[
            "x",
            "--grammar",
            "https://example.com/g\"\n[evil]",
            "--tags",
            "https://example.com/t.scm",
            "--ext",
            ".x",
        ],
        &[
            "x",
            "--grammar",
            "http://example.com/g.wasm",
            "--tags",
            "https://example.com/t.scm",
            "--ext",
            ".x",
        ],
        &[
            "x",
            "--grammar",
            "https://example.com/g.wasm",
            "--tags",
            "https://example.com/t.scm",
            "--ext",
            ".x\"\n[evil]",
        ],
    ];
    for args in cases {
        let mut full = vec!["lang", "add"];
        full.extend_from_slice(args);
        let (code, _, stderr) = repo.concord(&full);
        assert_eq!(code, 1, "{args:?}: {stderr}");
        assert!(stderr.contains("languages."), "{args:?}: {stderr}");
        assert!(
            !stderr.contains("[evil]"),
            "the input is not echoed: {stderr}"
        );
    }
    assert_eq!(repo.policy_text(), "");
    assert!(!repo.dir.join(".concord/languages").exists());
}

/// A pin that every machine would refuse at load time would lock every agent
/// out once committed, so `lang add` refuses it first.
#[test]
fn an_extension_of_a_built_in_adapter_is_refused_before_any_download() {
    let repo = Repo::new();
    for ext in [".kt", ".java", ".sql", ".kts"] {
        let (code, _, stderr) = repo.concord(&[
            "lang",
            "add",
            "mylang",
            "--grammar",
            "https://example.com/g.wasm",
            "--tags",
            "https://example.com/t.scm",
            "--ext",
            ext,
        ]);
        assert_eq!(code, 1, "{ext}: {stderr}");
        assert!(stderr.contains("is reserved"), "{ext}: {stderr}");
    }
    assert_eq!(repo.policy_text(), "");
    assert!(!repo.dir.join(".concord/languages").exists());
}

#[test]
fn the_worker_answers_through_the_protocol_only() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../concord-lang-generic/tests/fixtures/python");
    let worker = |name: &str, grammar_sha: &str, tags_sha: &str| {
        Command::new(env!("CARGO_BIN_EXE_concord"))
            .args(["pack-worker", "--name", name, "--grammar"])
            .arg(fixture.join("grammar.wasm"))
            .arg("--tags")
            .arg(fixture.join("tags.scm"))
            .args(["--grammar-sha256", grammar_sha, "--tags-sha256", tags_sha])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    // A bad name is refused before the grammar is touched.
    let out = worker("Bad/Name", GRAMMAR_SHA, TAGS_SHA);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    // Bytes that do not hash to the pin are never loaded.
    for (grammar_sha, tags_sha) in [(TAGS_SHA, TAGS_SHA), (GRAMMAR_SHA, GRAMMAR_SHA)] {
        let out = worker("python", grammar_sha, tags_sha);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("does not match its pinned SHA-256"),
            "{stderr}"
        );
    }
    // Without the hashes, the worker does not start.
    let out = Command::new(env!("CARGO_BIN_EXE_concord"))
        .args(["pack-worker", "--name", "python", "--grammar"])
        .arg(fixture.join("grammar.wasm"))
        .arg("--tags")
        .arg(fixture.join("tags.scm"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    // A good one announces itself with a frame and ends with its input.
    let out = worker("python", GRAMMAR_SHA, TAGS_SHA);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let len = u32::from_le_bytes(out.stdout[..4].try_into().unwrap()) as usize;
    assert_eq!(out.stdout.len(), 4 + len);
    let ready: Value = serde_json::from_slice(&out.stdout[4..]).unwrap();
    assert!(ready["protocol"].is_number(), "{ready}");
}

#[test]
fn a_python_file_the_pack_cannot_parse_stays_at_file_level_and_breaks_nothing() {
    let repo = Repo::new();
    let packs = pack_dir();
    // Over the extractor's 2 MiB cap.
    let line = "value = 1\n";
    repo.write("big.py", &line.repeat(3 * 1024 * 1024 / line.len()));
    repo.commit("a large generated file");
    repo.pin_python(packs.path());

    let (code, value, stderr) = repo.concord(&["index"]);
    assert_eq!(code, 0, "{stderr}\n{value:#}");
    assert!(
        stderr.contains("cannot parse big.py, which stays at file level"),
        "{stderr}"
    );
    let rows = resolve(&repo, "python:Order#*").to_string();
    assert!(rows.contains(TOTAL), "{rows}");
    let checkout = resolve(&repo, "python:checkout").to_string();
    assert!(checkout.contains("python:checkout"), "{checkout}");
    let value = resolve(&repo, "python:value").to_string();
    assert!(!value.contains("python:value"), "{value}");
    let file = resolve(&repo, "file:big.py").to_string();
    assert!(file.contains("file:big.py"), "{file}");

    // The empty result is cached like any facts: no second attempt.
    let (code, _, stderr) = repo.concord(&["index"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(!stderr.contains("big.py"), "{stderr}");
}
