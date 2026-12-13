//! End-to-end tests: the real `concord` binary against temporary git
//! repositories holding Kotlin and Java sources. They include the
//! semantic-conflict corpus: pairs of changes that merge cleanly in git and
//! break each other.

use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const CHARGE: &str = "kotlin:com.shop.OrderService#charge(Money)";
const REFUND: &str = "kotlin:com.shop.OrderService#refund(Money)";
const PAY: &str = "kotlin:com.shop.web.CheckoutController#pay(Long)";

const SERVICE_KT: &str = "package com.shop

class OrderService(private val gateway: Gateway) {
    fun charge(amount: Money): Receipt {
        return gateway.authorize(amount)
    }

    fun refund(amount: Money): Receipt {
        return gateway.reverse(amount)
    }
}
";

const FILES: &[(&str, &str)] = &[
    ("src/main/kotlin/com/shop/OrderService.kt", SERVICE_KT),
    (
        "src/main/kotlin/com/shop/Money.kt",
        "package com.shop\n\ndata class Money(val cents: Long)\n",
    ),
    (
        "src/main/kotlin/com/shop/Receipt.kt",
        "package com.shop\n\nclass Receipt\n",
    ),
    (
        "src/main/java/com/shop/Gateway.java",
        "package com.shop;\n\npublic interface Gateway {\n    Receipt authorize(Money amount);\n    Receipt reverse(Money amount);\n}\n",
    ),
    (
        "src/main/kotlin/com/shop/web/CheckoutController.kt",
        "package com.shop.web\n\nimport com.shop.Money\nimport com.shop.OrderService\n\nclass CheckoutController(private val orders: OrderService) {\n    fun pay(cents: Long) {\n        orders.charge(Money(cents))\n    }\n}\n",
    ),
    (
        "src/main/java/com/shop/web/RefundJob.java",
        "package com.shop.web;\n\nimport com.shop.Money;\nimport com.shop.OrderService;\n\npublic class RefundJob {\n    private final OrderService orders;\n\n    public RefundJob(OrderService orders) { this.orders = orders; }\n\n    public void run(Money m) {\n        orders.refund(m);\n    }\n}\n",
    ),
    (
        "src/test/kotlin/com/shop/OrderServiceTest.kt",
        "package com.shop\n\nclass OrderServiceTest {\n    @Test\n    fun charges() {\n        val service = OrderService(FakeGateway())\n        service.charge(Money(1))\n    }\n}\n",
    ),
    (
        "db/migration/V1__init.sql",
        "create table orders (id bigint primary key);\n",
    ),
    (
        "build.gradle.kts",
        "dependencies {\n    implementation(\"org.springframework.boot:spring-boot-starter-web:3.3.0\")\n}\n",
    ),
];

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
        // Concord's state directory lives next to .git; keep it untracked.
        std::fs::write(repo.dir.join(".git/info/exclude"), ".concord/\n").unwrap();
        for (path, text) in FILES {
            repo.write(path, text);
        }
        repo.commit("base");
        repo
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn edit(&self, rel: &str, from: &str, to: &str) {
        let path = self.dir.join(rel);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{rel} does not contain {from:?}");
        std::fs::write(path, text.replace(from, to)).unwrap();
    }

    fn git_raw(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = Command::new("git");
        c.arg("-C")
            .arg(&self.dir)
            .args(args)
            .env_remove("CONCORD_LEASE")
            .env_remove("CONCORD_TOKEN")
            .env_remove("CONCORD_DIR");
        c.envs(env.iter().copied());
        c.output().unwrap()
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self.git_raw(args, &[]);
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
            .env_remove("CONCORD_DIR");
        c
    }

    /// Runs concord; returns the exit code, parsed stdout and stderr.
    fn concord(&self, args: &[&str]) -> (i32, Value, String) {
        let out = self.command().args(args).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
        (out.status.code().unwrap(), value, stderr)
    }

    fn ok(&self, args: &[&str]) -> Value {
        let (code, value, stderr) = self.concord(args);
        assert_eq!(code, 0, "concord {args:?} failed: {stderr}\n{value:#}");
        value
    }

    fn declare(&self, intent: Value) -> (i32, Value, String) {
        let mut intent = intent;
        if intent.get("base").is_none() {
            intent["base"] = json!("HEAD");
        }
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
        let value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        (
            out.status.code().unwrap(),
            value,
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }

    fn admitted(&self, intent: Value) -> (String, String) {
        let (code, out, stderr) = self.declare(intent);
        assert_eq!(code, 0, "{stderr}\n{out:#}");
        (
            out["lease_id"].as_str().unwrap().to_string(),
            out["fencing_token"].to_string(),
        )
    }
}

fn write(symbol: &str, change: &str) -> Value {
    json!({"symbol": symbol, "change": change})
}

fn first_conflict(out: &Value) -> &Value {
    assert_eq!(out["verdict"], "block", "{out:#}");
    &out["conflicts"][0]
}

#[test]
fn admission_catches_dependency_conflicts_and_keeps_parallelism() {
    let repo = Repo::new();
    let index = repo.ok(&["index"]);
    assert!(index["symbols"].as_u64().unwrap() > 20, "{index:#}");
    assert!(index["edges"].as_u64().unwrap() > 5, "{index:#}");

    // A changes the contract of OrderService.charge.
    let (code, a, _) = repo.declare(json!({
        "agent": "A", "description": "Add idempotency key to charge",
        "writes": [write("OrderService#charge", "contract")],
    }));
    assert_eq!(
        (code, &a["verdict"], &a["fencing_token"]),
        (0, &json!("admit"), &json!(1))
    );
    let a_lease = a["lease_id"].as_str().unwrap().to_string();

    // (a) B edits the body of an existing caller, in another file: rule 3.
    let (code, b, _) =
        repo.declare(json!({"agent": "B", "writes": [write("CheckoutController#pay", "body")]}));
    assert_eq!(code, 2);
    let hit = first_conflict(&b);
    assert_eq!(hit["rule"], "contract_closure");
    assert_eq!(hit["lease_id"], a_lease.as_str());
    assert_eq!(
        hit["explanation"],
        format!("B.writes({PAY}) -> calls -> {CHARGE} <- A.contract")
    );
    assert!(b["estimated_release"].as_i64().unwrap() > 0);
    assert!(b["lease_id"].is_null());

    // (b) B adds a new class that will call charge, and says so in reads: rule 2.
    let (code, b, _) = repo.declare(json!({
        "agent": "B", "writes": [write("kotlin:com.shop.promo.Promo", "add")], "reads": ["OrderService#charge"],
    }));
    assert_eq!(code, 2);
    assert_eq!(first_conflict(&b)["rule"], "contract_read");

    // Body edits of another function in the very same file run in parallel.
    let (code, c, _) =
        repo.declare(json!({"agent": "C", "writes": [write("OrderService#refund", "body")]}));
    assert_eq!(
        (code, &c["verdict"], &c["fencing_token"]),
        (0, &json!("admit"), &json!(2))
    );

    // why: A holds charge directly and its caller through the closure.
    let why = repo.ok(&["why", "OrderService#charge"]);
    assert_eq!(
        (&why["rows"][0]["agent"], &why["rows"][0]["mode"]),
        (&json!("A"), &json!("write-contract"))
    );
    assert_eq!(why["rows"][0]["why"], "Add idempotency key to charge");
    let why = repo.ok(&["why", "CheckoutController#pay"]);
    assert_eq!(why["rows"][0]["mode"], "closure");
    assert!(
        why["rows"][0]["why"]
            .as_str()
            .unwrap()
            .contains(&format!("{PAY} -> calls -> {CHARGE}")),
        "{why:#}"
    );

    // Two body edits in one file, both active at once.
    repo.ok(&["release", "--lease", &a_lease]);
    let (code, e, _) =
        repo.declare(json!({"agent": "E", "writes": [write("OrderService#charge", "body")]}));
    assert_eq!((code, &e["verdict"]), (0, &json!("admit")));
    let status = repo.ok(&["status"]);
    let agents: Vec<&str> = status["active"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["agent"].as_str().unwrap())
        .collect();
    assert_eq!(agents, ["C", "E"]);

    // A queued intent is granted when the blocking lease is released.
    let (code, h, _) = repo.declare(
        json!({"agent": "H", "queue": true, "writes": [write("OrderService#charge", "body")]}),
    );
    assert_eq!(
        (code, &h["verdict"], &h["state"]),
        (2, &json!("block"), &json!("queued"))
    );
    let released = repo.ok(&["release", "--lease", e["lease_id"].as_str().unwrap()]);
    assert_eq!(released["woken"][0]["agent"], "H");
    assert_eq!(released["woken"][0]["lease_id"], h["lease_id"]);

    // Duplicate Flyway version: a plain write-write conflict on a new symbol.
    let (code, _, _) =
        repo.declare(json!({"agent": "F", "writes": [write("flyway:2@db/migration", "add")]}));
    assert_eq!(code, 0);
    let (code, g, _) =
        repo.declare(json!({"agent": "G", "writes": [write("flyway:2@db/migration", "add")]}));
    assert_eq!(code, 2);
    assert_eq!(first_conflict(&g)["rule"], "write_write");

    // A pattern that matches nothing is an error, not a silent admit.
    let (code, _, stderr) =
        repo.declare(json!({"agent": "Z", "writes": [write("OrderService#nope", "body")]}));
    assert_eq!(code, 1);
    assert!(stderr.contains("matches no symbol"), "{stderr}");
    let (code, _, stderr) = repo.declare(
        json!({"agent": "Z", "base": "no-such-rev", "writes": [write("flyway:9@db/migration", "add")]}),
    );
    assert_eq!(code, 1);
    assert!(stderr.contains("unknown revision"), "{stderr}");

    // extend: the delta is checked; the token is kept.
    let c_lease = c["lease_id"].as_str().unwrap();
    let (code, out, _) = repo.concord(&[
        "extend",
        "--lease",
        c_lease,
        "--write",
        "OrderService#charge=body",
    ]);
    assert_eq!(
        (code, &out["verdict"]),
        (2, &json!("block")),
        "H holds charge"
    );
    let out = repo.ok(&["extend", "--lease", c_lease, "--read", "Gateway#reverse"]);
    assert_eq!(
        (&out["verdict"], &out["fencing_token"]),
        (&json!("admit"), &json!(2))
    );
    let beat = repo.ok(&["heartbeat", "--lease", c_lease, "--ttl", "60"]);
    assert!(beat["expires_at"].as_i64().unwrap() > 0);

    // query: the Java interface is a callee of the Kotlin service.
    let callees = repo.ok(&["query", "callees", "OrderService#refund"]);
    assert_eq!(
        callees["rows"][0]["symbol"],
        "java:com.shop.Gateway#reverse(Money)"
    );
    let closure = repo.ok(&["query", "closure", "Gateway#reverse", "--hops", "2"]);
    let reached: Vec<&str> = closure["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["symbol"].as_str().unwrap())
        .collect();
    assert_eq!(reached, ["java:com.shop.web.RefundJob#run(Money)", REFUND]);
}

/// Builds the corpus: main gets A's work (a signature change and a rename,
/// with every existing caller updated); `feature-b` is written against the
/// old contracts and touches only new files, so git merges it cleanly.
fn corpus(repo: &Repo) {
    let base = repo.git(&["rev-parse", "HEAD"]);
    repo.edit(
        "src/main/kotlin/com/shop/OrderService.kt",
        "fun charge(amount: Money): Receipt",
        "fun charge(amount: Money, key: String): Receipt",
    );
    repo.edit(
        "src/main/kotlin/com/shop/OrderService.kt",
        "fun refund(",
        "fun giveBack(",
    );
    repo.edit(
        "src/main/kotlin/com/shop/web/CheckoutController.kt",
        "orders.charge(Money(cents))",
        "orders.charge(Money(cents), \"k\")",
    );
    repo.edit(
        "src/main/java/com/shop/web/RefundJob.java",
        "orders.refund(m)",
        "orders.giveBack(m)",
    );
    repo.edit(
        "src/test/kotlin/com/shop/OrderServiceTest.kt",
        "service.charge(Money(1))",
        "service.charge(Money(1), \"k\")",
    );
    repo.commit("A: idempotency key, rename refund");

    repo.git(&["checkout", "-q", "-b", "feature-b", &base]);
    repo.write(
        "src/main/kotlin/com/shop/promo/Promo.kt",
        "package com.shop.promo\n\nimport com.shop.Money\nimport com.shop.OrderService\n\nclass Promo(private val orders: OrderService) {\n    fun apply() {\n        orders.charge(Money(1))\n    }\n}\n",
    );
    repo.write(
        "src/main/java/com/shop/web/Audit.java",
        "package com.shop.web;\n\nimport com.shop.Money;\nimport com.shop.OrderService;\n\npublic class Audit {\n    private final OrderService orders;\n\n    public Audit(OrderService orders) { this.orders = orders; }\n\n    public void run(Money m) {\n        orders.refund(m);\n    }\n}\n",
    );
    repo.commit("B: promo and audit");
    repo.git(&["checkout", "-q", "main"]);
}

fn find<'a>(report: &'a Value, list: &str, field: &str, value: &str) -> Option<&'a Value> {
    report[list]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c[field] == value)
}

#[test]
fn verify_catches_conflicts_that_merge_cleanly_in_git() {
    let repo = Repo::new();
    // (c) B adds a new caller but declares no read: admission cannot see it.
    let (lease, token) = repo
        .admitted(json!({"agent": "B", "writes": [write("kotlin:com.shop.promo.Promo", "add")]}));
    corpus(&repo);

    // Git sees nothing wrong.
    let merged = repo.git_raw(&["merge-tree", "--write-tree", "main", "feature-b"], &[]);
    assert!(merged.status.success(), "the corpus must merge cleanly");

    let (code, report, stderr) = repo.concord(&[
        "verify",
        "--branch",
        "feature-b",
        "--lease",
        &lease,
        "--token",
        &token,
    ]);
    assert_eq!(code, 2, "{stderr}\n{report:#}");
    assert_eq!(report["ok"], false);
    assert_eq!(report["textual_conflicts"], json!([]));
    assert!(report["fencing_error"].is_null(), "{report:#}");

    // Signature change + new caller.
    let stale = find(&report, "semantic_conflicts", "kind", "stale_caller")
        .unwrap_or_else(|| panic!("{report:#}"));
    assert_eq!(stale["symbol"], CHARGE);
    assert_eq!(stale["dependent"], "kotlin:com.shop.promo.Promo#apply()");
    assert_eq!(
        stale["dependent_file"],
        "src/main/kotlin/com/shop/promo/Promo.kt"
    );
    assert_eq!(
        (&stale["changed_by"], &stale["edge"]),
        (&json!("target"), &json!("calls"))
    );
    // Rename + new reference, across languages.
    let live = find(&report, "semantic_conflicts", "kind", "live_reference")
        .unwrap_or_else(|| panic!("{report:#}"));
    assert_eq!(live["symbol"], REFUND);
    assert_eq!(live["dependent"], "java:com.shop.web.Audit#run(Money)");
    assert_eq!(
        report["semantic_conflicts"].as_array().unwrap().len(),
        2,
        "{report:#}"
    );

    // Scope audit: Promo was declared, Audit was not.
    let undeclared: Vec<&str> = report["undeclared_writes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["symbol"].as_str().unwrap())
        .collect();
    assert!(
        undeclared.contains(&"java:com.shop.web.Audit"),
        "{undeclared:?}"
    );
    assert!(
        undeclared.iter().all(|s| !s.contains("Promo")),
        "{undeclared:?}"
    );
    assert_eq!(report["undeclared_writes"][0]["agent"], "B");

    // Targeted tests and the command that would run them.
    assert_eq!(report["tests"], json!(["com.shop.OrderServiceTest"]));
    assert!(report["test_command"].is_null());
    assert_eq!(report["released"], false);

    // A wrong fencing token is rejected.
    let (code, report, _) = repo.concord(&[
        "verify",
        "--branch",
        "feature-b",
        "--lease",
        &lease,
        "--token",
        "999",
    ]);
    assert_eq!(code, 2);
    assert!(
        report["fencing_error"]
            .as_str()
            .unwrap()
            .contains("does not match"),
        "{report:#}"
    );

    // Without a lease every write is undeclared.
    let (_, report, _) = repo.concord(&["verify", "--branch", "feature-b"]);
    assert!(
        find(
            &report,
            "undeclared_writes",
            "symbol",
            "kotlin:com.shop.promo.Promo"
        )
        .is_some()
    );
    assert_eq!(
        report["undeclared_writes"][0]["reason"],
        "no lease was presented"
    );

    // A branch written against the new contracts passes and releases.
    repo.git(&["checkout", "-q", "-b", "feature-c", "main"]);
    repo.write(
        "src/main/kotlin/com/shop/promo/Promo.kt",
        "package com.shop.promo\n\nimport com.shop.Money\nimport com.shop.OrderService\n\nclass Promo(private val orders: OrderService) {\n    fun apply() {\n        orders.charge(Money(1), \"promo\")\n    }\n}\n",
    );
    repo.commit("C: promo against the new contract");
    repo.git(&["checkout", "-q", "main"]);
    let report = repo.ok(&[
        "verify",
        "--branch",
        "feature-c",
        "--lease",
        &lease,
        "--token",
        &token,
        "--release",
    ]);
    assert_eq!(
        (&report["ok"], &report["released"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(report["undeclared_writes"], json!([]));
    assert_eq!(repo.ok(&["status"])["active"], json!([]));
    // The released lease no longer passes the fencing check.
    let (code, report, _) = repo.concord(&[
        "verify",
        "--branch",
        "feature-c",
        "--lease",
        &lease,
        "--token",
        &token,
    ]);
    assert_eq!(code, 2);
    assert!(
        report["fencing_error"]
            .as_str()
            .unwrap()
            .contains("released"),
        "{report:#}"
    );
}

#[test]
fn policy_comes_from_the_target_branch() {
    let repo = Repo::new();
    repo.git(&["checkout", "-q", "-b", "feature"]);
    // The branch tries to relax the policy and configure a test runner.
    repo.write(
        "concord.toml",
        "strict = false\n[verify]\ntest_command = [\"definitely-not-a-program\"]\n",
    );
    repo.edit(
        "src/main/kotlin/com/shop/OrderService.kt",
        "return gateway.authorize(amount)",
        "val receipt = gateway.authorize(amount)\n        return receipt",
    );
    repo.write("docs/notes.md", "notes\n");
    repo.commit("feature");
    repo.git(&["checkout", "-q", "main"]);

    // Non-strict target: undeclared writes are reported, the check passes.
    let report = repo.ok(&["verify", "--branch", "feature"]);
    assert!(
        find(&report, "undeclared_writes", "symbol", "file:docs/notes.md").is_some(),
        "{report:#}"
    );
    assert!(
        find(&report, "undeclared_writes", "symbol", CHARGE).is_some(),
        "{report:#}"
    );
    // The file is only an echo of the function that changed inside it.
    assert!(
        find(
            &report,
            "undeclared_writes",
            "symbol",
            "file:src/main/kotlin/com/shop/OrderService.kt"
        )
        .is_none()
    );
    assert!(
        report["test_command"].is_null(),
        "the branch's own test_command must be ignored"
    );

    // Strict target: the same branch fails, whatever its own concord.toml says.
    repo.write(
        "concord.toml",
        "strict = true\n[verify]\ntest_command = [\"gradle\", \"test\"]\ntest_arg = \"--tests\"\n",
    );
    repo.commit("strict policy");
    let (code, report, _) = repo.concord(&["verify", "--branch", "feature"]);
    assert_eq!(code, 2);
    let failures: Vec<&str> = report["failures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    assert!(
        failures.iter().any(|f| f.contains("under strict policy")),
        "{report:#}"
    );
    // Both sides added concord.toml: git cannot merge it, and says so here.
    assert_eq!(report["textual_conflicts"], json!(["concord.toml"]));
    assert_eq!(report["semantic_conflicts"], json!([]));

    // An uncommitted edit of the policy file changes nothing: an agent
    // cannot relax the thresholds from its own work tree.
    repo.write("concord.toml", "max_hop = 3\n");
    repo.ok(&["status"]);
    // A broken committed policy is an error, not a silent default.
    repo.commit("broken policy");
    let (code, _, stderr) = repo.concord(&["status"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("concord.toml"), "{stderr}");
}

/// The test runner writes to its stdout. That output must not reach
/// Concord's stdout, which carries the JSON report or the MCP stream.
#[test]
fn a_chatty_test_runner_does_not_corrupt_stdout() {
    let repo = Repo::new();
    // Prints its arguments on stdout and exits 0.
    repo.write(
        "concord.toml",
        "[verify]\ntest_command = [\"git\", \"rev-parse\", \"--sq-quote\"]\n",
    );
    repo.commit("policy");
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.edit(
        "src/main/kotlin/com/shop/OrderService.kt",
        "return gateway.authorize(amount)",
        "val receipt = gateway.authorize(amount)\n        return receipt",
    );
    repo.commit("feature");
    repo.git(&["checkout", "-q", "main"]);

    let out = repo
        .command()
        .args(["verify", "--branch", "feature", "--run-tests"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).expect("stdout is one JSON report");
    assert_eq!(report["test_exit_code"], 0, "{report:#}");
    assert_eq!(report["tests"], json!(["com.shop.OrderServiceTest"]));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("com.shop.OrderServiceTest"),
        "the runner's output goes to stderr"
    );

    // The same over MCP: every stdout line is still a protocol message.
    let mut child = repo
        .command()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "verify", "arguments": {"branch": "feature", "run_tests": true}}})
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "{stdout}");
    let reply: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(reply["result"]["structuredContent"]["test_exit_code"], 0);
}

/// Two new migration files with one version have different paths, so git
/// merges them and the application fails at start-up.
#[test]
fn duplicate_migration_versions_are_caught_at_both_gates() {
    let repo = Repo::new();
    // Admission: the file paths differ, the version they add is the same.
    let (a, _) = repo.admitted(
        json!({"agent": "A", "writes": [write("file:db/migration/V2__add_status.sql", "add")]}),
    );
    let (code, b, _) = repo.declare(
        json!({"agent": "B", "writes": [write("file:db/migration/V2__add_total.sql", "add")]}),
    );
    assert_eq!(code, 2);
    let hit = first_conflict(&b);
    assert_eq!(hit["symbol"], "flyway:2@db/migration");
    assert_eq!(hit["lease_id"], a.as_str());
    // A different version is free. Extending it into version 2 is not.
    let (c, _) = repo.admitted(
        json!({"agent": "C", "writes": [write("file:db/migration/V3__add_total.sql", "add")]}),
    );
    let (code, extended, _) = repo.concord(&[
        "extend",
        "--lease",
        &c,
        "--write",
        "file:db/migration/V2__late.sql=add",
    ]);
    assert_eq!(code, 2, "{extended:#}");
    assert_eq!(first_conflict(&extended)["symbol"], "flyway:2@db/migration");

    // Merge time: nobody declared anything, the trees merge cleanly.
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.write(
        "db/migration/V2__add_total.sql",
        "alter table orders add total bigint;\n",
    );
    repo.commit("feature migration");
    repo.git(&["checkout", "-q", "main"]);
    repo.write(
        "db/migration/V2__add_status.sql",
        "alter table orders add status text;\n",
    );
    repo.commit("main migration");
    let merged = repo.git_raw(&["merge-tree", "--write-tree", "main", "feature"], &[]);
    assert!(merged.status.success());
    let (code, report, _) = repo.concord(&["verify", "--branch", "feature"]);
    assert_eq!(code, 2, "{report:#}");
    let dup = find(&report, "semantic_conflicts", "kind", "duplicate_migration")
        .unwrap_or_else(|| panic!("{report:#}"));
    assert_eq!(dup["symbol"], "flyway:2@db/migration");
    assert_eq!(dup["dependent_file"], "db/migration/V2__add_total.sql");
}

/// One version in two directories is a normal Flyway layout (one directory
/// per database vendor, one history per service) and passes.
#[test]
fn one_migration_version_per_directory_is_not_a_duplicate() {
    let repo = Repo::new();
    repo.write("db/vendor/h2/V1__init.sql", "create table t (id int);\n");
    repo.write(
        "db/vendor/postgresql/V1__init.sql",
        "create table t (id int);\n",
    );
    repo.commit("vendors");
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.write("db/vendor/h2/V2__c.sql", "alter table t add c int;\n");
    repo.write(
        "db/vendor/postgresql/V2__c.sql",
        "alter table t add c int;\n",
    );
    repo.commit("both vendors");
    repo.git(&["checkout", "-q", "main"]);
    // Main moves on in another service's directory with the same version.
    repo.write("svc-b/db/V2__b.sql", "create table b (id int);\n");
    repo.commit("service b");
    let report = repo.ok(&["verify", "--branch", "feature"]);
    assert_eq!(report["semantic_conflicts"], json!([]), "{report:#}");

    // `V2_0` is the same version as `V2` to Flyway.
    repo.git(&["checkout", "-q", "feature"]);
    repo.write("db/vendor/h2/V2_0__d.sql", "alter table t add d int;\n");
    repo.commit("same version, other spelling");
    repo.git(&["checkout", "-q", "main"]);
    let (code, report, _) = repo.concord(&["verify", "--branch", "feature"]);
    assert_eq!(code, 2, "{report:#}");
    let dup = find(&report, "semantic_conflicts", "kind", "duplicate_migration").unwrap();
    assert_eq!(dup["symbol"], "flyway:2@db/vendor/h2");
}

/// Under strict policy a declared migration passes when its version already
/// exists in another directory, and when it is backfilled into one vendor.
#[test]
fn a_declared_migration_passes_strict_audit_in_a_second_directory() {
    let repo = Repo::new();
    repo.write("concord.toml", "strict = true\n");
    repo.write("svc-a/db/V7__a.sql", "create table a (id int);\n");
    repo.write(
        "build.gradle.kts",
        "dependencies {\n    implementation(\"org.x:lib:1.0\")\n}\n",
    );
    repo.commit("strict, service a");
    let (lease, token) = repo.admitted(json!({"agent": "A", "writes": [
        write("file:svc-b/db/V7__b.sql", "add"),
        write("file:svc-b/build.gradle.kts", "add")]}));
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.write("svc-b/db/V7__b.sql", "create table b (id int);\n");
    // A second build file that declares a dependency the first one has.
    repo.write(
        "svc-b/build.gradle.kts",
        "dependencies {\n    implementation(\"org.x:lib:1.0\")\n}\n",
    );
    repo.git(&["add", "-A"]);
    let staged = repo
        .command()
        .args(["hook", "pre-commit"])
        .env("CONCORD_LEASE", &lease)
        .env("CONCORD_TOKEN", &token)
        .output()
        .unwrap();
    assert!(
        staged.status.success(),
        "{}",
        String::from_utf8_lossy(&staged.stderr)
    );
    repo.commit("service b");
    repo.git(&["checkout", "-q", "main"]);
    let report = repo.ok(&[
        "verify", "--branch", "feature", "--lease", &lease, "--token", &token,
    ]);
    assert_eq!(report["undeclared_writes"], json!([]), "{report:#}");

    // Without the grant the same branch fails.
    let (code, report, _) = repo.concord(&["verify", "--branch", "feature"]);
    assert_eq!(code, 2, "{report:#}");
}

/// An existing module declares a dependency, or a class name, that another
/// module already has. The grant on the file that gained it is enough.
#[test]
fn a_grant_on_the_file_that_gains_a_shared_key_covers_it() {
    let repo = Repo::new();
    repo.write("concord.toml", "strict = true\n");
    repo.write(
        "svc-b/build.gradle.kts",
        "dependencies {\n    implementation(\"org.x:other:1.0\")\n}\n",
    );
    // A third module with its own copy of the interface.
    const GATEWAY: &str = "package com.shop;\n\npublic interface Gateway {\n    Receipt authorize(Money amount);\n    Receipt reverse(Money amount);\n}\n";
    const COPY: &str = "svc-c/src/main/java/com/shop/Gateway.java";
    repo.write(COPY, GATEWAY);
    repo.commit("strict, second module");
    let (lease, token) = repo.admitted(json!({"agent": "A", "writes": [
        write("file:svc-b/build.gradle.kts", "body"),
        write("file:svc-b/src/main/java/com/shop/Gateway.java", "add")]}));
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.edit(
        "svc-b/build.gradle.kts",
        "dependencies {\n",
        "dependencies {\n    implementation(\"org.springframework.boot:spring-boot-starter-web:3.3.0\")\n",
    );
    // The same interface name as the root module's.
    repo.write(
        "svc-b/src/main/java/com/shop/Gateway.java",
        &GATEWAY.replace("}\n", "    Receipt extra(Money amount);\n}\n"),
    );
    repo.commit("module b");
    repo.git(&["checkout", "-q", "main"]);
    let (_, report, stderr) = repo.concord(&[
        "verify", "--branch", "feature", "--lease", &lease, "--token", &token,
    ]);
    assert_eq!(
        report["undeclared_writes"],
        json!([]),
        "{stderr}\n{report:#}"
    );
    assert_eq!(report["ok"], true, "{report:#}");

    // A new method in the third module's copy, under a `body` grant on that
    // file. The root module's file has the same class name and is not
    // touched: it needs no grant.
    let repo = Repo::new();
    repo.write("concord.toml", "strict = true\n");
    repo.write(COPY, GATEWAY);
    repo.commit("strict, third module");
    let (lease, token) =
        repo.admitted(json!({"agent": "A", "writes": [write(&format!("file:{COPY}"), "body")]}));
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.edit(COPY, "}\n", "    Receipt later(Money amount);\n}\n");
    repo.commit("one more method");
    repo.git(&["checkout", "-q", "main"]);
    let (_, report, stderr) = repo.concord(&[
        "verify", "--branch", "feature", "--lease", &lease, "--token", &token,
    ]);
    assert_eq!(
        report["undeclared_writes"],
        json!([]),
        "{stderr}\n{report:#}"
    );
    assert_eq!(report["ok"], true, "{report:#}");
}

/// A lease on a whole file was planned before a commit added a method to
/// it. The method is not in that lease's expansion, but its file is held:
/// another agent writing the method is blocked on the file.
#[test]
fn a_file_lease_blocks_writes_to_a_method_added_after_it() {
    const SERVICE: &str = "src/main/kotlin/com/shop/OrderService.kt";
    const VOID: &str = "kotlin:com.shop.OrderService#void(Money)";
    let repo = Repo::new();
    repo.admitted(json!({"agent": "A", "writes": [write(&format!("file:{SERVICE}"), "body")]}));
    repo.edit(
        SERVICE,
        "    fun refund(",
        "    fun void(amount: Money): Receipt {\n        return gateway.reverse(amount)\n    }\n\n    fun refund(",
    );
    repo.commit("void");
    let (code, out, stderr) = repo.declare(json!({"agent": "B", "writes": [write(VOID, "body")]}));
    assert_eq!(code, 2, "{stderr}\n{out:#}");
    let hit = first_conflict(&out);
    assert_eq!(hit["rule"], "write_write", "{out:#}");
    assert_eq!(hit["agent"], "A", "{out:#}");
    assert_eq!(hit["symbol"], format!("file:{SERVICE}"), "{out:#}");
}

/// An `add` grant on a new file covers what is new in it. It does not cover
/// a rename, a delete or a contract change of something that existed.
#[test]
fn an_add_grant_does_not_cover_changes_to_what_already_existed() {
    const OLD: &str = "src/main/kotlin/com/shop/OrderService.kt";
    const MOVED: &str = "src/main/kotlin/com/shop/Moved.kt";
    // Declares an `add` of `added`, applies `change` on a branch and returns
    // the undeclared writes that verify reports under strict policy.
    let undeclared = |added: &str, change: &dyn Fn(&Repo)| -> Value {
        let repo = Repo::new();
        repo.write("concord.toml", "strict = true\n");
        repo.commit("strict");
        let (lease, token) = repo
            .admitted(json!({"agent": "A", "writes": [write(&format!("file:{added}"), "add")]}));
        repo.git(&["checkout", "-q", "-b", "feature"]);
        change(&repo);
        repo.commit("change");
        repo.git(&["checkout", "-q", "main"]);
        let (code, report, stderr) = repo.concord(&[
            "verify", "--branch", "feature", "--lease", &lease, "--token", &token,
        ]);
        assert_eq!(code, 2, "{stderr}\n{report:#}");
        report["undeclared_writes"].clone()
    };
    let has = |list: &Value, symbol: &str, change: &str| {
        assert!(
            list.as_array()
                .unwrap()
                .iter()
                .any(|u| u["symbol"] == symbol && u["change"] == change),
            "no {change} of {symbol} in {list:#}"
        );
    };

    // The class moves to a new file and a method is renamed on the way.
    let list = undeclared(MOVED, &|repo| {
        repo.write(MOVED, &SERVICE_KT.replace("fun charge(", "fun bill("));
        std::fs::remove_file(repo.dir.join(OLD)).unwrap();
    });
    has(&list, CHARGE, "rename");
    has(&list, &format!("file:{OLD}"), "delete");

    // The class moves and loses a method.
    let list = undeclared(MOVED, &|repo| {
        let cut = SERVICE_KT.find("    fun refund").unwrap();
        repo.write(MOVED, &format!("{}}}\n", &SERVICE_KT[..cut]));
        std::fs::remove_file(repo.dir.join(OLD)).unwrap();
    });
    has(&list, REFUND, "delete");

    // A new migration of an existing version, and the existing one rewritten.
    let list = undeclared("svc-b/db/V1__b.sql", &|repo| {
        repo.write("svc-b/db/V1__b.sql", "create table b (id int);\n");
        repo.write("db/migration/V1__init.sql", "drop table orders;\n");
    });
    has(&list, "flyway:1@db/migration", "contract");

    // A new module with a dependency the root has, and the root's bumped.
    let list = undeclared("svc-b/build.gradle.kts", &|repo| {
        let root = std::fs::read_to_string(repo.dir.join("build.gradle.kts")).unwrap();
        repo.write("svc-b/build.gradle.kts", &root);
        repo.edit("build.gradle.kts", "3.3.0", "3.4.0");
    });
    has(
        &list,
        "gradle:org.springframework.boot:spring-boot-starter-web",
        "contract",
    );

    // A granted new module, and a second new module nobody declared, both
    // with a dependency the root has.
    let list = undeclared("svc-b/build.gradle.kts", &|repo| {
        let root = std::fs::read_to_string(repo.dir.join("build.gradle.kts")).unwrap();
        repo.write("svc-b/build.gradle.kts", &root);
        repo.write("svc-c/build.gradle.kts", &root.replace("3.3.0", "9.9.9"));
    });
    has(
        &list,
        "gradle:org.springframework.boot:spring-boot-starter-web",
        "contract",
    );

    // The same with a key that is new: one file granted, one not.
    let list = undeclared("svc-b/db/V9__b.sql", &|repo| {
        repo.write("svc-b/db/V9__b.sql", "create table b (id int);\n");
        repo.write("svc-c/db/V9__c.sql", "create table c (id int);\n");
    });
    has(&list, "flyway:9@svc-c/db", "add");

    // A granted new file, and an existing file nobody declared, both gain a
    // dependency that is new.
    let list = undeclared("svc-b/build.gradle.kts", &|repo| {
        let line = "    implementation(\"org.z:fresh:1.0\")\n";
        repo.write(
            "svc-b/build.gradle.kts",
            &format!("dependencies {{\n{line}}}\n"),
        );
        repo.edit(
            "build.gradle.kts",
            "dependencies {\n",
            &format!("dependencies {{\n{line}"),
        );
    });
    has(&list, "gradle:org.z:fresh", "add");
}

/// A repository without `main` or `master` still takes its policy from a
/// commit, never from an uncommitted edit.
#[test]
fn policy_is_committed_even_without_a_main_branch() {
    let repo = Repo::new();
    repo.git(&["branch", "-m", "trunk"]);
    repo.write("concord.toml", "strict = true\n");
    repo.commit("strict");
    repo.write("concord.toml", "this is not toml at all [\n");
    repo.ok(&["status"]);
    // The first call recorded the branch; every work tree shares it.
    assert_eq!(repo.git(&["config", "concord.policyRef"]), "trunk");
    // A commit on an agent's own branch does not change the policy either.
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.commit("broken policy on a branch");
    repo.ok(&["status"]);
    // On the shared branch it does, and a broken file is an error.
    repo.git(&["checkout", "-q", "trunk"]);
    repo.git(&["merge", "-q", "--ff-only", "feature"]);
    let (code, _, stderr) = repo.concord(&["status"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("concord.toml at trunk"), "{stderr}");

    // A detached HEAD in a repository without any known branch: no guess.
    let repo = Repo::new();
    repo.git(&["checkout", "-q", "--detach"]);
    repo.git(&["branch", "-D", "main"]);
    let (code, _, stderr) = repo.concord(&["status"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("concord.policyRef"), "{stderr}");
}

/// With Mergiraf installed, `hooks install` makes it the merge driver for
/// Kotlin and Java, and both a real merge and the trial merge of `verify`
/// resolve a conflict that is only textual. Skipped without Mergiraf.
#[test]
fn mergiraf_resolves_a_conflict_that_is_only_textual() {
    let present = Command::new("mergiraf")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !present {
        eprintln!("mergiraf is not on PATH: skipped");
        return;
    }
    const FILE: &str = "src/main/kotlin/com/shop/Receipt.kt";
    let with = |method: &str| {
        format!("package com.shop\n\nclass Receipt {{\n    fun id(): Int = 1\n{method}}}\n")
    };
    let repo = Repo::new();
    repo.write(FILE, &with(""));
    repo.commit("a class with one method");
    let installed = repo.ok(&["hooks", "install"]);
    assert_eq!(installed["mergiraf"], true);
    // Installing twice does not repeat the attribute lines.
    repo.ok(&["hooks", "install"]);
    let attributes = std::fs::read_to_string(repo.dir.join(".git/info/attributes")).unwrap();
    assert_eq!(attributes, "*.kt merge=mergiraf\n*.java merge=mergiraf\n");

    // Both sides add a method at the same place.
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.write(FILE, &with("\n    fun left(): Int = 2\n"));
    repo.commit("left");
    repo.git(&["checkout", "-q", "main"]);
    repo.write(FILE, &with("\n    fun right(): Int = 3\n"));
    repo.commit("right");

    let report = repo.ok(&["verify", "--branch", "feature"]);
    assert_eq!(report["textual_conflicts"], json!([]), "{report:#}");
    repo.git(&["merge", "-q", "--no-edit", "feature"]);
    let merged = std::fs::read_to_string(repo.dir.join(FILE)).unwrap();
    assert!(
        merged.contains("fun left()") && merged.contains("fun right()"),
        "{merged}"
    );
    assert!(!merged.contains("<<<<<<<"), "{merged}");
}

/// A pattern is not a key: `holders` looks up what it matches. Tests the
/// branch deleted are not offered to the runner.
#[test]
fn holders_by_pattern_and_tests_that_still_exist() {
    let repo = Repo::new();
    let (first, _) =
        repo.admitted(json!({"agent": "A", "writes": [write("OrderService#charge", "body")]}));
    let holders = repo.ok(&["query", "holders", "OrderService#*"]);
    let rows = holders["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{holders:#}");
    assert_eq!(
        (&rows[0]["symbol"], &rows[0]["agent"]),
        (&json!(CHARGE), &json!("A"))
    );

    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.edit(
        "src/main/kotlin/com/shop/OrderService.kt",
        "return gateway.authorize(amount)",
        "val receipt = gateway.authorize(amount)\n        return receipt",
    );
    repo.commit("body change");
    repo.git(&["checkout", "-q", "main"]);
    let report = repo.ok(&["verify", "--branch", "feature"]);
    assert_eq!(report["tests"], json!(["com.shop.OrderServiceTest"]));

    repo.git(&["checkout", "-q", "feature"]);
    std::fs::remove_file(
        repo.dir
            .join("src/test/kotlin/com/shop/OrderServiceTest.kt"),
    )
    .unwrap();
    repo.commit("the test is gone");
    repo.git(&["checkout", "-q", "main"]);
    let report = repo.ok(&["verify", "--branch", "feature"]);
    assert_eq!(report["tests"], json!([]), "{report:#}");
    assert_eq!(
        report["removed_tests"],
        json!(["com.shop.OrderServiceTest"])
    );

    // Asked to run the tests, verify does not pass a branch that removed
    // the ones covering its change...
    let (code, report, _) = repo.concord(&["verify", "--branch", "feature", "--run-tests"]);
    assert_eq!(code, 2, "{report:#}");
    let failure = report["failures"][0].as_str().unwrap();
    assert!(failure.contains("com.shop.OrderServiceTest"), "{report:#}");
    // ...unless the lease declared the removal.
    repo.ok(&["release", "--lease", &first]);
    let (lease, token) = repo.admitted(json!({"agent": "A", "writes": [
        write("OrderService#charge", "body"),
        write("file:src/test/kotlin/com/shop/OrderServiceTest.kt", "delete")]}));
    let report = repo.ok(&[
        "verify",
        "--branch",
        "feature",
        "--run-tests",
        "--lease",
        &lease,
        "--token",
        &token,
    ]);
    assert_eq!(
        report["removed_tests"],
        json!(["com.shop.OrderServiceTest"])
    );
}

/// Each directory of migrations is a history of its own.
#[test]
fn the_same_migration_version_in_two_directories_does_not_block() {
    let repo = Repo::new();
    repo.admitted(json!({"agent": "A", "writes": [write("file:svc-a/db/V5__a.sql", "add")]}));
    repo.admitted(json!({"agent": "B", "writes": [write("file:svc-b/db/V5__b.sql", "add")]}));
    let (code, c, _) =
        repo.declare(json!({"agent": "C", "writes": [write("file:svc-a/db/V5__c.sql", "add")]}));
    assert_eq!(code, 2);
    assert_eq!(first_conflict(&c)["symbol"], "flyway:5@svc-a/db");
    assert_eq!(first_conflict(&c)["agent"], "A");
    // A version without a directory is ambiguous and refused.
    let (code, _, stderr) =
        repo.declare(json!({"agent": "D", "writes": [write("flyway:5", "add")]}));
    assert_eq!(code, 1);
    assert!(stderr.contains("which directory"), "{stderr}");
    // An existing version is found by the short pattern, in every directory.
    let rows = repo.ok(&["query", "resolve", "flyway:1"]);
    assert_eq!(rows["rows"][0]["symbol"], "flyway:1@db/migration");
}

/// Strict audit of things git tracks besides ordinary file contents, and of
/// grants that are weaker or narrower than the change.
#[test]
fn strict_audit_sees_modes_links_submodules_and_narrow_grants() {
    const KT: &str = "src/main/kotlin/com/shop";
    // Declares `writes`, lets `change` stage and edit, commits on a branch
    // and verifies it under strict policy.
    let run = |setup: &dyn Fn(&Repo), writes: Value, change: &dyn Fn(&Repo)| -> (i32, Value) {
        let repo = Repo::new();
        repo.write("concord.toml", "strict = true\n");
        setup(&repo);
        repo.commit("strict");
        let (lease, token) = repo.admitted(json!({"agent": "A", "writes": writes}));
        repo.git(&["checkout", "-q", "-b", "feature"]);
        change(&repo);
        repo.git(&[
            "commit",
            "-q",
            "--no-verify",
            "--allow-empty",
            "-m",
            "change",
        ]);
        repo.git(&["checkout", "-q", "-f", "main"]);
        let (code, report, stderr) = repo.concord(&[
            "verify", "--branch", "feature", "--lease", &lease, "--token", &token,
        ]);
        assert_ne!(code, 1, "{stderr}");
        (code, report)
    };
    let nothing = |_: &Repo| {};
    let money = || json!([write(&format!("file:{KT}/Money.kt"), "body")]);
    let has = |report: &Value, symbol: &str, change: &str| {
        assert!(
            report["undeclared_writes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u["symbol"] == symbol && u["change"] == change),
            "no {change} of {symbol} in {report:#}"
        );
    };

    // A mode change alone.
    let (code, report) = run(&nothing, money(), &|repo| {
        repo.git(&["update-index", "--chmod=+x", &format!("{KT}/Receipt.kt")]);
    });
    assert_eq!(code, 2);
    has(&report, &format!("file:{KT}/Receipt.kt"), "body");

    // A symbolic link. Its blob is the target path, not source text.
    let (code, report) = run(&nothing, money(), &|repo| {
        repo.write("target.txt", "src/main/kotlin/com/shop/Money.kt");
        let blob = repo.git(&["hash-object", "-w", "target.txt"]);
        std::fs::remove_file(repo.dir.join("target.txt")).unwrap();
        repo.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{blob},{KT}/Link.kt"),
        ]);
    });
    assert_eq!(code, 2);
    has(&report, &format!("file:{KT}/Link.kt"), "add");
    assert!(find(&report, "changes", "symbol", "kotlin:src").is_none());

    // A submodule pointer.
    let (code, report) = run(&nothing, money(), &|repo| {
        let commit = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{commit},vendor/lib"),
        ]);
    });
    assert_eq!(code, 2);
    has(&report, "file:vendor/lib", "add");

    // A rename that only changes the case of the name.
    let (code, report) = run(&nothing, money(), &|repo| {
        repo.git(&[
            "mv",
            "-f",
            &format!("{KT}/Receipt.kt"),
            &format!("{KT}/receipt.kt"),
        ]);
    });
    assert_eq!(code, 2);
    has(&report, &format!("file:{KT}/Receipt.kt"), "rename");

    // A clean filter: what is committed is what counts. The edit below is
    // removed by the filter, so nothing was written.
    let (code, report) = run(
        &|repo| {
            repo.write(".gitattributes", "*.kt filter=strip\n");
            repo.git(&["config", "filter.strip.clean", "sed /SECRET/d"]);
        },
        money(),
        &|repo| {
            repo.edit(
                &format!("{KT}/Receipt.kt"),
                "class Receipt",
                "// SECRET\nclass Receipt",
            );
            repo.git(&["add", "-A"]);
        },
    );
    assert_eq!(code, 0, "{report:#}");
    assert_eq!(report["changes"], json!([]));

    // `contract` on a class does not cover deleting it.
    let (code, report) = run(
        &|repo| {
            repo.write(
                &format!("{KT}/Lonely.kt"),
                "package com.shop\n\nclass Lonely\n",
            )
        },
        json!([write("kotlin:com.shop.Lonely", "contract")]),
        &|repo| {
            repo.git(&["rm", "-q", &format!("{KT}/Lonely.kt")]);
        },
    );
    assert_eq!(code, 2);
    has(&report, "kotlin:com.shop.Lonely", "delete");

    // A `rename` grant does not cover the file the new name lands in.
    let (code, report) = run(
        &nothing,
        json!([write("OrderService#charge", "rename")]),
        &|repo| {
            let method = "    fun charge(amount: Money): Receipt {\n        return gateway.authorize(amount)\n    }\n";
            repo.edit(&format!("{KT}/OrderService.kt"), &format!("{method}\n"), "");
            repo.write(
                &format!("{KT}/Receipt.kt"),
                &format!("package com.shop\n\nclass Receipt(private val gateway: Gateway) {{\n{method}}}\n"),
            );
            repo.git(&["add", "-A"]);
        },
    );
    assert_eq!(code, 2);
    has(&report, CHARGE, "rename");

    // `contract` on one build file does not cover the same dependency
    // changed in another build file.
    let (code, report) = run(
        &|repo| {
            let root = std::fs::read_to_string(repo.dir.join("build.gradle.kts")).unwrap();
            repo.write("svc-a/build.gradle.kts", &root);
        },
        json!([write("file:svc-a/build.gradle.kts", "contract")]),
        &|repo| {
            repo.edit("build.gradle.kts", "3.3.0", "3.4.0");
            repo.git(&["add", "-A"]);
        },
    );
    assert_eq!(code, 2);
    has(
        &report,
        "gradle:org.springframework.boot:spring-boot-starter-web",
        "contract",
    );
}

/// Declaring the new name as an `add` does not cover renaming the old one.
#[test]
fn a_rename_is_not_covered_by_adding_the_new_name() {
    let repo = Repo::new();
    let (lease, token) = repo.admitted(json!({"agent": "A", "writes": [
        write("kotlin:com.shop.OrderService#bill(Money)", "add")]}));
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.edit(
        "src/main/kotlin/com/shop/OrderService.kt",
        "fun charge(",
        "fun bill(",
    );
    repo.commit("rename");
    repo.git(&["checkout", "-q", "main"]);
    let (_, report, stderr) = repo.concord(&[
        "verify", "--branch", "feature", "--lease", &lease, "--token", &token,
    ]);
    let undeclared = find(&report, "undeclared_writes", "symbol", CHARGE)
        .unwrap_or_else(|| panic!("{stderr}\n{report:#}"));
    assert_eq!(undeclared["change"], "rename");
}

#[test]
fn commit_hook_enforces_fencing_and_reports_undeclared_writes() {
    let repo = Repo::new();
    let installed = repo.ok(&["hooks", "install"]);
    assert_eq!(installed["hooks"].as_array().unwrap().len(), 2);
    let hook = std::fs::read_to_string(repo.dir.join(".git/hooks/pre-commit")).unwrap();
    assert!(hook.contains("hook pre-commit"), "{hook}");
    // Installing again is fine; a foreign hook is not overwritten.
    repo.ok(&["hooks", "install"]);
    std::fs::write(
        repo.dir.join(".git/hooks/pre-push"),
        "#!/bin/sh\necho mine\n",
    )
    .unwrap();
    let (code, _, stderr) = repo.concord(&["hooks", "install"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("--force"), "{stderr}");
    repo.ok(&["hooks", "install", "--force"]);

    let (lease, token) =
        repo.admitted(json!({"agent": "A", "writes": [write("OrderService#charge", "body")]}));
    let commit = |token: &str| {
        repo.git(&["add", "-A"]);
        let out = repo.git_raw(
            &["commit", "-q", "-m", "work"],
            &[("CONCORD_LEASE", &lease), ("CONCORD_TOKEN", token)],
        );
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    repo.edit(
        "src/main/kotlin/com/shop/OrderService.kt",
        "return gateway.authorize(amount)",
        "val receipt = gateway.authorize(amount)\n        return receipt",
    );
    let (ok, stderr) = commit("41");
    assert!(
        !ok && stderr.contains("does not match"),
        "a stale token must be rejected: {stderr}"
    );
    let (ok, stderr) = commit(&token);
    assert!(ok, "{stderr}");
    assert!(!stderr.contains("undeclared"), "{stderr}");

    // An undeclared write is reported but, without strict policy, allowed.
    repo.edit(
        "src/main/kotlin/com/shop/OrderService.kt",
        "return gateway.reverse(amount)",
        "val back = gateway.reverse(amount)\n        return back",
    );
    let (ok, stderr) = commit(&token);
    assert!(ok, "{stderr}");
    assert!(
        stderr.contains(&format!("undeclared write: {REFUND}")),
        "{stderr}"
    );

    // Once the lease is released its token is worthless.
    repo.ok(&["release", "--lease", &lease]);
    repo.edit(
        "src/main/kotlin/com/shop/OrderService.kt",
        "return receipt",
        "return receipt.also { }",
    );
    let (ok, stderr) = commit(&token);
    assert!(!ok && stderr.contains("released"), "{stderr}");

    // Mergiraf is configured only when it is installed.
    let has_mergiraf = Command::new("mergiraf")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert_eq!(installed["mergiraf"], has_mergiraf);
    let driver = repo.git_raw(&["config", "--get", "merge.mergiraf.driver"], &[]);
    assert_eq!(driver.status.success(), has_mergiraf);
}

#[test]
fn mcp_server_exposes_the_six_operations() {
    let repo = Repo::new();
    let head = repo.git(&["rev-parse", "HEAD"]);
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "declare", "arguments": {
            "agent": "mcp-agent", "base": head, "writes": [write("OrderService#charge", "contract")]}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "query", "arguments": {"kind": "callers", "symbol": "OrderService#charge"}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "verify", "arguments": {"branch": "main"}}}),
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "drop_database", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 8, "method": "resources/list"}),
    ];
    let mut child = repo
        .command()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for r in &requests {
            writeln!(stdin, "{r}").unwrap();
        }
        writeln!(stdin, "this is not json").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Stdout carries protocol messages only: every line parses.
    let replies: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let reply = |id: u64| {
        replies
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("no reply {id}"))
    };
    assert_eq!(replies.len(), 9, "the notification gets no reply");

    assert_eq!(reply(1)["result"]["serverInfo"]["name"], "concord");
    assert_eq!(reply(1)["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(reply(2)["result"], json!({}));
    let names: Vec<&str> = reply(3)["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "declare",
            "extend",
            "heartbeat",
            "release",
            "verify",
            "query"
        ]
    );

    let declared = &reply(4)["result"];
    assert_eq!(declared["isError"], false);
    assert_eq!(declared["structuredContent"]["verdict"], "admit");
    let text: Value =
        serde_json::from_str(declared["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text["fencing_token"], 1);

    let callers: Vec<&str> = reply(5)["result"]["structuredContent"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["symbol"].as_str().unwrap())
        .collect();
    assert_eq!(callers, ["kotlin:com.shop.OrderServiceTest#charges()", PAY]);
    assert_eq!(reply(6)["result"]["structuredContent"]["ok"], true);
    assert_eq!(reply(7)["result"]["isError"], true);
    assert_eq!(reply(8)["error"]["code"], -32601);
    assert_eq!(replies.last().unwrap()["error"]["code"], -32700);

    // The lease granted over MCP is visible to the CLI: one shared table.
    assert_eq!(repo.ok(&["status"])["active"][0]["agent"], "mcp-agent");
}

#[test]
fn leases_are_shared_between_work_trees() {
    let repo = Repo::new();
    let other = repo.dir.parent().unwrap().join(format!(
        "{}-wt",
        repo.dir.file_name().unwrap().to_string_lossy()
    ));
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "agent-b",
        other.to_str().unwrap(),
    ]);
    repo.admitted(json!({"agent": "A", "writes": [write("OrderService#charge", "contract")]}));

    // An agent working in the other work tree sees A's lease.
    let out = Command::new(env!("CARGO_BIN_EXE_concord"))
        .current_dir(&other)
        .args(["query", "holders", "OrderService#charge"])
        .env_remove("CONCORD_DIR")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let holders: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(holders["rows"][0]["agent"], "A");

    // Hooks installed from a linked work tree go where git runs them from:
    // the shared hooks directory, not the work tree's private git directory.
    let out = Command::new(env!("CARGO_BIN_EXE_concord"))
        .current_dir(&other)
        .args(["hooks", "install"])
        .env_remove("CONCORD_DIR")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for hook in ["pre-commit", "pre-push"] {
        assert!(repo.dir.join(".git/hooks").join(hook).is_file(), "{hook}");
    }
    assert!(
        other.join(".git").is_file(),
        "a linked work tree has no hooks directory"
    );
    repo.git(&["worktree", "remove", "--force", other.to_str().unwrap()]);
}

/// Architecture fitness: the core depends on no other Concord crate, and the
/// store only on the core.
#[test]
fn crate_dependencies_point_inward() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(workspace)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: Value = serde_json::from_slice(&out.stdout).unwrap();
    let internal = |name: &str| -> Vec<String> {
        let package = meta["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("no crate {name}"));
        let mut deps: Vec<String> = package["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["kind"].is_null())
            .map(|d| d["name"].as_str().unwrap().to_string())
            .filter(|n| n.starts_with("concord-"))
            .collect();
        deps.sort();
        deps
    };
    assert_eq!(internal("concord-core"), Vec::<String>::new());
    assert_eq!(internal("concord-store"), ["concord-core"]);
    assert_eq!(internal("concord-graph"), ["concord-core"]);
    assert_eq!(
        internal("concord-lang-kotlin"),
        ["concord-core", "concord-graph"]
    );
    assert_eq!(
        internal("concord-lang-java"),
        ["concord-core", "concord-graph"]
    );
    assert_eq!(
        internal("concord-verify"),
        ["concord-core", "concord-graph", "concord-store"]
    );
    // Only the CLI downloads and runs WebAssembly: the MCP server, and the
    // pack crate it uses, link neither an HTTP client nor a wasm runtime.
    assert_eq!(internal("concord-packs"), ["concord-core", "concord-graph"]);
    let out = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args([
            "tree",
            "-p",
            "concord-mcp",
            "-e",
            "normal",
            "--prefix",
            "none",
        ])
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8_lossy(&out.stdout);
    assert!(tree.contains("concord-packs"), "{tree}");
    for forbidden in ["ureq", "wasmtime", "concord-lang-generic"] {
        assert!(
            !tree.lines().any(|l| l.starts_with(forbidden)),
            "concord-mcp depends on {forbidden}:\n{tree}"
        );
    }
}

fn skill_install(dir: &Path, args: &[&str]) -> (i32, Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_concord"))
        .arg("--repo")
        .arg(dir)
        .args(["skill", "install"])
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn the_skill_installs_for_any_agent_and_reinstalls_cleanly() {
    let repo = Repo::new();
    let agents_md = repo.dir.join("AGENTS.md");
    std::fs::write(&agents_md, "# House rules\n\nUse tabs.\n").unwrap();

    // From a subdirectory: the skill still lands at the repository root.
    let sub = repo.dir.join("src/main");
    let (code, out, stderr) = skill_install(&sub, &["--agents-md"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(out["files"].as_array().unwrap().len(), 5, "{out:#}");
    for dir in [".agents/skills", ".claude/skills"] {
        let skill = std::fs::read_to_string(repo.dir.join(dir).join("concord/SKILL.md")).unwrap();
        assert!(skill.starts_with("---"), "{dir}");
        assert!(skill.contains("name: concord"), "{dir}");
        assert!(
            repo.dir
                .join(dir)
                .join("concord/references/guide.md")
                .is_file()
        );
    }
    let first = std::fs::read_to_string(&agents_md).unwrap();
    assert!(first.starts_with("# House rules\n\nUse tabs.\n"), "{first}");
    assert!(first.contains("Declare before you edit."));
    assert!(!first.contains("name: concord"), "front matter leaked");

    // A second run changes nothing and does not duplicate the block.
    let (code, _, stderr) = skill_install(&repo.dir, &["--agents-md"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(std::fs::read_to_string(&agents_md).unwrap(), first);
    assert_eq!(first.matches("<!-- concord:begin -->").count(), 1);

    // A damaged block is refused and the file is left alone.
    let damaged = first.replace("<!-- concord:end -->", "");
    std::fs::write(&agents_md, &damaged).unwrap();
    let (code, _, stderr) = skill_install(&repo.dir, &["--agents-md"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("AGENTS.md"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&agents_md).unwrap(), damaged);

    // No Concord state was created by installing the skill.
    assert!(!repo.dir.join(".concord").exists());
}

#[test]
fn the_skill_goes_to_a_chosen_directory_and_spares_foreign_files() {
    // Not a git repository: --dir needs none.
    let tmp = tempfile::tempdir().unwrap();
    let skills = tmp.path().join("my agent/skills");
    let flag = skills.to_str().unwrap();
    let (code, out, stderr) = skill_install(tmp.path(), &["--dir", flag]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(out["files"].as_array().unwrap().len(), 2, "{out:#}");
    assert_eq!(out["agents_md"], Value::Null);
    let skill = skills.join("concord/SKILL.md");
    assert!(skill.is_file());
    assert!(!tmp.path().join(".claude").exists());

    // Someone else's skill of the same name is kept unless forced, and a
    // refusal writes nothing at all.
    let guide = skills.join("concord/references/guide.md");
    // It may even claim the same name, or not be readable as text.
    std::fs::write(&skill, [0xff, 0xfe, b'm', 0, b'e', 0]).unwrap();
    let (code, _, _) = skill_install(tmp.path(), &["--dir", flag]);
    assert_eq!(code, 1);
    assert_eq!(std::fs::read(&skill).unwrap().len(), 6);
    std::fs::write(&skill, "---\nname: concord\n---\nmine\n").unwrap();
    std::fs::remove_file(&guide).unwrap();
    let (code, _, stderr) = skill_install(tmp.path(), &["--dir", flag]);
    assert_eq!(code, 1);
    assert!(stderr.contains("--force"), "{stderr}");
    assert!(std::fs::read_to_string(&skill).unwrap().contains("mine"));
    assert!(!guide.exists());
    let (code, _, stderr) = skill_install(tmp.path(), &["--dir", flag, "--force"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        std::fs::read_to_string(&skill)
            .unwrap()
            .contains("name: concord")
    );

    // A target that cannot be written stops the run before the first write.
    let good = tmp.path().join("good");
    let bad = tmp.path().join("bad");
    std::fs::create_dir_all(bad.join("concord")).unwrap();
    std::fs::write(bad.join("concord/references"), "a file").unwrap();
    let (code, _, _) = skill_install(
        tmp.path(),
        &[
            "--dir",
            good.to_str().unwrap(),
            "--dir",
            bad.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1);
    assert!(!good.exists());
    assert!(!bad.join("concord/SKILL.md").exists());

    // The defaults need a repository; AGENTS.md and --dir cannot be global.
    let (code, _, _) = skill_install(tmp.path(), &["--global", "--dir", flag]);
    assert_eq!(code, 2);
    let (code, _, _) = skill_install(tmp.path(), &[]);
    assert_eq!(code, 1);
    let (code, _, _) = skill_install(tmp.path(), &["--global", "--agents-md"]);
    assert_eq!(code, 2);
}
