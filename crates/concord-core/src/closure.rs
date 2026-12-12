use crate::model::{ClosureEntry, EdgeKind, GraphView, Path, SymbolKey};
use std::collections::BTreeMap;

type Reached = (f64, Path);

/// `a` beats `b`: higher confidence, then the lexicographically smaller path.
fn better(a: &Reached, b: &Reached) -> bool {
    a.0 > b.0 || (a.0 == b.0 && a.1 < b.1)
}

/// Impact closure of a set of contract-changing symbols.
///
/// For every symbol that depends on an origin through at most `max_hops`
/// reverse edges, returns the maximum product of edge confidences over all
/// such paths, with that path. Paths whose confidence falls below
/// `min_confidence` are not followed. An origin is never listed for its own
/// change, but it can appear as a dependant of another origin.
///
/// The result does not depend on the order in which the graph returns edges:
/// each hop layer keeps the best path per symbol, ties go to the smaller path,
/// and across origins the smaller origin key wins a tie.
pub fn impact_closure(
    g: &dyn GraphView,
    origins: &[SymbolKey],
    max_hops: usize,
    min_confidence: f64,
) -> BTreeMap<SymbolKey, ClosureEntry> {
    let mut sorted: Vec<&SymbolKey> = origins.iter().collect();
    sorted.sort();
    sorted.dedup();

    let mut out: BTreeMap<SymbolKey, ClosureEntry> = BTreeMap::new();
    for origin in sorted {
        // layer[s] = best path of exactly `hop` edges from s to origin.
        let mut layer: BTreeMap<SymbolKey, Reached> = BTreeMap::new();
        layer.insert(
            origin.clone(),
            (
                1.0,
                Path {
                    symbols: vec![origin.clone()],
                    edges: Vec::new(),
                },
            ),
        );
        for _ in 0..max_hops {
            let mut next: BTreeMap<SymbolKey, Reached> = BTreeMap::new();
            for (sym, (conf, path)) in &layer {
                for (dep, kind, c) in g.dependents(sym) {
                    if c.is_nan() || path.symbols.contains(&dep) {
                        continue;
                    }
                    let nc = conf * c.clamp(0.0, 1.0);
                    if nc < min_confidence {
                        continue;
                    }
                    let cand = (nc, extend(&dep, kind, path));
                    match next.get(&dep) {
                        Some(cur) if !better(&cand, cur) => {}
                        _ => {
                            next.insert(dep, cand);
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            for (sym, (conf, path)) in &next {
                // Strictly greater only: on a tie the earlier (shorter, or
                // smaller-origin) entry stays.
                if out.get(sym).is_none_or(|cur| *conf > cur.confidence) {
                    out.insert(
                        sym.clone(),
                        ClosureEntry {
                            origin: origin.clone(),
                            confidence: *conf,
                            path: path.clone(),
                        },
                    );
                }
            }
            layer = next;
        }
    }
    out
}

fn extend(dep: &SymbolKey, kind: EdgeKind, path: &Path) -> Path {
    let mut symbols = Vec::with_capacity(path.symbols.len() + 1);
    symbols.push(dep.clone());
    symbols.extend(path.symbols.iter().cloned());
    let mut edges = Vec::with_capacity(path.edges.len() + 1);
    edges.push(kind);
    edges.extend(path.edges.iter().copied());
    Path { symbols, edges }
}
