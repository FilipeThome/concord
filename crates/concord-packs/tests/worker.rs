//! The client, the adapter and the transport loop against a real child
//! process: the stub worker of this crate, which needs no grammar.

use concord_core::LanguagePin;
use concord_graph::{LanguageAdapter, SourceFile};
use concord_packs::{
    Cache, Client, ExtractError, FileFailure, MAX_FRAME_BYTES, PackAdapter, Timeouts, adapters_for,
};
use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const WORKER: &str = env!("CARGO_BIN_EXE_concord-packs-stub-worker");

/// Generous: a healthy worker is never the one that times out.
const PATIENT: Timeouts = Timeouts {
    startup: Duration::from_secs(60),
    per_file: Duration::from_secs(60),
};

/// A short per-file limit for workers that are expected to hang.
const QUICK: Timeouts = Timeouts {
    startup: Duration::from_secs(60),
    per_file: Duration::from_millis(400),
};

/// How far past its limit a timed-out call may return.
const SLACK: Duration = Duration::from_secs(5);

/// The files a stub worker leaves next to its grammar path.
struct Stub {
    _dir: Option<tempfile::TempDir>,
    grammar: PathBuf,
}

impl Stub {
    fn at(grammar: PathBuf) -> Stub {
        Stub {
            _dir: None,
            grammar,
        }
    }

    fn beside(&self, suffix: &str) -> PathBuf {
        PathBuf::from(format!("{}.{suffix}", self.grammar.display()))
    }

    /// How many worker processes were started.
    fn starts(&self) -> usize {
        std::fs::read_to_string(self.beside("starts"))
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    /// Whether the worker started last still exists: it holds a loopback
    /// listener for as long as it lives.
    fn alive(&self) -> bool {
        let port: u16 = std::fs::read_to_string(self.beside("port"))
            .expect("the worker wrote its port")
            .parse()
            .unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok()
    }
}

/// A client for the stub behaviour called `name`.
fn client(name: &str, timeouts: Timeouts) -> (Stub, Client) {
    let dir = tempfile::tempdir().unwrap();
    let grammar = dir.path().join("grammar.wasm");
    let tags = dir.path().join("tags.scm");
    let client = Client::new(WORKER, name, &grammar, &tags, timeouts).unwrap();
    let stub = Stub {
        _dir: Some(dir),
        grammar,
    };
    (stub, client)
}

fn keys(facts: &concord_graph::FileFacts) -> Vec<&str> {
    facts.symbols.iter().map(|s| s.key.as_str()).collect()
}

/// The call fails, names the pack, and leaves no process behind.
fn fails_and_kills(stub: &Stub, client: &mut Client, name: &str) -> String {
    let err = format!("{:#}", client.extract("x").unwrap_err());
    assert!(err.contains(&format!("language pack `{name}`")), "{err}");
    assert!(!client.is_running());
    assert!(!stub.alive(), "the worker survived: {err}");
    err
}

#[test]
fn a_worker_starts_on_the_first_file_and_answers_every_file_after_it() {
    let (stub, mut client) = client("answer", PATIENT);
    assert_eq!(stub.starts(), 0);
    assert!(!client.is_running());

    let first = client.extract("alpha").unwrap();
    assert_eq!(keys(&first), ["answer:alpha"]);
    let unicode = client.extract("é \"quoted\"\n\u{0}").unwrap();
    assert_eq!(unicode.symbols[0].name, "é \"quoted\"\n\u{0}");
    let large = "x".repeat(1024 * 1024);
    assert_eq!(client.extract(&large).unwrap().symbols[0].name, large);

    assert!(client.is_running());
    assert_eq!(stub.starts(), 1);
    assert!(stub.alive());
}

#[test]
fn a_worker_that_hangs_is_killed_and_the_call_fails_within_the_limit() {
    let (stub, mut client) = client("hang", QUICK);
    let started = Instant::now();
    let err = fails_and_kills(&stub, &mut client, "hang");
    let took = started.elapsed();
    assert!(err.contains("did not answer within"), "{err}");
    assert!(
        matches!(
            client.extract("x"),
            Err(ExtractError::File {
                failure: FileFailure::Timeout(limit),
                ..
            }) if limit == QUICK.per_file
        ),
        "a timeout belongs to the file"
    );
    assert!(took >= QUICK.per_file, "{took:?}");
    assert!(took < QUICK.per_file + SLACK, "{took:?}");

    // The next file gets a new worker.
    fails_and_kills(&stub, &mut client, "hang");
    assert_eq!(stub.starts(), 3);
}

#[test]
fn a_worker_that_never_becomes_ready_is_killed_at_the_startup_limit() {
    let limits = Timeouts {
        startup: Duration::from_millis(400),
        per_file: Duration::from_secs(60),
    };
    let (stub, mut client) = client("hang-startup", limits);
    let started = Instant::now();
    let err = fails_and_kills(&stub, &mut client, "hang-startup");
    let took = started.elapsed();
    assert!(err.contains("did not become ready within"), "{err}");
    assert!(took >= limits.startup, "{took:?}");
    assert!(took < limits.startup + SLACK, "{took:?}");
    // Not about any one file: the pack is broken.
    assert!(matches!(client.extract("x"), Err(ExtractError::Pack(_))));
}

#[test]
fn a_worker_that_stops_reading_cannot_block_the_caller_on_a_large_file() {
    let (stub, mut client) = client("deaf", QUICK);
    // Far more than a pipe buffers: a write on the calling thread would
    // never return.
    let large = "x".repeat(8 * 1024 * 1024);
    let started = Instant::now();
    let err = format!("{:#}", client.extract(&large).unwrap_err());
    let took = started.elapsed();
    assert!(err.contains("did not answer within"), "{err}");
    assert!(took < QUICK.per_file + SLACK, "{took:?}");
    assert!(!client.is_running());
    assert!(!stub.alive());
}

#[test]
fn a_worker_that_exits_in_the_middle_of_a_frame_fails_that_file() {
    let (stub, mut client) = client("exit-mid-frame", PATIENT);
    for _ in 0..2 {
        let err = client.extract("x").unwrap_err();
        assert!(
            matches!(
                err,
                ExtractError::File {
                    failure: FileFailure::Crashed,
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(!client.is_running());
    }
    assert_eq!(stub.starts(), 2);
}

#[test]
fn a_worker_that_answers_garbage_is_killed() {
    for name in ["garbage", "oversize", "chatty-startup", "old-protocol"] {
        let (stub, mut client) = client(name, PATIENT);
        let started = Instant::now();
        fails_and_kills(&stub, &mut client, name);
        // Refused on sight, not by waiting for a timeout.
        assert!(started.elapsed() < Duration::from_secs(30), "{name}");
        // Only an answer too large for a frame is about the file.
        let err = client.extract("x").unwrap_err();
        match name {
            "oversize" => assert!(
                matches!(
                    err,
                    ExtractError::File {
                        failure: FileFailure::AnswerTooLarge(_),
                        ..
                    }
                ),
                "{err:?}"
            ),
            _ => assert!(matches!(err, ExtractError::Pack(_)), "{name}: {err:?}"),
        }
    }
}

#[test]
fn an_error_response_fails_the_file_and_the_next_file_gets_a_new_worker() {
    let (stub, mut client) = client("answer", PATIENT);
    assert_eq!(keys(&client.extract("one").unwrap()), ["answer:one"]);
    let err = client.extract("fail").unwrap_err();
    assert!(
        matches!(
            &err,
            ExtractError::File { pack, failure: FileFailure::Refused(m) }
                if pack == "answer" && m == "the stub refuses this file"
        ),
        "{err:?}"
    );
    let err = format!("{err:#}");
    assert_eq!(err, "language pack `answer`: the stub refuses this file");
    assert!(!client.is_running());
    assert!(!stub.alive());
    assert_eq!(keys(&client.extract("two").unwrap()), ["answer:two"]);
    assert_eq!(stub.starts(), 2);
}

#[test]
fn a_frame_left_over_from_an_earlier_file_is_never_read_as_the_next_answer() {
    let (stub, mut client) = client("twice", PATIENT);
    assert_eq!(keys(&client.extract("one").unwrap()), ["twice:one"]);
    // Give the second copy of the answer time to arrive.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(keys(&client.extract("two").unwrap()), ["twice:two"]);
    assert_eq!(stub.starts(), 2);
}

#[test]
fn a_file_too_large_for_a_frame_is_refused_without_starting_a_worker() {
    let (stub, mut client) = client("answer", PATIENT);
    let err = client.extract(&"x".repeat(MAX_FRAME_BYTES)).unwrap_err();
    assert!(format!("{err:#}").contains("language pack `answer`"));
    assert!(
        matches!(
            err,
            ExtractError::File {
                failure: FileFailure::RequestTooLarge(_),
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(stub.starts(), 0);
}

#[test]
fn dropping_or_stopping_the_client_kills_its_worker() {
    let (stub, mut client) = client("answer", PATIENT);
    client.extract("one").unwrap();
    assert!(stub.alive());
    client.stop();
    assert!(!stub.alive());

    client.extract("two").unwrap();
    assert!(stub.alive());
    drop(client);
    assert!(!stub.alive());
    assert_eq!(stub.starts(), 2);
}

/// A cache holding the two files of one pack, and its pin.
fn installed(dir: &Path, extensions: &[&str]) -> (Cache, LanguagePin) {
    let cache = Cache::new(dir.join("languages"));
    let pin = LanguagePin {
        extensions: extensions.iter().map(|e| (*e).to_owned()).collect(),
        grammar: "https://example.com/grammar.wasm".into(),
        grammar_sha256: cache.insert(b"grammar").unwrap(),
        tags: "https://example.com/tags.scm".into(),
        tags_sha256: cache.insert(b"tags").unwrap(),
    };
    (cache, pin)
}

fn adapter(cache: &Cache, name: &str, pin: &LanguagePin) -> PackAdapter {
    adapter_with(cache, name, pin, PATIENT)
}

fn adapter_with(cache: &Cache, name: &str, pin: &LanguagePin, timeouts: Timeouts) -> PackAdapter {
    let pins: BTreeMap<String, LanguagePin> = [(name.to_owned(), pin.clone())].into();
    adapters_for(&pins, cache, Path::new(WORKER), 1, timeouts, &[])
        .unwrap()
        .remove(0)
}

fn source<'a>(path: &'a str, text: &'a str) -> SourceFile<'a> {
    SourceFile { path, text }
}

#[test]
fn a_pack_adapter_extracts_through_its_worker_from_any_thread() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, pin) = installed(dir.path(), &[".stub"]);
    let adapter = adapter(&cache, "answer", &pin);
    let stub = Stub::at(cache.path(&pin.grammar_sha256).unwrap());
    // Building the adapter starts nothing.
    assert_eq!(stub.starts(), 0);

    std::thread::scope(|scope| {
        for n in 0..4 {
            let adapter = &adapter;
            scope.spawn(move || {
                let text = format!("file{n}");
                let file = SourceFile {
                    path: "src/a.stub",
                    text: &text,
                };
                let facts = adapter.extract(&file).unwrap();
                assert_eq!(keys(&facts), [format!("answer:{text}")]);
            });
        }
    });
    assert_eq!(stub.starts(), 1);

    // The worker is told which bytes it may load.
    let args = std::fs::read_to_string(stub.beside("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    for (flag, sha) in [
        ("--grammar-sha256", &pin.grammar_sha256),
        ("--tags-sha256", &pin.tags_sha256),
    ] {
        let at = args.iter().position(|a| *a == flag).expect(flag);
        assert_eq!(args.get(at + 1), Some(&sha.as_str()), "{args:?}");
    }
}

#[test]
fn a_file_the_worker_refuses_or_hangs_on_has_no_facts_and_the_next_file_still_extracts() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, pin) = installed(dir.path(), &[".stub"]);
    let adapter = adapter_with(&cache, "answer", &pin, QUICK);
    let stub = Stub::at(cache.path(&pin.grammar_sha256).unwrap());

    let refused = adapter.extract(&source("src/bad.stub", "fail")).unwrap();
    assert_eq!(refused, concord_graph::FileFacts::default());
    assert!(!stub.alive());
    let next = adapter.extract(&source("src/a.stub", "one")).unwrap();
    assert_eq!(keys(&next), ["answer:one"]);
    assert_eq!(stub.starts(), 2);

    let started = Instant::now();
    let hung = adapter.extract(&source("src/slow.stub", "sleep")).unwrap();
    assert_eq!(hung, concord_graph::FileFacts::default());
    assert!(started.elapsed() < QUICK.per_file + SLACK);
    assert!(!stub.alive());
    let next = adapter.extract(&source("src/b.stub", "two")).unwrap();
    assert_eq!(keys(&next), ["answer:two"]);
    assert_eq!(stub.starts(), 3);

    let crashed = adapter.extract(&source("src/c.stub", "crash")).unwrap();
    assert_eq!(crashed, concord_graph::FileFacts::default());
    let next = adapter.extract(&source("src/d.stub", "three")).unwrap();
    assert_eq!(keys(&next), ["answer:three"]);
    assert_eq!(stub.starts(), 4);
}

#[test]
fn a_pack_whose_worker_cannot_start_still_fails_every_file() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, pin) = installed(dir.path(), &[".stub"]);
    let missing = dir.path().join("no-such-worker");
    let client = Client::for_pin(&missing, "answer", &pin, &cache, QUICK).unwrap();
    let adapter = PackAdapter::new(pin.clone(), 1, client);
    let err = format!(
        "{:#}",
        adapter.extract(&source("src/a.stub", "one")).unwrap_err()
    );
    assert!(err.contains("cannot extract src/a.stub"), "{err}");
    assert!(err.contains("cannot start the worker"), "{err}");

    // A worker that never becomes ready is no file's fault either.
    let limits = Timeouts {
        startup: Duration::from_millis(400),
        per_file: Duration::from_secs(60),
    };
    let adapter = adapter_with(&cache, "hang-startup", &pin, limits);
    let err = format!(
        "{:#}",
        adapter.extract(&source("src/a.stub", "one")).unwrap_err()
    );
    assert!(err.contains("did not become ready within"), "{err}");
}

#[test]
fn a_pack_adapter_refuses_symbols_keyed_under_another_language() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, pin) = installed(dir.path(), &[".stub"]);
    let adapter = adapter(&cache, "answer", &pin);
    let stub = Stub::at(cache.path(&pin.grammar_sha256).unwrap());
    let forged = SourceFile {
        path: "src/a.stub",
        text: "forge",
    };
    let err = format!("{:#}", adapter.extract(&forged).unwrap_err());
    assert!(err.contains("outside `answer:`"), "{err}");
    assert!(!stub.alive());
}

#[test]
fn a_pack_file_changed_after_the_adapter_was_built_is_never_handed_to_a_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (cache, pin) = installed(dir.path(), &[".stub"]);
    let adapter = adapter(&cache, "answer", &pin);
    let stub = Stub::at(cache.path(&pin.grammar_sha256).unwrap());
    let file = SourceFile {
        path: "src/a.stub",
        text: "one",
    };

    std::fs::write(cache.path(&pin.tags_sha256).unwrap(), b"tampered").unwrap();
    let err = format!("{:#}", adapter.extract(&file).unwrap_err());
    assert!(err.contains("corrupt"), "{err}");
    assert_eq!(stub.starts(), 0);

    std::fs::remove_file(cache.path(&pin.tags_sha256).unwrap()).unwrap();
    let err = format!("{:#}", adapter.extract(&file).unwrap_err());
    assert!(
        err.ends_with(
            "language pack `answer` is pinned but not installed; run `concord lang sync`"
        ),
        "{err}"
    );
    assert_eq!(stub.starts(), 0);

    // Once the file is back, the same adapter works.
    cache.insert(b"tags").unwrap();
    assert_eq!(keys(&adapter.extract(&file).unwrap()), ["answer:one"]);
    assert_eq!(stub.starts(), 1);
}
