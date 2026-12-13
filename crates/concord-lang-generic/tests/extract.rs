//! Extraction through a real grammar: tree-sitter-python and its tags query.

use concord_core::SymbolKind;
use concord_graph::{FileContext, FileFacts, Receiver, RefKind, Symbol, SymbolIndex, resolve_refs};
use concord_lang_generic::{EXTRACTOR_VERSION, ExtractError, Extractor, Limits};
use std::path::PathBuf;
use std::time::Duration;

const SOURCE: &str = r#"LIMIT = compute(3)


class Order:
    def total(self, tax):
        return add(self.net, tax)

    def close(self):
        self.total(0)
        audit("closed")

    class Line:
        def weight(self):
            return 1


def add(a, b):
    return a + b


def audit(message):
    def stamp():
        return now()
    print(stamp(), message)
"#;

fn fixture(file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/python")
        .join(file)
}

fn grammar() -> Vec<u8> {
    std::fs::read(fixture("grammar.wasm")).unwrap()
}

fn tags() -> String {
    std::fs::read_to_string(fixture("tags.scm")).unwrap()
}

fn python() -> Extractor {
    Extractor::new("python", &grammar(), &tags()).unwrap()
}

fn facts(text: &str) -> FileFacts {
    python().extract(text).unwrap()
}

fn symbol(facts: &FileFacts, key: &str) -> Symbol {
    facts
        .symbols
        .iter()
        .find(|s| s.key == key)
        .unwrap_or_else(|| panic!("no symbol {key}"))
        .clone()
}

fn reason(err: anyhow::Error) -> ExtractError {
    err.downcast::<ExtractError>().unwrap()
}

#[test]
fn a_class_its_methods_and_top_level_functions_become_symbols() {
    let f = facts(SOURCE);
    let keys: Vec<&str> = f.symbols.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "python:LIMIT",
            "python:Order",
            "python:Order#close",
            "python:Order#total",
            "python:Order.Line",
            "python:Order.Line#weight",
            "python:add",
            "python:audit",
            "python:audit#stamp",
        ]
    );

    let class = symbol(&f, "python:Order");
    assert_eq!(class.kind, SymbolKind::Class);
    assert_eq!(
        (class.fqn.as_str(), class.name.as_str()),
        ("Order", "Order")
    );
    assert_eq!(class.container, None);
    assert_eq!(class.line, 4);

    let method = symbol(&f, "python:Order#total");
    assert_eq!(method.kind, SymbolKind::Function);
    assert_eq!(
        (method.fqn.as_str(), method.name.as_str()),
        ("Order#total", "total")
    );
    assert_eq!(method.container.as_deref(), Some("python:Order"));
    assert_eq!(method.arity, None);
    assert!(!method.is_test);
    assert_eq!(method.line, 5);

    let nested = symbol(&f, "python:Order.Line#weight");
    assert_eq!(nested.container.as_deref(), Some("python:Order.Line"));
    assert_eq!(
        symbol(&f, "python:Order.Line").container.as_deref(),
        Some("python:Order")
    );

    let function = symbol(&f, "python:add");
    assert_eq!(function.kind, SymbolKind::Function);
    assert_eq!(function.fqn, "add");
    assert_eq!(function.container, None);
    assert!(!function.contract_hash.is_empty() && !function.body_hash.is_empty());

    // A module-level assignment has no `body` field: it is all contract.
    let constant = symbol(&f, "python:LIMIT");
    assert_eq!(constant.kind, SymbolKind::Property);
    assert!(!constant.contract_hash.is_empty());
    assert_eq!(constant.body_hash, "");

    assert_eq!(f.package, "");
    assert!(f.imports.is_empty());
}

#[test]
fn a_body_edit_changes_only_the_body_hash() {
    let before = facts(SOURCE);
    let after = facts(&SOURCE.replace("return a + b", "return b + a"));
    let (old, new) = (symbol(&before, "python:add"), symbol(&after, "python:add"));
    assert_eq!(old.contract_hash, new.contract_hash);
    assert_ne!(old.body_hash, new.body_hash);
    // Nothing else moved.
    for s in before.symbols.iter().filter(|s| s.key != "python:add") {
        assert_eq!(s, &symbol(&after, &s.key));
    }
    assert_eq!(before.refs, after.refs);
}

#[test]
fn text_inside_a_string_with_an_escape_is_part_of_the_body() {
    let before = facts("def greet():\n    return \"hello\\nworld\"\n");
    let after = facts("def greet():\n    return \"hello\\nthere\"\n");
    let (old, new) = (
        symbol(&before, "python:greet"),
        symbol(&after, "python:greet"),
    );
    assert_eq!(old.contract_hash, new.contract_hash);
    assert_ne!(old.body_hash, new.body_hash);
}

#[test]
fn a_signature_edit_changes_the_contract_hash() {
    let before = facts(SOURCE);
    let after = facts(&SOURCE.replace("def add(a, b):", "def add(a, b, c=0):"));
    let (old, new) = (symbol(&before, "python:add"), symbol(&after, "python:add"));
    assert_ne!(old.contract_hash, new.contract_hash);
    assert_eq!(old.body_hash, new.body_hash);

    // A member's signature is the member's contract, the class's body.
    let after = facts(&SOURCE.replace("def total(self, tax):", "def total(self, tax, rate):"));
    assert_ne!(
        symbol(&before, "python:Order#total").contract_hash,
        symbol(&after, "python:Order#total").contract_hash
    );
    let (old, new) = (
        symbol(&before, "python:Order"),
        symbol(&after, "python:Order"),
    );
    assert_eq!(old.contract_hash, new.contract_hash);
    assert_ne!(old.body_hash, new.body_hash);

    // Supertypes are part of the class header.
    let after = facts(&SOURCE.replace("class Order:", "class Order(Base):"));
    assert_ne!(
        symbol(&before, "python:Order").contract_hash,
        symbol(&after, "python:Order").contract_hash
    );
}

#[test]
fn a_rename_keeps_the_contract_hash() {
    let before = facts(SOURCE);
    let after = facts(&SOURCE.replace("def add(a, b):", "def plus(a, b):"));
    assert!(after.symbols.iter().all(|s| s.key != "python:add"));
    let (old, new) = (symbol(&before, "python:add"), symbol(&after, "python:plus"));
    assert_eq!(old.contract_hash, new.contract_hash);
    assert_eq!(old.body_hash, new.body_hash);

    let after = facts(&SOURCE.replace("class Order:", "class Purchase:"));
    assert_eq!(
        symbol(&before, "python:Order").contract_hash,
        symbol(&after, "python:Purchase").contract_hash
    );
}

#[test]
fn comments_and_whitespace_change_nothing() {
    let before = facts(SOURCE);
    let noisy = SOURCE
        .replace("def add(a, b):", "def add( a,  b ) :  # sums")
        .replace("return a + b", "# explain\n    return a   +   b\n\n")
        .replace(
            "class Order:",
            "# the order\nclass   Order :\n    # members",
        )
        .replace("LIMIT = compute(3)", "LIMIT   =   compute( 3 )  # cap");
    assert_ne!(noisy, SOURCE);
    let after = facts(&noisy);
    assert_eq!(before.refs, after.refs);
    assert_eq!(before.symbols.len(), after.symbols.len());
    for (old, new) in before.symbols.iter().zip(&after.symbols) {
        // Only the line may move.
        assert_eq!(
            Symbol {
                line: 0,
                ..old.clone()
            },
            Symbol {
                line: 0,
                ..new.clone()
            }
        );
    }
}

#[test]
fn refs_carry_the_innermost_enclosing_symbol() {
    let f = facts(&format!("{SOURCE}\nprint(add(1, 2))\n"));
    let refs: Vec<(&str, &str)> = f
        .refs
        .iter()
        .map(|r| (r.from.as_str(), r.name.as_str()))
        .collect();
    assert_eq!(
        refs,
        [
            ("python:LIMIT", "compute"),
            ("python:Order#close", "audit"),
            ("python:Order#close", "total"),
            ("python:Order#total", "add"),
            ("python:audit", "print"),
            ("python:audit", "stamp"),
            ("python:audit#stamp", "now"),
        ],
        "the trailing module-level call is outside every definition"
    );
    for r in &f.refs {
        assert_eq!(r.kind, RefKind::Call);
        assert_eq!(r.receiver, Receiver::Unknown);
        assert_eq!(r.arity, None);
    }
}

#[test]
fn redefinitions_share_one_symbol_whose_hashes_cover_all_of_them() {
    let one = "def f(a):\n    return 1\n";
    let two = "def f(a):\n    return 1\n\ndef f(a, b):\n    return 2\n";
    let single = symbol(&facts(one), "python:f");
    let f = facts(two);
    assert_eq!(f.symbols.len(), 1);
    let merged = symbol(&f, "python:f");
    assert_eq!(merged.line, 1);
    assert_ne!(merged.contract_hash, single.contract_hash);
    assert_ne!(merged.body_hash, single.body_hash);

    // Editing only the second declaration is visible on the shared symbol.
    let edited = symbol(&facts(&two.replace("return 2", "return 3")), "python:f");
    assert_eq!(edited.contract_hash, merged.contract_hash);
    assert_ne!(edited.body_hash, merged.body_hash);
}

#[test]
fn the_shared_resolver_and_patterns_work_on_the_symbols() {
    let f = facts(SOURCE);
    let mut index = SymbolIndex::default();
    for s in &f.symbols {
        index.insert(s.clone(), "shop/order.py");
    }
    assert_eq!(
        index.resolve_pattern("Order#*"),
        [
            "python:Order#close",
            "python:Order#total",
            "python:Order.Line",
            "python:Order.Line#weight",
        ]
    );
    assert_eq!(
        index.resolve_pattern("python:Order#total"),
        ["python:Order#total"]
    );
    assert_eq!(
        index.resolve_pattern("Line#weight"),
        ["python:Order.Line#weight"]
    );
    assert_eq!(index.resolve_pattern("add"), ["python:add"]);

    let ctx = FileContext {
        path: "shop/order.py",
        package: &f.package,
        imports: &f.imports,
        is_test: false,
    };
    let edges = resolve_refs(&ctx, &f.refs, &index);
    let has = |from: &str, to: &str| edges.iter().any(|e| e.from == from && e.to == to);
    assert!(has("python:Order#total", "python:add"));
    assert!(has("python:Order#close", "python:Order#total"));
    assert!(has("python:Order#close", "python:audit"));
    assert!(has("python:audit", "python:audit#stamp"));
}

#[test]
fn two_runs_give_identical_facts() {
    let mut one = python();
    let first = one.extract(SOURCE).unwrap();
    assert_eq!(first, one.extract(SOURCE).unwrap(), "same extractor");
    assert_eq!(first, facts(SOURCE), "fresh extractor");
    assert!(first.symbols.windows(2).all(|w| w[0].key < w[1].key));
    assert!(facts("").symbols.is_empty());
    assert_eq!(EXTRACTOR_VERSION, 1);
}

#[test]
fn broken_source_still_gives_the_symbols_that_parse() {
    let f = facts("def ok():\n    return 1\n\ndef broken(:\n");
    assert!(f.symbols.iter().any(|s| s.key == "python:ok"));
}

#[test]
fn oversize_input_is_refused() {
    let limits = Limits::default();
    assert_eq!(limits.max_source_bytes, 2 * 1024 * 1024);
    let mut small = python().with_limits(Limits {
        max_source_bytes: 16,
        ..limits
    });
    assert!(small.extract("x = 1\n").is_ok());
    let err = small.extract("x = 1  # seventeen").unwrap_err();
    assert_eq!(
        reason(err),
        ExtractError::SourceTooLarge { bytes: 18, max: 16 }
    );

    let big = "#".repeat(2 * 1024 * 1024 + 1);
    let err = python().extract(&big).unwrap_err();
    assert!(matches!(reason(err), ExtractError::SourceTooLarge { .. }));
}

#[test]
fn a_parse_over_budget_is_an_error_and_the_extractor_stays_usable() {
    let mut e = python().with_limits(Limits {
        parse_budget: Duration::ZERO,
        ..Limits::default()
    });
    let long = "def f(a, b):\n    return a + b\n".repeat(20_000);
    let err = e.extract(&long).unwrap_err();
    assert_eq!(
        reason(err),
        ExtractError::ParseStopped {
            budget: Duration::ZERO
        }
    );
    // The stopped parse does not leak into the next file.
    let mut e = e.with_limits(Limits::default());
    assert_eq!(e.extract(SOURCE).unwrap(), facts(SOURCE));
}

#[test]
fn an_exceeded_match_limit_is_an_error_not_partial_facts() {
    let mut e = python().with_limits(Limits {
        max_matches: 1,
        ..Limits::default()
    });
    let calls = "def f():\n    a(b(c(d(e(g(h(1)))))))\n".repeat(50);
    let err = e.extract(&calls).unwrap_err();
    assert_eq!(reason(err), ExtractError::MatchLimitExceeded { limit: 1 });
}

#[test]
fn a_bad_query_fails() {
    let grammar = grammar();
    for query in [
        "(class_definition name: (identifier) @name",
        "(no_such_node) @definition.class",
    ] {
        let err = Extractor::new("python", &grammar, query).unwrap_err();
        assert!(matches!(reason(err), ExtractError::Query { .. }), "{query}");
    }
}

#[test]
fn wrong_grammar_bytes_fail_without_panic() {
    let tags = tags();
    let good = grammar();
    let truncated = &good[..good.len() / 2];
    for bytes in [&b""[..], b"not wasm at all", b"\0asm\x01\0\0\0", truncated] {
        let err = Extractor::new("python", bytes, &tags).unwrap_err();
        assert!(matches!(reason(err), ExtractError::Grammar { .. }));
    }
    // The right bytes under another grammar's name.
    let err = Extractor::new("ruby", &good, &tags).unwrap_err();
    assert!(matches!(reason(err), ExtractError::Grammar { .. }));
}

#[test]
fn an_invalid_name_is_refused_before_the_grammar_is_loaded() {
    let (good, tags) = (grammar(), tags());
    for name in ["", "py\0thon", "Python", "../python", "py:thon", "py thon"] {
        let err = Extractor::new(name, &good, &tags).unwrap_err();
        assert_eq!(reason(err), ExtractError::InvalidName(name.to_string()));
    }
}
