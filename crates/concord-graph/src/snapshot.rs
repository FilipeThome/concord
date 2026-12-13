use crate::facts::{FileContext, FileFacts, LanguageAdapter, RawRef, RefKind, SourceFile, Symbol};
use crate::graph::Graph;
use crate::index::SymbolIndex;
use crate::{git, hash};
use anyhow::{Context, Result};
use concord_core::{Edge, EdgeKind, SymbolKey, SymbolKind};
use std::collections::BTreeMap;
use std::path::Path;

/// Bump when the snapshot format or assembly rules change.
pub const SCHEMA_VERSION: u32 = 5;
/// Snapshots kept by [`prune`] besides the ones still referenced by leases.
const KEEP_RECENT: usize = 5;
const RECENT_KEY: &str = "recent";

/// Byte-level persistence for facts and snapshots, supplied by the caller.
pub trait BytesStore {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    fn put(&mut self, key: &str, value: &[u8]) -> Result<()>;
    fn delete(&mut self, key: &str) -> Result<()>;
    /// Keys starting with `prefix`.
    fn keys(&self, prefix: &str) -> Result<Vec<String>>;
}

/// One file of a tree, with its facts when an adapter handles it.
pub struct FileInput<'a> {
    pub path: String,
    pub blob: String,
    /// Git file mode, `100644` for an ordinary file.
    pub mode: String,
    pub facts: Option<(&'a dyn LanguageAdapter, FileFacts)>,
}

/// True for paths in a test source set.
pub fn is_test_path(path: &str) -> bool {
    let p = format!("/{path}");
    p.contains("/src/test/")
        || p.contains("/src/androidTest/")
        || p.contains("/src/integrationTest/")
}

/// Version of a Flyway versioned migration (`V12__name.sql`, `V1_2__x.sql`),
/// in the form Flyway compares: no leading zeros in a part and no trailing
/// zero parts, so `V2`, `V02` and `V2_0` are all version `2`.
///
/// As in Flyway, the version ends at the first `__`: `V1__2__x.sql` is
/// version `1` with the description `2__x`.
pub fn flyway_version(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    let stem = name.strip_suffix(".sql")?.strip_prefix('V')?;
    let (version, _) = stem.split_once("__")?;
    let mut parts = Vec::new();
    for part in version.split(['_', '.']) {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let digits = part.trim_start_matches('0');
        parts.push(if digits.is_empty() { "0" } else { digits });
    }
    while parts.len() > 1 && parts.last() == Some(&"0") {
        parts.pop();
    }
    Some(parts.join("."))
}

/// Key of a migration version: `flyway:<version>@<directory>`. Each
/// directory is a history of its own (one per database vendor, one per
/// service), so the same version in two directories is two symbols.
pub fn flyway_key(path: &str, version: &str) -> String {
    let dir = path.rsplit_once('/').map_or(".", |(d, _)| d);
    format!("flyway:{version}@{dir}")
}

/// Digest of the adapter set a snapshot is built with: in adapter order, each
/// adapter's language id, fingerprint and configured extensions.
///
/// A snapshot holds the facts of every adapter, so it is only valid for the
/// exact set that built it. Otherwise two trees would be compared across
/// extractors and every difference between them would look like a change.
pub fn adapter_signature(adapters: &[&dyn LanguageAdapter]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for a in adapters {
        let extensions = a.extensions();
        parts.push(a.language().0.into_owned());
        parts.push(a.fingerprint());
        // The count keeps one adapter's extensions apart from the next
        // adapter's language id.
        parts.push(extensions.len().to_string());
        parts.extend(extensions);
    }
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    hash(&parts)
}

/// Store key of the snapshot of `tree` built by the adapter set with this
/// [`adapter_signature`]: `snap/<SCHEMA_VERSION>/<signature>/<tree>`.
///
/// The signature is part of the key, not a stored marker that invalidates the
/// rest: two processes with different adapter sets share one store and must
/// not delete each other's snapshots.
pub fn snapshot_key(signature: &str, tree: &str) -> String {
    format!("snap/{SCHEMA_VERSION}/{signature}/{tree}")
}

/// Assembles the graph of one tree from per-file facts.
///
/// Everything that depends on a file's path is computed here and not cached
/// with the facts: the `file:` symbol, test source set membership and the
/// Flyway version taken from the file name.
pub fn assemble(tree: &str, files: &[FileInput]) -> Graph {
    let mut index = SymbolIndex::default();
    for f in files {
        let file_key = format!("file:{}", f.path);
        let test = is_test_path(&f.path);
        let line = 1;
        index.insert(
            Symbol {
                key: file_key.clone(),
                kind: SymbolKind::File,
                fqn: f.path.clone(),
                name: f.path.rsplit('/').next().unwrap_or(&f.path).to_string(),
                container: None,
                contract_hash: String::new(),
                // The mode is part of the file: making it executable, or
                // turning it into a link, is a change.
                body_hash: if f.mode == "100644" {
                    f.blob.clone()
                } else {
                    format!("{}:{}", f.mode, f.blob)
                },
                arity: None,
                is_test: test,
                line,
            },
            &f.path,
        );
        if let Some(version) = flyway_version(&f.path).filter(|_| f.mode.starts_with("100")) {
            index.insert(
                Symbol {
                    key: flyway_key(&f.path, &version),
                    kind: SymbolKind::Migration,
                    fqn: version.clone(),
                    name: version,
                    container: Some(file_key.clone()),
                    // An applied migration must never change: any edit is a
                    // contract change.
                    contract_hash: hash(&[&f.blob]),
                    body_hash: String::new(),
                    arity: None,
                    is_test: false,
                    line,
                },
                &f.path,
            );
        }
        if let Some((_, facts)) = &f.facts {
            for s in &facts.symbols {
                let mut s = s.clone();
                s.container.get_or_insert_with(|| file_key.clone());
                s.is_test |= test;
                index.insert(s, &f.path);
            }
        }
    }

    let with_facts = || {
        files
            .iter()
            .filter_map(|f| f.facts.as_ref().map(|(a, facts)| (f, *a, facts)))
    };
    let ctx = |f: &'_ FileInput, facts: &'_ FileFacts| -> (String, bool, String) {
        (f.path.clone(), is_test_path(&f.path), facts.package.clone())
    };
    let mut edges: Vec<Edge> = Vec::new();

    // Pass 1: supertypes, so member lookup can walk the hierarchy.
    let mut supers: BTreeMap<SymbolKey, Vec<(SymbolKey, f64)>> = BTreeMap::new();
    for (f, adapter, facts) in with_facts() {
        let (path, is_test, package) = ctx(f, facts);
        let refs: Vec<RawRef> = facts
            .refs
            .iter()
            .filter(|r| r.kind == RefKind::Super)
            .cloned()
            .collect();
        let c = FileContext {
            path: &path,
            package: &package,
            imports: &facts.imports,
            is_test,
        };
        for e in adapter.resolve(&c, &refs, &index) {
            supers
                .entry(e.from.clone())
                .or_default()
                .push((e.to.clone(), e.confidence));
            edges.push(e);
        }
    }
    index.set_supers(supers.clone());

    // A member overrides the same-named member of a supertype when their
    // argument counts are compatible.
    for (class, sups) in &supers {
        for member in index.children(class) {
            let Some(m) = index
                .get(member)
                .filter(|m| m.sym.kind == SymbolKind::Function)
            else {
                continue;
            };
            for (sup, conf) in sups {
                let Some(s) = index.get(sup) else { continue };
                for cand in index.by_fqn(&format!("{}#{}", s.sym.fqn, m.sym.name)) {
                    let same_arity = index.get(cand).is_some_and(|c| c.sym.arity == m.sym.arity);
                    if cand.starts_with(sup.as_str()) && same_arity {
                        edges.push(Edge {
                            from: member.clone(),
                            to: cand.clone(),
                            kind: EdgeKind::Overrides,
                            confidence: *conf,
                        });
                    }
                }
            }
        }
    }

    // Pass 2: calls, type references, annotations, imports.
    for (f, adapter, facts) in with_facts() {
        let (path, is_test, package) = ctx(f, facts);
        let refs: Vec<RawRef> = facts
            .refs
            .iter()
            .filter(|r| r.kind != RefKind::Super)
            .cloned()
            .collect();
        let c = FileContext {
            path: &path,
            package: &package,
            imports: &facts.imports,
            is_test,
        };
        edges.extend(adapter.resolve(&c, &refs, &index));
        let file_key = format!("file:{path}");
        for imp in facts.imports.iter().filter(|i| !i.wildcard) {
            for to in index.by_fqn(&imp.path) {
                edges.push(Edge {
                    from: file_key.clone(),
                    to: to.clone(),
                    kind: EdgeKind::Imports,
                    confidence: 1.0,
                });
            }
        }
    }
    Graph::from_parts(tree.to_string(), index, edges)
}

/// Returns the graph of a git tree, building and caching it when needed.
///
/// Facts are cached under `(adapter id, adapter fingerprint, blob id)`, so
/// only blobs never seen before are parsed. Snapshots are cached under the
/// adapter set and the tree id, so the graph for an intent's base commit is
/// exact however far the main branch has moved.
///
/// A file its adapter cannot extract fails the whole call: nothing is cached
/// for it and no snapshot is stored, so the next call tries again.
pub fn load_snapshot(
    repo: &Path,
    tree: &str,
    adapters: &[&dyn LanguageAdapter],
    store: &mut dyn BytesStore,
) -> Result<Graph> {
    let signature = adapter_signature(adapters);
    let snap_key = snapshot_key(&signature, tree);
    if let Some(bytes) = store.get(&snap_key)?
        && let Ok(g) = Graph::from_bytes(&bytes)
    {
        touch(store, &signature, tree)?;
        return Ok(g);
    }
    let listing = git::ls_tree(repo, tree)?;
    let fact_key = |a: &dyn LanguageAdapter, blob: &str| {
        format!("facts/{}/{}/{blob}", a.language().0, a.fingerprint())
    };

    let mut cached: BTreeMap<usize, FileFacts> = BTreeMap::new();
    let mut missing: Vec<usize> = Vec::new();
    // Only ordinary files have text to read: a link's blob is its target and
    // a submodule has no blob here at all.
    let adapter_for = |e: &git::TreeEntry| {
        e.is_regular()
            .then(|| adapters.iter().copied().find(|a| a.handles(&e.path)))
            .flatten()
    };
    for (i, e) in listing.iter().enumerate() {
        let Some(a) = adapter_for(e) else { continue };
        let blob = &e.id;
        match store
            .get(&fact_key(a, blob))?
            .and_then(|b| serde_json::from_slice(&b).ok())
        {
            Some(facts) => {
                cached.insert(i, facts);
            }
            None => missing.push(i),
        }
    }
    let ids: Vec<String> = missing.iter().map(|&i| listing[i].id.clone()).collect();
    for (&i, bytes) in missing.iter().zip(git::read_blobs(repo, &ids)?) {
        let (path, blob) = (&listing[i].path, &listing[i].id);
        let a = adapter_for(&listing[i]).expect("adapter chosen above");
        let text = String::from_utf8_lossy(&bytes);
        let facts = a
            .extract(&SourceFile { path, text: &text })
            .with_context(|| format!("extracting {path} ({})", a.language().0))?;
        store.put(&fact_key(a, blob), &serde_json::to_vec(&facts)?)?;
        cached.insert(i, facts);
    }

    let files: Vec<FileInput> = listing
        .iter()
        .enumerate()
        .map(|(i, e)| FileInput {
            path: e.path.clone(),
            blob: e.id.clone(),
            mode: e.mode.clone(),
            facts: cached
                .remove(&i)
                .and_then(|facts| adapter_for(e).map(|a| (a, facts))),
        })
        .collect();
    let graph = assemble(tree, &files);
    store.put(&snap_key, &graph.to_bytes()?)?;
    touch(store, &signature, tree)?;
    Ok(graph)
}

fn recent(store: &dyn BytesStore) -> Result<Vec<String>> {
    Ok(store
        .get(RECENT_KEY)?
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default())
}

/// Moves the snapshot to the front of the most-recently-used list, whose
/// entries are `<signature>/<tree>`.
fn touch(store: &mut dyn BytesStore, signature: &str, tree: &str) -> Result<()> {
    let entry = format!("{signature}/{tree}");
    let mut list = recent(store)?;
    if list.first() == Some(&entry) {
        return Ok(());
    }
    list.retain(|t| *t != entry);
    list.insert(0, entry);
    store.put(RECENT_KEY, &serde_json::to_vec(&list)?)
}

/// Deletes cached snapshots except those of the trees in `keep` (referenced
/// by active or queued leases), under whichever adapter set built them, and
/// the five most recently used. Returns how many were removed. Cached facts
/// are content-addressed and are left alone.
pub fn prune(store: &mut dyn BytesStore, keep: &[String]) -> Result<usize> {
    let mut list = recent(store)?;
    list.truncate(KEEP_RECENT);
    let current = format!("snap/{SCHEMA_VERSION}/");
    // Snapshots of an older schema match nothing and are removed.
    let keep_key = |k: &str| {
        k.strip_prefix(&current).is_some_and(|rest| {
            list.iter().any(|entry| entry == rest)
                || rest
                    .split_once('/')
                    .is_some_and(|(_, tree)| keep.iter().any(|t| t == tree))
        })
    };
    let mut removed = 0;
    for key in store.keys("snap/")? {
        if !keep_key(&key) {
            store.delete(&key)?;
            removed += 1;
        }
    }
    store.put(RECENT_KEY, &serde_json::to_vec(&list)?)?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flyway_versions() {
        assert_eq!(
            flyway_version("db/migration/V12__add_orders.sql").as_deref(),
            Some("12")
        );
        assert_eq!(flyway_version("V1_2__x.sql").as_deref(), Some("1.2"));
        for same in ["V2__a.sql", "V02__a.sql", "V2_0__a.sql", "V2.0.0__a.sql"] {
            assert_eq!(flyway_version(same).as_deref(), Some("2"), "{same}");
        }
        assert_eq!(flyway_version("V0__base.sql").as_deref(), Some("0"));
        assert_eq!(flyway_version("V1__2__x.sql").as_deref(), Some("1"));
        assert_eq!(flyway_version("V1_x__y.sql"), None);
        assert_eq!(flyway_version("db/R__view.sql"), None);
        assert_eq!(flyway_version("db/V__x.sql"), None);
        assert_eq!(flyway_version("db/V1__x.txt"), None);
    }

    #[test]
    fn test_paths() {
        assert!(is_test_path("src/test/kotlin/A.kt"));
        assert!(is_test_path("app/src/test/java/A.java"));
        assert!(!is_test_path("src/main/kotlin/TestData.kt"));
    }
}
