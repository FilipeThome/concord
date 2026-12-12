//! Admission latency against the 100 ms target of the design.
//!
//! The measurement is the round trip of a `declare` call to a running
//! `concord mcp` process: resolution, closure, conflict check and the lease
//! transaction in SQLite. Run it on an optimised build:
//!
//! ```sh
//! cargo test --release -p concord-cli --test latency -- --ignored --nocapture
//! ```

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CLASSES: usize = 2000;
const METHODS: usize = 5;
const DECLARES: usize = 300;

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

/// A repository of `CLASSES` Kotlin classes. Every method calls a method of
/// three other classes, so each symbol has callers and a two-hop closure.
fn corpus(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.name", "bench"]);
    git(dir, &["config", "user.email", "bench@example.com"]);
    std::fs::write(dir.join(".git/info/exclude"), ".concord/\n").unwrap();
    let src = dir.join("src/main/kotlin/bench");
    std::fs::create_dir_all(&src).unwrap();
    for c in 0..CLASSES {
        let mut text = format!("package bench\n\nclass C{c}(");
        let deps: Vec<usize> = [1, 7, 31].iter().map(|d| (c + d) % CLASSES).collect();
        for d in &deps {
            text += &format!("private val c{d}: C{d}, ");
        }
        text += ") {\n";
        for m in 0..METHODS {
            text += &format!("    fun m{m}(x: Int): Int {{\n        var r = x\n");
            for d in &deps {
                text += &format!("        r += c{d}.m{}(r)\n", (m + 1) % METHODS);
            }
            text += "        return r\n    }\n";
        }
        text += "}\n";
        std::fs::write(src.join(format!("C{c}.kt")), text).unwrap();
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "corpus"]);
}

#[test]
#[ignore = "a measurement; run on a release build"]
fn declare_round_trip_stays_under_100_ms() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    corpus(dir);

    let mut child = Command::new(env!("CARGO_BIN_EXE_concord"))
        .arg("--repo")
        .arg(dir)
        .arg("mcp")
        .env_remove("CONCORD_DIR")
        .env_remove("CONCORD_POLICY_REF")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut call = |id: usize, writes: Value, reads: Value| -> (Duration, Value) {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
            "name": "declare",
            "arguments": {"agent": format!("agent-{id}"), "base": "HEAD", "writes": writes, "reads": reads}}});
        let start = Instant::now();
        writeln!(stdin, "{request}").unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let elapsed = start.elapsed();
        let reply: Value = serde_json::from_str(&line).unwrap();
        (elapsed, reply["result"]["structuredContent"].clone())
    };

    // The first call builds the graph of HEAD: indexing, not admission.
    let (index, first) = call(0, json!([{"symbol": "C0#m0", "change": "body"}]), json!([]));
    assert_eq!(first["verdict"], "admit", "{first:#}");

    // Each agent changes the contract of one method, edits a second and reads
    // two more. The lease table grows with every grant, and later intents
    // meet the closures of the earlier ones.
    let mut times = Vec::new();
    let (mut admitted, mut warned, mut blocked) = (0, 0, 0);
    for i in 1..=DECLARES {
        let c = (i * 37) % CLASSES;
        let writes = json!([
            {"symbol": format!("bench.C{c}#m1"), "change": "contract"},
            {"symbol": format!("bench.C{}#m2", (c + 3) % CLASSES), "change": "body"},
        ]);
        let reads = json!([
            format!("bench.C{}#m3", (c + 11) % CLASSES),
            format!("bench.C{}", (c + 13) % CLASSES),
        ]);
        let (elapsed, verdict) = call(i, writes, reads);
        match verdict["verdict"].as_str() {
            Some("admit") => admitted += 1,
            Some("admit_with_warning") => warned += 1,
            Some("block") => blocked += 1,
            other => panic!("unexpected verdict {other:?}: {verdict:#}"),
        }
        times.push(elapsed);
    }
    drop(stdin);
    child.wait().unwrap();

    times.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let at = |q: f64| ms(times[((times.len() - 1) as f64 * q) as usize]);
    println!(
        "corpus: {CLASSES} classes, {} symbols; first call (indexing) {:.0} ms",
        CLASSES * (METHODS + 1),
        ms(index)
    );
    println!("{DECLARES} declares: {admitted} admitted, {warned} with warning, {blocked} blocked");
    println!(
        "round trip: p50 {:.1} ms, p95 {:.1} ms, p99 {:.1} ms, max {:.1} ms",
        at(0.5),
        at(0.95),
        at(0.99),
        ms(*times.last().unwrap())
    );
    assert!(at(0.95) < 100.0, "p95 is {:.1} ms", at(0.95));
}
