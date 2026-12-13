use crate::facts::classify;
use crate::index::{IndexedSymbol, SymbolIndex};
use anyhow::{Context, Result};
use concord_core::{ChangeKind, Edge, EdgeKind, GraphView, SymbolId, SymbolKey};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

type Adjacent = Vec<(SymbolId, EdgeKind, f64)>;

/// The code graph of one git tree: symbols plus forward and reverse adjacency
/// keyed by interned [`SymbolId`].
#[derive(Debug, Clone)]
pub struct Graph {
    /// Git tree id this graph was built from.
    pub tree: String,
    pub index: SymbolIndex,
    ids: BTreeMap<SymbolKey, SymbolId>,
    keys: Vec<SymbolKey>,
    fwd: Vec<Adjacent>,
    rev: Vec<Adjacent>,
    /// Direct containers of each contained symbol; the reverse of the
    /// index's children. A key declared in two files has two.
    parents: BTreeMap<SymbolKey, Vec<SymbolKey>>,
}

#[derive(Serialize, Deserialize)]
struct GraphData {
    tree: String,
    symbols: Vec<IndexedSymbol>,
    supers: BTreeMap<SymbolKey, Vec<(SymbolKey, f64)>>,
    children: BTreeMap<SymbolKey, Vec<SymbolKey>>,
    edges: Vec<Edge>,
}

impl Graph {
    /// Builds the adjacency. Edges whose endpoints are not indexed are
    /// dropped; adjacency lists are sorted so traversal order is stable.
    pub fn from_parts(tree: String, index: SymbolIndex, edges: Vec<Edge>) -> Graph {
        let keys: Vec<SymbolKey> = index.iter().map(|s| s.sym.key.clone()).collect();
        let ids: BTreeMap<SymbolKey, SymbolId> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), SymbolId(i as u64)))
            .collect();
        let mut fwd: Vec<Adjacent> = vec![Vec::new(); keys.len()];
        let mut rev: Vec<Adjacent> = vec![Vec::new(); keys.len()];
        for e in edges {
            if let (Some(&f), Some(&t)) = (ids.get(&e.from), ids.get(&e.to)) {
                fwd[f.0 as usize].push((t, e.kind, e.confidence));
                rev[t.0 as usize].push((f, e.kind, e.confidence));
            }
        }
        // Ids follow key order, so sorting by id sorts by key.
        let order = |a: &(SymbolId, EdgeKind, f64), b: &(SymbolId, EdgeKind, f64)| {
            (a.0.0, a.1).cmp(&(b.0.0, b.1))
        };
        fwd.iter_mut()
            .chain(rev.iter_mut())
            .for_each(|l| l.sort_by(order));
        let mut parents: BTreeMap<SymbolKey, Vec<SymbolKey>> = BTreeMap::new();
        for (container, kids) in index.all_children() {
            for k in kids {
                parents
                    .entry(k.clone())
                    .or_default()
                    .push(container.clone());
            }
        }
        Graph {
            tree,
            index,
            ids,
            keys,
            fwd,
            rev,
            parents,
        }
    }

    /// Every container of `key` at any depth, sorted.
    fn ancestors(&self, key: &str, out: &mut BTreeSet<SymbolKey>) {
        let mut stack: Vec<&str> = vec![key];
        while let Some(k) = stack.pop() {
            for p in self.parents.get(k).map(Vec::as_slice).unwrap_or(&[]) {
                if out.insert(p.clone()) {
                    stack.push(p);
                }
            }
        }
    }

    fn adjacent(&self, lists: &[Adjacent], key: &str) -> Vec<(SymbolKey, EdgeKind, f64)> {
        match self.ids.get(key) {
            Some(id) => lists[id.0 as usize]
                .iter()
                .map(|(i, k, c)| (self.keys[i.0 as usize].clone(), *k, *c))
                .collect(),
            None => Vec::new(),
        }
    }

    /// Symbols that depend on `key`.
    pub fn dependents_of(&self, key: &str) -> Vec<(SymbolKey, EdgeKind, f64)> {
        self.adjacent(&self.rev, key)
    }

    /// Symbols `key` depends on.
    pub fn dependencies_of(&self, key: &str) -> Vec<(SymbolKey, EdgeKind, f64)> {
        self.adjacent(&self.fwd, key)
    }

    /// All edges, ordered by source then target.
    pub fn edges(&self) -> Vec<Edge> {
        let mut out = Vec::new();
        for (i, list) in self.fwd.iter().enumerate() {
            for (t, kind, confidence) in list {
                out.push(Edge {
                    from: self.keys[i].clone(),
                    to: self.keys[t.0 as usize].clone(),
                    kind: *kind,
                    confidence: *confidence,
                });
            }
        }
        out
    }

    pub fn edge_count(&self) -> usize {
        self.fwd.iter().map(Vec::len).sum()
    }

    /// Serializes the snapshot.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let data = GraphData {
            tree: self.tree.clone(),
            symbols: self.index.iter().cloned().collect(),
            supers: self.index.all_supers().clone(),
            children: self.index.all_children().clone(),
            edges: self.edges(),
        };
        Ok(serde_json::to_vec(&data)?)
    }

    /// Inverse of [`Graph::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Graph> {
        let data: GraphData = serde_json::from_slice(bytes).context("corrupt graph snapshot")?;
        let mut index = SymbolIndex::default();
        for s in data.symbols {
            index.insert(s.sym, &s.file);
        }
        index.set_supers(data.supers);
        index.set_children(data.children);
        Ok(Graph::from_parts(data.tree, index, data.edges))
    }
}

impl GraphView for Graph {
    fn resolve(&self, pattern: &str) -> Vec<SymbolKey> {
        self.index.resolve_pattern(pattern)
    }

    fn contained(&self, symbol: &str) -> Vec<SymbolKey> {
        self.index.descendants(symbol)
    }

    fn dependents(&self, symbol: &str) -> Vec<(SymbolKey, EdgeKind, f64)> {
        self.dependents_of(symbol)
    }

    fn containers(&self, key: &str) -> Vec<SymbolKey> {
        let mut out = BTreeSet::new();
        if self.index.contains(key) {
            self.ancestors(key, &mut out);
        } else if let Some(owner) = owner_of(key).filter(|o| self.index.contains(o)) {
            out.insert(owner.to_string());
            self.ancestors(owner, &mut out);
        }
        out.into_iter().collect()
    }
}

/// `kotlin:a.Foo` for `kotlin:a.Foo#bar(Int)`: the owner of a member key,
/// read before any parameter list. `None` for a key with no member part.
fn owner_of(key: &str) -> Option<&str> {
    let head = key.split_once('(').map_or(key, |(h, _)| h);
    head.rsplit_once('#').map(|(owner, _)| owner)
}

/// One symbol that differs between two snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolChange {
    /// Key in the older snapshot, or the new key for an addition.
    pub symbol: SymbolKey,
    pub change: ChangeKind,
    /// New key of a renamed symbol or of a callable whose parameters changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_symbol: Option<SymbolKey>,
}

/// Classifies every symbol that differs between `before` and `after`.
///
/// * Present in both: contract or body, by hash.
/// * Removed and added under the same fully qualified name (a parameter list
///   changed): contract.
/// * Removed and added with identical hashes: rename.
/// * Otherwise delete or add.
pub fn diff(before: &Graph, after: &Graph) -> Vec<SymbolChange> {
    let mut out = Vec::new();
    let mut removed: Vec<&IndexedSymbol> = Vec::new();
    for a in before.index.iter() {
        match after.index.get(&a.sym.key) {
            Some(b)
                if a.sym.contract_hash == b.sym.contract_hash
                    && a.sym.body_hash == b.sym.body_hash => {}
            Some(b) => out.push(SymbolChange {
                symbol: a.sym.key.clone(),
                change: classify(&a.sym, &b.sym),
                new_symbol: None,
            }),
            None => removed.push(a),
        }
    }
    let mut added: BTreeSet<&SymbolKey> = after
        .index
        .iter()
        .map(|s| &s.sym.key)
        .filter(|k| !before.index.contains(k))
        .collect();

    let mut pair = |removed: &mut Vec<&IndexedSymbol>,
                    change: ChangeKind,
                    same: &dyn Fn(&IndexedSymbol, &IndexedSymbol) -> bool| {
        removed.retain(|r| {
            let hit = added
                .iter()
                .copied()
                .find(|k| after.index.get(k).is_some_and(|b| same(r, b)))
                .cloned();
            match hit {
                Some(k) => {
                    added.remove(&k);
                    out.push(SymbolChange {
                        symbol: r.sym.key.clone(),
                        change,
                        new_symbol: Some(k),
                    });
                    false
                }
                None => true,
            }
        });
    };
    pair(&mut removed, ChangeKind::Contract, &|a, b| {
        a.sym.fqn == b.sym.fqn && a.sym.kind == b.sym.kind
    });
    pair(&mut removed, ChangeKind::Rename, &|a, b| {
        a.sym.kind == b.sym.kind
            && a.sym.contract_hash == b.sym.contract_hash
            && a.sym.body_hash == b.sym.body_hash
    });

    out.extend(removed.iter().map(|r| SymbolChange {
        symbol: r.sym.key.clone(),
        change: ChangeKind::Delete,
        new_symbol: None,
    }));
    out.extend(added.iter().map(|k| SymbolChange {
        symbol: (*k).clone(),
        change: ChangeKind::Add,
        new_symbol: None,
    }));
    out.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    out
}
