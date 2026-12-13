use anyhow::Result;
use concord_core::{ChangeKind, Edge, EdgeKind, GraphView, SymbolKind};
use concord_graph::{
    ArtifactsAdapter, BytesStore, FileContext, FileFacts, FileInput, Graph, Import,
    LanguageAdapter, LanguageId, RawRef, Receiver, RefKind, SourceFile, Symbol, SymbolIndex,
    adapter_signature, assemble, diff, git, load_snapshot, prune, resolve_refs, snapshot_key,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct MemStore(BTreeMap<String, Vec<u8>>);

impl BytesStore for MemStore {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.0.get(key).cloned())
    }
    fn put(&mut self, key: &str, value: &[u8]) -> Result<()> {
        self.0.insert(key.into(), value.into());
        Ok(())
    }
    fn delete(&mut self, key: &str) -> Result<()> {
        self.0.remove(key);
        Ok(())
    }
    fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self
            .0
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }
}

/// Adapter over prepared facts: the "source" is the facts as JSON.
struct Canned;

impl LanguageAdapter for Canned {
    fn language(&self) -> LanguageId {
        LanguageId("kotlin".into())
    }
    fn version(&self) -> u32 {
        1
    }
    fn handles(&self, path: &str) -> bool {
        path.ends_with(".kt")
    }
    fn extract(&self, file: &SourceFile) -> Result<FileFacts> {
        Ok(serde_json::from_str(file.text)?)
    }
    fn resolve(&self, ctx: &FileContext, refs: &[RawRef], index: &SymbolIndex) -> Vec<Edge> {
        resolve_refs(ctx, refs, index)
    }
}

fn sym(
    key: &str,
    kind: SymbolKind,
    container: Option<&str>,
    contract: &str,
    body: &str,
    arity: Option<(usize, usize)>,
) -> Symbol {
    let bare = key.split_once(':').unwrap().1;
    let fqn = bare.split('(').next().unwrap().to_string();
    let name = fqn.rsplit(['.', '#']).next().unwrap().to_string();
    Symbol {
        key: key.into(),
        kind,
        fqn,
        name,
        container: container.map(Into::into),
        contract_hash: contract.into(),
        body_hash: body.into(),
        arity,
        is_test: false,
        line: 1,
    }
}

fn call(from: &str, name: &str, receiver: Receiver, arity: usize) -> RawRef {
    RawRef {
        from: from.into(),
        name: name.into(),
        receiver,
        kind: RefKind::Call,
        arity: Some(arity),
    }
}

const SERVICE: &str = "kotlin:shop.OrderService";
const CHARGE: &str = "kotlin:shop.OrderService#charge(Money)";
const REFUND: &str = "kotlin:shop.OrderService#refund(Money,String)";
const GATEWAY: &str = "kotlin:shop.pay.Gateway";
const AUTHORIZE: &str = "kotlin:shop.pay.Gateway#authorize(Money)";
const CONTROLLER: &str = "kotlin:web.CheckoutController";
const PAY: &str = "kotlin:web.CheckoutController#pay()";
const HELPER: &str = "kotlin:web.audit(String)";

fn service_facts(charge_contract: &str, charge_body: &str) -> FileFacts {
    FileFacts {
        package: "shop".into(),
        imports: vec![Import {
            path: "shop.pay.Gateway".into(),
            wildcard: false,
            alias: None,
        }],
        symbols: vec![
            sym(SERVICE, SymbolKind::Class, None, "c", "b", None),
            sym(
                CHARGE,
                SymbolKind::Function,
                Some(SERVICE),
                charge_contract,
                charge_body,
                Some((1, 1)),
            ),
            sym(
                REFUND,
                SymbolKind::Function,
                Some(SERVICE),
                "c",
                "b",
                Some((1, 2)),
            ),
        ],
        refs: vec![
            call(CHARGE, "authorize", Receiver::Typed("Gateway".into()), 1),
            call(REFUND, "charge", Receiver::None, 1),
            RawRef {
                from: SERVICE.into(),
                name: "Gateway".into(),
                receiver: Receiver::None,
                kind: RefKind::Super,
                arity: None,
            },
        ],
    }
}

fn gateway_facts() -> FileFacts {
    FileFacts {
        package: "shop.pay".into(),
        imports: vec![],
        symbols: vec![
            sym(GATEWAY, SymbolKind::Class, None, "c", "b", None),
            sym(
                AUTHORIZE,
                SymbolKind::Function,
                Some(GATEWAY),
                "c",
                "b",
                Some((1, 1)),
            ),
        ],
        refs: vec![],
    }
}

fn controller_facts() -> FileFacts {
    FileFacts {
        package: "web".into(),
        imports: vec![Import {
            path: "shop".into(),
            wildcard: true,
            alias: None,
        }],
        symbols: vec![
            sym(CONTROLLER, SymbolKind::Class, None, "c", "b", None),
            sym(
                PAY,
                SymbolKind::Function,
                Some(CONTROLLER),
                "c",
                "b",
                Some((0, 0)),
            ),
            sym(HELPER, SymbolKind::Function, None, "c", "b", Some((1, 1))),
        ],
        refs: vec![
            call(PAY, "charge", Receiver::Typed("OrderService".into()), 1),
            call(PAY, "audit", Receiver::None, 1),
            call(PAY, "refund", Receiver::Unknown, 2),
            call(PAY, "println", Receiver::None, 1),
            call(PAY, "authorize", Receiver::Typed("OrderService".into()), 1),
        ],
    }
}

fn graph_of(files: &[(&str, FileFacts)]) -> Graph {
    let inputs: Vec<FileInput> = files
        .iter()
        .map(|(p, f)| FileInput {
            path: p.to_string(),
            blob: format!("{f:?}").len().to_string(),
            mode: "100644".into(),
            facts: Some((&Canned, f.clone())),
        })
        .collect();
    assemble("tree", &inputs)
}

fn shop() -> Graph {
    graph_of(&[
        (
            "src/main/kotlin/shop/OrderService.kt",
            service_facts("c1", "b1"),
        ),
        ("src/main/kotlin/shop/pay/Gateway.kt", gateway_facts()),
        (
            "src/main/kotlin/web/CheckoutController.kt",
            controller_facts(),
        ),
    ])
}

fn edge(g: &Graph, from: &str, to: &str) -> Option<(EdgeKind, f64)> {
    g.dependencies_of(from)
        .into_iter()
        .find(|(k, _, _)| k == to)
        .map(|(_, kind, c)| (kind, c))
}

#[test]
fn resolution_tiers() {
    let g = shop();
    // Tier 1: member of the enclosing class; explicit import.
    assert_eq!(edge(&g, REFUND, CHARGE), Some((EdgeKind::Calls, 1.0)));
    let (kind, conf) = edge(&g, CHARGE, AUTHORIZE).unwrap();
    assert_eq!(kind, EdgeKind::Calls);
    assert!((conf - 0.97 * 0.9).abs() < 1e-9, "{conf}");
    assert_eq!(
        edge(&g, "file:src/main/kotlin/shop/OrderService.kt", GATEWAY),
        Some((EdgeKind::Imports, 1.0))
    );
    // Tier 2: wildcard import plus a declared local type.
    let (_, conf) = edge(&g, PAY, CHARGE).unwrap();
    assert!((conf - 0.8 * 0.9).abs() < 1e-9, "{conf}");
    // Same-file top-level function.
    assert_eq!(edge(&g, PAY, HELPER), Some((EdgeKind::Calls, 1.0)));
    // Tier 3: unknown receiver, unique candidate by name and arity.
    assert_eq!(edge(&g, PAY, REFUND), Some((EdgeKind::Calls, 0.6)));
    // Inherited member through the supertype edge.
    let (_, conf) = edge(&g, PAY, AUTHORIZE).unwrap();
    assert!((conf - 0.8 * 0.9 * 0.97 * 0.95).abs() < 1e-9, "{conf}");
    assert_eq!(
        edge(&g, SERVICE, GATEWAY),
        Some((EdgeKind::Implements, 0.97))
    );
    // Unknown names produce no edge.
    assert_eq!(g.dependencies_of(PAY).len(), 4);
    assert!(g.dependents(CHARGE).iter().any(|(k, _, _)| k == PAY));
}

#[test]
fn test_sources_get_tests_edges() {
    let g = graph_of(&[
        (
            "src/main/kotlin/shop/OrderService.kt",
            service_facts("c", "b"),
        ),
        ("src/main/kotlin/shop/pay/Gateway.kt", gateway_facts()),
        (
            "src/test/kotlin/web/CheckoutController.kt",
            controller_facts(),
        ),
    ]);
    assert_eq!(edge(&g, PAY, CHARGE).unwrap().0, EdgeKind::Tests);
    assert!(g.index.get(PAY).unwrap().sym.is_test);
}

#[test]
fn pattern_resolution() {
    let g = shop();
    let file = "file:src/main/kotlin/shop/OrderService.kt";
    assert_eq!(g.resolve(CHARGE), [CHARGE]);
    assert_eq!(g.resolve("kotlin:shop.OrderService#charge"), [CHARGE]);
    assert_eq!(g.resolve("OrderService#charge"), [CHARGE]);
    assert_eq!(g.resolve("OrderService#charge(Money)"), [CHARGE]);
    assert!(g.resolve("OrderService#charge(Int)").is_empty());
    assert_eq!(g.resolve("OrderService#*"), [CHARGE, REFUND]);
    assert_eq!(g.resolve("shop.OrderService"), [SERVICE]);
    assert_eq!(g.resolve("OrderService"), [SERVICE]);
    assert!(g.resolve("java:shop.OrderService").is_empty());
    assert_eq!(g.resolve(file), [file]);
    assert_eq!(g.resolve("src/main/kotlin/shop/OrderService.kt"), [file]);
    assert_eq!(
        g.resolve("src\\main\\kotlin\\shop\\OrderService.kt"),
        [file]
    );
    assert!(g.resolve("Missing").is_empty());
    assert_eq!(g.contained(file), [SERVICE, CHARGE, REFUND]);
    assert_eq!(g.contained(SERVICE), [CHARGE, REFUND]);
}

/// A member sits in its class and its file; a member the graph does not
/// have yet sits where its owner does; a key with no known owner has none.
/// The cached snapshot answers the same.
#[test]
fn containers_climb_to_the_file_and_cover_new_members() {
    let g = shop();
    let file = "file:src/main/kotlin/shop/OrderService.kt";
    let cached = Graph::from_bytes(&g.to_bytes().unwrap()).unwrap();
    for g in [&g, &cached] {
        assert_eq!(g.containers(CHARGE), [file, SERVICE]);
        assert_eq!(g.containers(SERVICE), [file]);
        assert!(g.containers(file).is_empty());
        assert_eq!(
            g.containers("kotlin:shop.OrderService#void(Int)"),
            [file, SERVICE]
        );
        assert!(g.containers("kotlin:shop.Missing#x()").is_empty());
        assert!(g.containers("kotlin:shop.Brand").is_empty());
    }
}

#[test]
fn snapshot_round_trips() {
    let g = shop();
    let back = Graph::from_bytes(&g.to_bytes().unwrap()).unwrap();
    assert_eq!(back.edges(), g.edges());
    assert_eq!(back.index.len(), g.index.len());
    assert_eq!(back.index.supers(SERVICE), g.index.supers(SERVICE));
    assert_eq!(back.to_bytes().unwrap(), g.to_bytes().unwrap());
}

#[test]
fn diff_classifies_changes() {
    let path = "src/main/kotlin/shop/OrderService.kt";
    let before = graph_of(&[(path, service_facts("c1", "b1"))]);
    let change = |g: &Graph, key: &str| {
        diff(&before, g)
            .into_iter()
            .find(|c| c.symbol == key)
            .map(|c| (c.change, c.new_symbol))
    };

    let body = graph_of(&[(path, service_facts("c1", "b2"))]);
    assert_eq!(change(&body, CHARGE), Some((ChangeKind::Body, None)));
    assert_eq!(change(&body, REFUND), None);

    let contract = graph_of(&[(path, service_facts("c2", "b1"))]);
    assert_eq!(
        change(&contract, CHARGE),
        Some((ChangeKind::Contract, None))
    );

    // A new parameter changes the key: reported as a contract change.
    let mut facts = service_facts("c2", "b1");
    let wider = "kotlin:shop.OrderService#charge(Money,Key)";
    facts.symbols[1] = sym(
        wider,
        SymbolKind::Function,
        Some(SERVICE),
        "c2",
        "b1",
        Some((2, 2)),
    );
    assert_eq!(
        change(&graph_of(&[(path, facts)]), CHARGE),
        Some((ChangeKind::Contract, Some(wider.to_string())))
    );

    // Same hashes under another name: rename.
    let mut facts = service_facts("c1", "b1");
    let renamed = "kotlin:shop.OrderService#bill(Money)";
    facts.symbols[1] = sym(
        renamed,
        SymbolKind::Function,
        Some(SERVICE),
        "c1",
        "b1",
        Some((1, 1)),
    );
    assert_eq!(
        change(&graph_of(&[(path, facts)]), CHARGE),
        Some((ChangeKind::Rename, Some(renamed.to_string())))
    );

    let mut facts = service_facts("c1", "b1");
    facts.symbols.remove(1);
    facts.symbols.push(sym(
        "kotlin:shop.OrderService#extra()",
        SymbolKind::Function,
        Some(SERVICE),
        "x",
        "y",
        Some((0, 0)),
    ));
    let g = graph_of(&[(path, facts)]);
    assert_eq!(change(&g, CHARGE), Some((ChangeKind::Delete, None)));
    assert_eq!(
        change(&g, "kotlin:shop.OrderService#extra()"),
        Some((ChangeKind::Add, None))
    );
}

/// A key declared in two files (the same library in two build files) is
/// contained in both. A snapshot served from the cache must answer exactly
/// like the one that was just built.
#[test]
fn duplicated_keys_keep_both_containers_through_the_cache() {
    let lib = |path: &str| FileInput {
        path: path.to_string(),
        blob: path.len().to_string(),
        mode: "100644".into(),
        facts: Some((
            &ArtifactsAdapter,
            ArtifactsAdapter
                .extract(&SourceFile {
                    path,
                    text: "dependencies {\n    implementation(\"org.x:lib:1.0\")\n}\n",
                })
                .unwrap(),
        )),
    };
    let fresh = assemble(
        "tree",
        &[lib("a/build.gradle.kts"), lib("b/build.gradle.kts")],
    );
    let cached = Graph::from_bytes(&fresh.to_bytes().unwrap()).unwrap();
    for file in ["file:a/build.gradle.kts", "file:b/build.gradle.kts"] {
        assert_eq!(fresh.contained(file), ["gradle:org.x:lib"], "{file}");
        assert_eq!(cached.contained(file), fresh.contained(file), "{file}");
    }
    // The plan of an intent on the second file is the same either way.
    let intent = concord_core::Intent {
        agent: "B".into(),
        base: "x".into(),
        description: String::new(),
        writes: vec![concord_core::WriteDecl {
            symbol: "file:b/build.gradle.kts".into(),
            change: ChangeKind::Body,
        }],
        reads: vec![],
        ttl_seconds: 60,
        queue: false,
    };
    let policy = concord_core::Policy::default();
    let planned = concord_core::plan(&intent, &fresh, &policy).unwrap();
    assert_eq!(
        concord_core::plan(&intent, &cached, &policy).unwrap(),
        planned
    );
    assert!(planned.writes.contains_key("gradle:org.x:lib"));
}

fn run_git(dir: &Path, args: &[&str]) {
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
}

fn commit_all(dir: &Path, msg: &str) {
    run_git(dir, &["add", "-A"]);
    run_git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            msg,
        ],
    );
}

/// `Canned` at the next version, whose extraction finds nothing.
struct CannedV2;

impl LanguageAdapter for CannedV2 {
    fn language(&self) -> LanguageId {
        Canned.language()
    }
    fn version(&self) -> u32 {
        Canned.version() + 1
    }
    fn handles(&self, path: &str) -> bool {
        Canned.handles(path)
    }
    fn extract(&self, _: &SourceFile) -> Result<FileFacts> {
        Ok(FileFacts::default())
    }
    fn resolve(&self, ctx: &FileContext, refs: &[RawRef], index: &SymbolIndex) -> Vec<Edge> {
        Canned.resolve(ctx, refs, index)
    }
}

/// A snapshot cached by one version of an adapter is rebuilt by the next.
#[test]
fn a_new_adapter_version_rebuilds_cached_snapshots() -> Result<()> {
    git::check_version()?;
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    run_git(dir, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(
        dir.join("src/Service.kt"),
        serde_json::to_string(&service_facts("c1", "b1"))?,
    )?;
    commit_all(dir, "one");
    let tree = git::tree_of(dir, "HEAD")?;
    let mut store = MemStore::default();

    let old = load_snapshot(dir, &tree, &[&Canned], &mut store)?;
    assert!(old.index.contains(SERVICE));
    // The same version is served from the cache.
    let again = load_snapshot(dir, &tree, &[&Canned], &mut store)?;
    assert_eq!(again.index.len(), old.index.len());

    let new = load_snapshot(dir, &tree, &[&CannedV2], &mut store)?;
    assert!(!new.index.contains(SERVICE), "served a stale snapshot");
    assert!(new.index.contains("file:src/Service.kt"));
    Ok(())
}

/// `Canned` with a configurable identity, counting its extractions.
#[derive(Default)]
struct Pack {
    fingerprint: &'static str,
    extensions: Vec<String>,
    fail: AtomicBool,
    extractions: AtomicUsize,
}

impl LanguageAdapter for Pack {
    fn language(&self) -> LanguageId {
        Canned.language()
    }
    fn version(&self) -> u32 {
        Canned.version()
    }
    fn fingerprint(&self) -> String {
        self.fingerprint.to_string()
    }
    fn extensions(&self) -> Vec<String> {
        self.extensions.clone()
    }
    fn handles(&self, path: &str) -> bool {
        Canned.handles(path)
    }
    fn extract(&self, file: &SourceFile) -> Result<FileFacts> {
        self.extractions.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            anyhow::bail!("worker timed out");
        }
        Canned.extract(file)
    }
    fn resolve(&self, ctx: &FileContext, refs: &[RawRef], index: &SymbolIndex) -> Vec<Edge> {
        Canned.resolve(ctx, refs, index)
    }
}

/// A repository with one committed `.kt` file; returns its tree id.
fn service_repo(dir: &Path) -> Result<String> {
    git::check_version()?;
    run_git(dir, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(
        dir.join("src/Service.kt"),
        serde_json::to_string(&service_facts("c1", "b1"))?,
    )?;
    commit_all(dir, "one");
    git::tree_of(dir, "HEAD")
}

/// Two processes with different adapter sets share one store: each keeps its
/// own snapshot of the same tree and neither deletes the other's.
#[test]
fn two_adapter_sets_on_one_store_keep_each_others_snapshots() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let tree = service_repo(tmp.path())?;
    let mut store = MemStore::default();
    let one: [&dyn LanguageAdapter; 1] = [&Canned];
    let two: [&dyn LanguageAdapter; 2] = [&ArtifactsAdapter, &CannedV2];
    assert_ne!(adapter_signature(&one), adapter_signature(&two));

    let first = load_snapshot(tmp.path(), &tree, &one, &mut store)?;
    let second = load_snapshot(tmp.path(), &tree, &two, &mut store)?;
    assert!(first.index.contains(SERVICE) && !second.index.contains(SERVICE));
    for adapters in [&one[..], &two[..]] {
        let key = snapshot_key(&adapter_signature(adapters), &tree);
        assert!(store.get(&key)?.is_some(), "{key} was deleted");
    }
    assert_eq!(store.keys("snap/")?.len(), 2);

    // Both are still served without git, each to its own adapter set.
    let nowhere = Path::new("/nonexistent");
    let again = load_snapshot(nowhere, &tree, &one, &mut store)?;
    assert!(again.index.contains(SERVICE));
    assert!(
        !load_snapshot(nowhere, &tree, &two, &mut store)?
            .index
            .contains(SERVICE)
    );

    // A lease on the tree keeps its snapshot under every adapter set.
    for fingerprint in ["p1", "p2", "p3", "p4"] {
        let pack = Pack {
            fingerprint,
            ..Default::default()
        };
        load_snapshot(tmp.path(), &tree, &[&pack], &mut store)?;
    }
    assert_eq!(prune(&mut store, std::slice::from_ref(&tree))?, 0);
    assert_eq!(store.keys("snap/")?.len(), 6);
    // Without the lease only the five most recently used survive, and the
    // oldest one goes.
    assert_eq!(prune(&mut store, &[])?, 1);
    assert_eq!(store.keys("snap/")?.len(), 5);
    let oldest = snapshot_key(&adapter_signature(&one), &tree);
    assert_eq!(store.get(&oldest)?, None);
    Ok(())
}

/// A file that cannot be extracted fails the snapshot. Nothing is cached, so
/// the next call extracts again instead of serving empty facts.
#[test]
fn a_failed_extraction_is_an_error_and_is_not_cached() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let tree = service_repo(tmp.path())?;
    let mut store = MemStore::default();
    let pack = Pack {
        fingerprint: "f1",
        ..Default::default()
    };
    pack.fail.store(true, Ordering::SeqCst);

    let err = load_snapshot(tmp.path(), &tree, &[&pack], &mut store).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("src/Service.kt") && message.contains("worker timed out"),
        "{message}"
    );
    assert!(store.keys("facts/")?.is_empty());
    assert!(store.keys("snap/")?.is_empty());

    pack.fail.store(false, Ordering::SeqCst);
    let graph = load_snapshot(tmp.path(), &tree, &[&pack], &mut store)?;
    assert!(graph.index.contains(SERVICE));
    assert_eq!(pack.extractions.load(Ordering::SeqCst), 2);
    Ok(())
}

/// Facts are keyed by fingerprint: the same language and version with another
/// grammar parses the blob again, and going back reuses the first facts.
#[test]
fn a_fingerprint_change_extracts_again() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let tree = service_repo(tmp.path())?;
    let mut store = MemStore::default();
    let pack = |fingerprint, extensions: &[&str]| Pack {
        fingerprint,
        extensions: extensions.iter().map(|e| e.to_string()).collect(),
        ..Default::default()
    };
    let (old, new) = (pack("f1", &[".kt"]), pack("f2", &[".kt"]));

    load_snapshot(tmp.path(), &tree, &[&old], &mut store)?;
    load_snapshot(tmp.path(), &tree, &[&old], &mut store)?;
    assert_eq!(old.extractions.load(Ordering::SeqCst), 1);

    load_snapshot(tmp.path(), &tree, &[&new], &mut store)?;
    assert_eq!(new.extractions.load(Ordering::SeqCst), 1);
    assert_eq!(store.keys("facts/kotlin/f1/")?.len(), 1);
    assert_eq!(store.keys("facts/kotlin/f2/")?.len(), 1);

    // Another extension list is another snapshot, built from the same facts.
    let wider = pack("f1", &[".kt", ".kts"]);
    assert_ne!(adapter_signature(&[&old]), adapter_signature(&[&wider]));
    load_snapshot(tmp.path(), &tree, &[&wider], &mut store)?;
    assert_eq!(wider.extractions.load(Ordering::SeqCst), 0);
    assert_eq!(store.keys("snap/")?.len(), 3);
    Ok(())
}

#[test]
fn snapshots_are_commit_addressed_and_incremental() -> Result<()> {
    git::check_version()?;
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    run_git(dir, &["init", "-q", "-b", "main"]);
    let write = |rel: &str, text: &str| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    write(
        "build.gradle.kts",
        "dependencies {\n    implementation(\"org.x:lib:1.0\")\n}\n",
    );
    write("db/migration/V1__init.sql", "create table a(id int);\n");
    write(
        "src/Service.kt",
        &serde_json::to_string(&service_facts("c1", "b1"))?,
    );
    commit_all(dir, "one");
    let first = git::resolve_commit(dir, "HEAD")?;
    write(
        "build.gradle.kts",
        "dependencies {\n    implementation(\"org.x:lib:2.0\")\n}\n",
    );
    write("db/migration/V2__more.sql", "create table b(id int);\n");
    commit_all(dir, "two");

    let adapters: [&dyn LanguageAdapter; 2] = [&ArtifactsAdapter, &Canned];
    let mut store = MemStore::default();
    let old = load_snapshot(dir, &git::tree_of(dir, &first)?, &adapters, &mut store)?;
    let facts_after_first = store.keys("facts/")?.len();
    let new = load_snapshot(dir, &git::tree_of(dir, "HEAD")?, &adapters, &mut store)?;

    // The base snapshot is exact although HEAD moved.
    assert!(
        old.index.contains("flyway:1@db/migration") && !old.index.contains("flyway:2@db/migration")
    );
    assert!(new.index.contains("flyway:2@db/migration"));
    assert_eq!(
        old.contained("file:db/migration/V1__init.sql"),
        ["flyway:1@db/migration"]
    );
    assert!(old.index.contains(CHARGE));
    // Only the changed build file was extracted again.
    assert_eq!(facts_after_first, 2);
    assert_eq!(store.keys("facts/")?.len(), 3);

    let changes: BTreeMap<String, ChangeKind> = diff(&old, &new)
        .into_iter()
        .map(|c| (c.symbol, c.change))
        .collect();
    assert_eq!(changes["gradle:org.x:lib"], ChangeKind::Contract);
    assert_eq!(changes["flyway:2@db/migration"], ChangeKind::Add);
    assert_eq!(changes["file:build.gradle.kts"], ChangeKind::Body);
    assert!(!changes.contains_key("flyway:1@db/migration") && !changes.contains_key(CHARGE));

    // A cached snapshot is served without git.
    let cached = load_snapshot(Path::new("/nonexistent"), &old.tree, &adapters, &mut store)?;
    assert_eq!(cached.edges(), old.edges());

    assert!(git::resolve_commit(dir, "no-such-branch").is_err());
    assert!(git::resolve_commit(dir, "--upload-pack=x").is_err());
    assert_eq!(git::resolve_commit(dir, &first[..8])?, first);
    assert_eq!(
        git::show_file(dir, "HEAD", "db/migration/V2__more.sql")?.as_deref(),
        Some("create table b(id int);\n")
    );
    assert_eq!(git::show_file(dir, "HEAD", "concord.toml")?, None);

    assert_eq!(prune(&mut store, &[])?, 0);
    assert_eq!(store.keys("snap/")?.len(), 2);
    Ok(())
}

#[test]
fn merge_tree_reports_conflicts_without_touching_the_work_tree() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    run_git(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("a.txt"), "one\n")?;
    std::fs::write(dir.join("b.txt"), "one\n")?;
    commit_all(dir, "base");
    run_git(dir, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(dir.join("a.txt"), "feature\n")?;
    std::fs::write(dir.join("c.txt"), "new\n")?;
    commit_all(dir, "feature");
    run_git(dir, &["checkout", "-q", "main"]);
    std::fs::write(dir.join("b.txt"), "main\n")?;
    commit_all(dir, "main");

    let clean = git::merge_tree(dir, "main", "feature")?;
    assert!(clean.conflicts.is_empty());
    let merged: Vec<String> = git::ls_tree(dir, &clean.tree)?
        .into_iter()
        .map(|e| e.path)
        .collect();
    assert_eq!(merged, ["a.txt", "b.txt", "c.txt"]);
    assert_eq!(
        git::merge_base(dir, "main", "feature")?,
        git::resolve_commit(dir, "main~1")?
    );

    std::fs::write(dir.join("a.txt"), "main too\n")?;
    commit_all(dir, "conflict");
    let conflicted = git::merge_tree(dir, "main", "feature")?;
    assert_eq!(conflicted.conflicts, ["a.txt"]);
    assert_eq!(std::fs::read_to_string(dir.join("a.txt"))?, "main too\n");
    Ok(())
}
