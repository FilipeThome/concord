//! Tiered reference resolution shared by the JVM adapters.
//!
//! | Tier | Source | Confidence |
//! |---|---|---|
//! | 1 | same file, explicit import, fully qualified name | 0.95 - 1.0 |
//! | 2 | same package, wildcard import, declared type of a local | 0.7 - 0.9 |
//! | 3 | candidates by name and arity | 0.3 - 0.6 |

use crate::facts::{FileContext, RawRef, Receiver, RefKind};
use crate::index::SymbolIndex;
use concord_core::{Edge, EdgeKind, SymbolKey, SymbolKind};
use std::collections::BTreeMap;

const SAME_FILE: f64 = 1.0;
const EXPLICIT_IMPORT: f64 = 0.97;
const SAME_PACKAGE: f64 = 0.9;
const WILDCARD_IMPORT: f64 = 0.8;
/// Factor for a receiver whose type comes from a local declaration.
const INFERRED_RECEIVER: f64 = 0.9;
const INHERITED: f64 = 0.95;
const TIER3_MAX: f64 = 0.6;
const TIER3_MIN: f64 = 0.3;
/// Factor when a name matches but no overload accepts the argument count.
const ARITY_MISMATCH: f64 = 0.5;

type Found = Vec<(SymbolKey, f64)>;

fn of_kind(index: &SymbolIndex, keys: &[SymbolKey], kind: SymbolKind, conf: f64) -> Found {
    keys.iter()
        .filter(|k| index.get(k).is_some_and(|s| s.sym.kind == kind))
        .map(|k| (k.clone(), conf))
        .collect()
}

fn tier3(n: usize) -> f64 {
    (TIER3_MAX / n as f64).max(TIER3_MIN)
}

/// Resolves a type name to class symbols.
fn resolve_type(name: &str, ctx: &FileContext, index: &SymbolIndex) -> Found {
    if let Some((head, rest)) = name.split_once('.') {
        let exact = of_kind(index, index.by_fqn(name), SymbolKind::Class, SAME_FILE);
        if !exact.is_empty() {
            return exact;
        }
        // `Outer.Inner`: resolve the head, then look for the nested name.
        let mut out = Found::new();
        for (k, conf) in resolve_type(head, ctx, index) {
            if let Some(s) = index.get(&k) {
                out.extend(of_kind(
                    index,
                    index.by_fqn(&format!("{}.{rest}", s.sym.fqn)),
                    SymbolKind::Class,
                    conf,
                ));
            }
        }
        return out;
    }
    // Tier 1: declared in this file.
    let local: Found = index
        .by_name(name)
        .iter()
        .filter(|k| {
            index
                .get(k)
                .is_some_and(|s| s.sym.kind == SymbolKind::Class && s.file == ctx.path)
        })
        .map(|k| (k.clone(), SAME_FILE))
        .collect();
    if !local.is_empty() {
        return local;
    }
    // Tier 1: explicit import. An import that names something outside the
    // index is an external library: stop here instead of guessing.
    for imp in ctx.imports.iter().filter(|i| !i.wildcard) {
        let imported_as = imp
            .alias
            .as_deref()
            .unwrap_or_else(|| imp.path.rsplit('.').next().unwrap_or(""));
        if imported_as == name {
            return of_kind(
                index,
                index.by_fqn(&imp.path),
                SymbolKind::Class,
                EXPLICIT_IMPORT,
            );
        }
    }
    // Tier 2: same package, then wildcard imports.
    let same_pkg = if ctx.package.is_empty() {
        name.to_string()
    } else {
        format!("{}.{name}", ctx.package)
    };
    let found = of_kind(
        index,
        index.by_fqn(&same_pkg),
        SymbolKind::Class,
        SAME_PACKAGE,
    );
    if !found.is_empty() {
        return found;
    }
    let mut out = Found::new();
    for imp in ctx.imports.iter().filter(|i| i.wildcard) {
        out.extend(of_kind(
            index,
            index.by_fqn(&format!("{}.{name}", imp.path)),
            SymbolKind::Class,
            WILDCARD_IMPORT,
        ));
    }
    if !out.is_empty() {
        return out;
    }
    // Tier 3: any class with this simple name.
    let cands = of_kind(index, index.by_name(name), SymbolKind::Class, 1.0);
    let conf = tier3(cands.len().max(1));
    cands.into_iter().map(|(k, _)| (k, conf)).collect()
}

/// Keeps the callables that accept `arity` arguments. When none does but the
/// name matched, all are kept at reduced confidence so a call written against
/// an older signature still links to it.
fn by_arity(index: &SymbolIndex, cands: Found, arity: Option<usize>) -> Found {
    let Some(a) = arity else { return cands };
    let fits = |k: &SymbolKey| match index.get(k).and_then(|s| s.sym.arity) {
        Some((min, max)) => min <= a && a <= max,
        None => true,
    };
    let ok: Found = cands.iter().filter(|(k, _)| fits(k)).cloned().collect();
    if ok.is_empty() {
        cands
            .into_iter()
            .map(|(k, c)| (k, c * ARITY_MISMATCH))
            .collect()
    } else {
        ok
    }
}

/// Members called `name` on a class, searching supertypes up to three levels.
fn members(index: &SymbolIndex, class: &str, name: &str, conf: f64, depth: usize) -> Found {
    let Some(c) = index.get(class) else {
        return Found::new();
    };
    let own: Found = index
        .by_fqn(&format!("{}#{name}", c.sym.fqn))
        .iter()
        .filter(|k| k.starts_with(class))
        .map(|k| (k.clone(), conf))
        .collect();
    if !own.is_empty() || depth == 0 {
        return own;
    }
    let mut out = Found::new();
    for (sup, sc) in index.supers(class) {
        out.extend(members(index, sup, name, conf * sc * INHERITED, depth - 1));
    }
    out
}

/// Tier 3: callables anywhere with this name.
fn callables_by_name(
    index: &SymbolIndex,
    name: &str,
    arity: Option<usize>,
    top_level_only: bool,
) -> Found {
    let cands: Found = index
        .by_name(name)
        .iter()
        .filter(|k| {
            index.get(k).is_some_and(|s| {
                s.sym.kind == SymbolKind::Function && (!top_level_only || !s.sym.fqn.contains('#'))
            })
        })
        .map(|k| (k.clone(), 1.0))
        .collect();
    let cands = by_arity(index, cands, arity);
    let n = cands.len().max(1);
    cands.into_iter().map(|(k, c)| (k, c * tier3(n))).collect()
}

fn resolve_call(r: &RawRef, ctx: &FileContext, index: &SymbolIndex) -> Found {
    let name = r.name.as_str();
    match &r.receiver {
        Receiver::None => {
            // Member of the enclosing class or one of its supertypes.
            if let Some(class) = index.enclosing_class(&r.from) {
                let found = by_arity(
                    index,
                    members(index, &class.sym.key, name, SAME_FILE, 3),
                    r.arity,
                );
                if !found.is_empty() {
                    return found;
                }
            }
            // Top-level function: same file, explicit import, same package.
            let functions = |fqn: &str, conf: f64| {
                of_kind(index, index.by_fqn(fqn), SymbolKind::Function, conf)
            };
            let same_pkg = if ctx.package.is_empty() {
                name.to_string()
            } else {
                format!("{}.{name}", ctx.package)
            };
            let here: Found = functions(&same_pkg, SAME_PACKAGE)
                .into_iter()
                .map(|(k, c)| {
                    let same_file = index.get(&k).is_some_and(|s| s.file == ctx.path);
                    (k, if same_file { SAME_FILE } else { c })
                })
                .collect();
            if !here.is_empty() {
                return by_arity(index, here, r.arity);
            }
            for imp in ctx.imports.iter().filter(|i| !i.wildcard) {
                let imported_as = imp
                    .alias
                    .as_deref()
                    .unwrap_or_else(|| imp.path.rsplit('.').next().unwrap_or(""));
                if imported_as == name {
                    let found = functions(&imp.path, EXPLICIT_IMPORT);
                    if !found.is_empty() {
                        return by_arity(index, found, r.arity);
                    }
                }
            }
            // Constructor call: the class is the callee.
            let ctor = resolve_type(name, ctx, index);
            if !ctor.is_empty() && name.starts_with(char::is_uppercase) {
                return ctor;
            }
            let mut out = Found::new();
            for imp in ctx.imports.iter().filter(|i| i.wildcard) {
                out.extend(functions(&format!("{}.{name}", imp.path), WILDCARD_IMPORT));
            }
            if !out.is_empty() {
                return by_arity(index, out, r.arity);
            }
            callables_by_name(index, name, r.arity, true)
        }
        Receiver::Static(t) | Receiver::Typed(t) => {
            let factor = if matches!(r.receiver, Receiver::Typed(_)) {
                INFERRED_RECEIVER
            } else {
                1.0
            };
            let types = resolve_type(t, ctx, index);
            let mut out = Found::new();
            for (class, conf) in &types {
                out.extend(members(index, class, name, conf * factor, 3));
            }
            if !out.is_empty() {
                return by_arity(index, out, r.arity);
            }
            // A known project type without such a member: maybe an extension
            // function. An unknown type is an external library: no edge.
            if types.is_empty() {
                Found::new()
            } else {
                callables_by_name(index, name, r.arity, true)
            }
        }
        Receiver::Unknown => callables_by_name(index, name, r.arity, false),
    }
}

/// Resolves the raw references of one file into edges. Edges out of test code
/// become `tests` edges. Duplicate edges keep the highest confidence.
pub fn resolve_refs(ctx: &FileContext, refs: &[RawRef], index: &SymbolIndex) -> Vec<Edge> {
    let mut best: BTreeMap<(SymbolKey, SymbolKey, EdgeKind), f64> = BTreeMap::new();
    for r in refs {
        let (found, kind) = match r.kind {
            RefKind::Call => (resolve_call(r, ctx, index), EdgeKind::Calls),
            RefKind::Type | RefKind::Annotation => {
                (resolve_type(&r.name, ctx, index), EdgeKind::References)
            }
            RefKind::Super => (resolve_type(&r.name, ctx, index), EdgeKind::Implements),
        };
        let from_test = ctx.is_test || index.get(&r.from).is_some_and(|s| s.sym.is_test);
        let kind = if from_test && kind != EdgeKind::Implements {
            EdgeKind::Tests
        } else {
            kind
        };
        for (to, conf) in found {
            if to == r.from {
                continue;
            }
            let slot = best.entry((r.from.clone(), to, kind)).or_insert(0.0);
            if conf > *slot {
                *slot = conf;
            }
        }
    }
    best.into_iter()
        .map(|((from, to, kind), confidence)| Edge {
            from,
            to,
            kind,
            confidence,
        })
        .collect()
}
