//! Turns the matches of a tags query into file facts.

use concord_core::SymbolKind;
use concord_graph::{FileFacts, RawRef, Receiver, RefKind, Symbol, hash};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use tree_sitter::Node;

/// What a tagged node is: a definition or a reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum What {
    Def(SymbolKind),
    Ref(RefKind),
}

/// What one capture of a tags query means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// `@name`: the name node of the match.
    Name,
    /// `@definition.<kind>` or `@reference.<kind>`.
    Tagged(What),
    /// `@doc` and anything else: ignored.
    Other,
}

impl Role {
    /// Reads a capture name. Only the first segment after `definition.` or
    /// `reference.` decides the kind.
    pub(crate) fn of(capture: &str) -> Role {
        let first = |rest: &'_ str| rest.split('.').next().unwrap_or(rest).to_string();
        if capture == "name" {
            Role::Name
        } else if let Some(rest) = capture.strip_prefix("definition.") {
            Role::Tagged(What::Def(symbol_kind(&first(rest))))
        } else if let Some(rest) = capture.strip_prefix("reference.") {
            Role::Tagged(What::Ref(ref_kind(&first(rest))))
        } else {
            Role::Other
        }
    }
}

/// The graph knows types, callables and values; every tag kind maps to the
/// closest of the three. An unknown kind is a value: it then never becomes
/// the target of a call or type reference by name.
fn symbol_kind(kind: &str) -> SymbolKind {
    match kind {
        "class" | "interface" | "module" | "struct" | "enum" | "type" | "trait" | "union"
        | "namespace" | "object" | "mixin" | "protocol" | "extension" | "implementation" => {
            SymbolKind::Class
        }
        "function" | "method" | "macro" | "constructor" => SymbolKind::Function,
        _ => SymbolKind::Property,
    }
}

fn ref_kind(kind: &str) -> RefKind {
    match kind {
        "call" => RefKind::Call,
        "implementation" => RefKind::Super,
        _ => RefKind::Type,
    }
}

/// One query match that has both a tagged node and a name.
pub(crate) struct Hit<'t> {
    pub(crate) node: Node<'t>,
    pub(crate) name: Node<'t>,
    pub(crate) what: What,
}

/// A definition whose byte range is still open during the sweep.
struct Open {
    range: Range<usize>,
    key: String,
    fqn: String,
    kind: SymbolKind,
}

fn text<'a>(source: &'a [u8], range: Range<usize>) -> Cow<'a, str> {
    String::from_utf8_lossy(source.get(range).unwrap_or_default())
}

/// A name as it appears in keys: without whitespace, so a name spread over
/// lines gives the same key. `None` when nothing is left.
fn name_of(source: &[u8], node: Node) -> Option<String> {
    let name: String = text(source, node.byte_range())
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Builds the facts of one file. `hits` are in match order.
///
/// Definitions and references are swept in document order with a stack of
/// the definitions that enclose the current position, so each one finds its
/// innermost enclosing definition without a search.
pub(crate) fn facts(lang: &str, source: &[u8], mut hits: Vec<Hit>) -> FileFacts {
    // Stable: at equal ranges a definition comes before a reference, and two
    // patterns matching one node stay in match order.
    hits.sort_by_key(|h| {
        (
            h.node.start_byte(),
            Reverse(h.node.end_byte()),
            matches!(h.what, What::Ref(_)),
        )
    });

    let mut defined: HashSet<usize> = HashSet::new();
    let mut open: Vec<Open> = Vec::new();
    let mut symbols: BTreeMap<String, Symbol> = BTreeMap::new();
    let mut refs: Vec<RawRef> = Vec::new();

    for hit in &hits {
        let range = hit.node.byte_range();
        let Some(name) = name_of(source, hit.name) else {
            continue;
        };
        match hit.what {
            What::Def(kind) => {
                // Two patterns on one node are one definition: the first wins.
                if !defined.insert(hit.node.id()) {
                    continue;
                }
                // A definition is inside another only when strictly smaller.
                while open.last().is_some_and(|o| {
                    !(o.range.start <= range.start && range.end <= o.range.end) || o.range == range
                }) {
                    open.pop();
                }
                let parent = open.last();
                let fqn = match parent {
                    None => name.clone(),
                    // `Outer.Inner` for a type in a type, `Owner#member`
                    // for everything else, as the JVM adapters do.
                    Some(p) if p.kind == SymbolKind::Class && kind == SymbolKind::Class => {
                        format!("{}.{name}", p.fqn)
                    }
                    Some(p) => format!("{}#{name}", p.fqn),
                };
                let key = format!("{lang}:{fqn}");
                let (contract_hash, body_hash) = hashes(source, hit.node, hit.name);
                let symbol = Symbol {
                    key: key.clone(),
                    kind,
                    fqn: fqn.clone(),
                    name,
                    container: parent.map(|p| p.key.clone()),
                    contract_hash,
                    body_hash,
                    arity: None,
                    is_test: false,
                    line: hit.node.start_position().row + 1,
                };
                // Overloads and redefinitions share a key: the first
                // declaration stays and its hashes cover the others, the way
                // `SymbolIndex::insert` merges a key declared in two files.
                match symbols.get_mut(&key) {
                    Some(first) => {
                        first.contract_hash = hash(&[&first.contract_hash, &symbol.contract_hash]);
                        if !(first.body_hash.is_empty() && symbol.body_hash.is_empty()) {
                            first.body_hash = hash(&[&first.body_hash, &symbol.body_hash]);
                        }
                    }
                    None => {
                        symbols.insert(key.clone(), symbol);
                    }
                }
                open.push(Open {
                    range,
                    key,
                    fqn,
                    kind,
                });
            }
            What::Ref(kind) => {
                while open
                    .last()
                    .is_some_and(|o| !(o.range.start <= range.start && range.end <= o.range.end))
                {
                    open.pop();
                }
                // A reference outside every definition has no symbol to
                // start from.
                let Some(from) = open.last() else { continue };
                refs.push(RawRef {
                    from: from.key.clone(),
                    name,
                    receiver: Receiver::Unknown,
                    kind,
                    arity: None,
                });
            }
        }
    }

    let rank = |k: RefKind| match k {
        RefKind::Call => 0,
        RefKind::Type => 1,
        RefKind::Super => 2,
        RefKind::Annotation => 3,
    };
    refs.sort_by(|a, b| (&a.from, &a.name, rank(a.kind)).cmp(&(&b.from, &b.name, rank(b.kind))));
    refs.dedup();

    FileFacts {
        package: String::new(),
        imports: Vec::new(),
        symbols: symbols.into_values().collect(),
        refs,
    }
}

/// Contract and body hash of a definition.
///
/// The body is the node's `body` field; everything else except the name is
/// the contract. Without a `body` field the whole node is contract and the
/// body hash is empty.
fn hashes(source: &[u8], def: Node, name: Node) -> (String, String) {
    let body = def.child_by_field_name("body");
    let skip = [Some(name.id()), body.map(|b| b.id())];
    let contract = tokens(source, def, &skip);
    let body_hash = body.map_or_else(String::new, |b| digest(&tokens(source, b, &[])));
    (digest(&contract), body_hash)
}

fn digest(tokens: &[Cow<str>]) -> String {
    let parts: Vec<&str> = tokens.iter().map(|t| t.as_ref()).collect();
    hash(&parts)
}

enum Piece<'t> {
    Node(Node<'t>),
    /// Source between two children of a node.
    Gap(Range<usize>),
}

/// The tokens under `root` in document order, without comments and without
/// the subtrees in `skip`.
///
/// A token is a leaf node. Text of an inner node that no child covers (the
/// literal part of a string with escapes, a hidden terminal) counts as a
/// token as well, trimmed; otherwise an edit there would change no hash.
/// Whitespace between tokens is never part of one.
fn tokens<'a>(source: &'a [u8], root: Node, skip: &[Option<usize>]) -> Vec<Cow<'a, str>> {
    let mut out = Vec::new();
    let mut stack = vec![Piece::Node(root)];
    while let Some(piece) = stack.pop() {
        let node = match piece {
            Piece::Gap(range) => {
                match text(source, range) {
                    Cow::Borrowed(t) if !t.trim().is_empty() => out.push(Cow::Borrowed(t.trim())),
                    Cow::Owned(t) if !t.trim().is_empty() => {
                        out.push(Cow::Owned(t.trim().to_string()));
                    }
                    Cow::Borrowed(_) | Cow::Owned(_) => {}
                }
                continue;
            }
            Piece::Node(node) => node,
        };
        if skip.contains(&Some(node.id())) || node.kind().contains("comment") {
            continue;
        }
        if node.child_count() == 0 {
            let t = text(source, node.byte_range());
            if !t.is_empty() {
                out.push(t);
            }
            continue;
        }
        let mut pieces = Vec::new();
        let mut at = node.start_byte();
        let mut walk = node.walk();
        for child in node.children(&mut walk) {
            if child.start_byte() > at {
                pieces.push(Piece::Gap(at..child.start_byte()));
            }
            at = at.max(child.end_byte());
            pieces.push(Piece::Node(child));
        }
        if node.end_byte() > at {
            pieces.push(Piece::Gap(at..node.end_byte()));
        }
        stack.extend(pieces.into_iter().rev());
    }
    out
}
