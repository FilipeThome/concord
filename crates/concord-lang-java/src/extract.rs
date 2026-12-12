use concord_core::SymbolKind;
use concord_graph::{FileFacts, Import, RawRef, Receiver, RefKind, Symbol, hash};
use std::collections::BTreeMap;
use tree_sitter::{Node, Parser};

const TYPE_DECLS: [&str; 5] = [
    "class_declaration",
    "interface_declaration",
    "enum_declaration",
    "record_declaration",
    "annotation_type_declaration",
];
/// Members that become symbols of their own; excluded from the class body hash.
const MEMBER_KINDS: [&str; 7] = [
    "class_declaration",
    "interface_declaration",
    "enum_declaration",
    "record_declaration",
    "annotation_type_declaration",
    "method_declaration",
    "field_declaration",
];
/// Annotations that wire a dependency in by type.
const WIRING: [&str; 5] = ["Autowired", "Inject", "Resource", "Bean", "MockBean"];

type Scope = BTreeMap<String, String>;

fn named(n: Node) -> Vec<Node> {
    let mut c = n.walk();
    n.named_children(&mut c).collect()
}

fn is_type(kind: &str) -> bool {
    matches!(
        kind,
        "type_identifier"
            | "generic_type"
            | "scoped_type_identifier"
            | "array_type"
            | "integral_type"
            | "floating_point_type"
            | "boolean_type"
            | "void_type"
            | "annotated_type"
    )
}

struct Cx<'a> {
    src: &'a str,
    facts: FileFacts,
}

impl<'a> Cx<'a> {
    fn text(&self, n: Node) -> &'a str {
        &self.src[n.byte_range()]
    }

    fn squeezed(&self, n: Node) -> String {
        self.text(n)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    /// Leaf tokens of `n` that start before `stop`, joined by spaces, without
    /// comments, the node `skip_id` and subtrees of `skip_kinds`.
    fn tokens(&self, n: Node, stop: usize, skip_id: Option<usize>, skip_kinds: &[&str]) -> String {
        let mut out = String::new();
        let mut stack = vec![n];
        while let Some(cur) = stack.pop() {
            if cur.start_byte() >= stop
                || Some(cur.id()) == skip_id
                || cur.kind().contains("comment")
            {
                continue;
            }
            if cur.id() != n.id() && skip_kinds.contains(&cur.kind()) {
                continue;
            }
            if cur.child_count() == 0 {
                out.push_str(self.text(cur));
                out.push(' ');
                continue;
            }
            let mut c = cur.walk();
            let kids: Vec<Node> = cur.children(&mut c).collect();
            stack.extend(kids.into_iter().rev());
        }
        out
    }

    /// Erased type name: generics dropped, arrays kept.
    fn type_name(&self, n: Node) -> String {
        match n.kind() {
            "generic_type" | "annotated_type" => named(n)
                .into_iter()
                .find(|c| is_type(c.kind()))
                .map(|c| self.type_name(c))
                .unwrap_or_default(),
            "array_type" => {
                let element = n
                    .child_by_field_name("element")
                    .map(|e| self.type_name(e))
                    .unwrap_or_default();
                let dims = n
                    .child_by_field_name("dimensions")
                    .map(|d| self.squeezed(d))
                    .unwrap_or_else(|| "[]".into());
                format!("{element}{dims}")
            }
            _ => self.squeezed(n),
        }
    }

    fn push_ref(
        &mut self,
        from: &str,
        name: String,
        receiver: Receiver,
        kind: RefKind,
        arity: Option<usize>,
    ) {
        if !name.is_empty() {
            self.facts.refs.push(RawRef {
                from: from.to_string(),
                name,
                receiver,
                kind,
                arity,
            });
        }
    }

    /// Names of the annotations in a declaration's modifiers.
    fn annotations(&self, n: Node) -> Vec<&'a str> {
        named(n)
            .into_iter()
            .filter(|m| m.kind() == "modifiers")
            .flat_map(named)
            .filter(|a| matches!(a.kind(), "marker_annotation" | "annotation"))
            .filter_map(|a| a.child_by_field_name("name"))
            .map(|name| self.text(name).rsplit('.').next().unwrap_or(""))
            .collect()
    }

    /// Records a reference for every class type inside `n`.
    fn types(&mut self, n: Node, from: &str, kind: RefKind) {
        match n.kind() {
            "type_identifier" | "scoped_type_identifier" => {
                return self.push_ref(from, self.squeezed(n), Receiver::None, kind, None);
            }
            _ => {}
        }
        for c in named(n) {
            self.types(c, from, kind);
        }
    }

    fn type_decl(&mut self, n: Node, parent_fqn: &str, parent_key: Option<&str>) {
        let Some(name_node) = n.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_node);
        let fqn = if parent_fqn.is_empty() {
            name.to_string()
        } else {
            format!("{parent_fqn}.{name}")
        };
        let key = format!("java:{fqn}");
        let body = n.child_by_field_name("body");
        let header_end = body.map_or(n.end_byte(), |b| b.start_byte());

        // Members; an enum keeps them under `enum_body_declarations`.
        let mut members: Vec<Node> = Vec::new();
        for m in body.map(named).unwrap_or_default() {
            if m.kind() == "enum_body_declarations" {
                members.extend(named(m));
            } else {
                members.push(m);
            }
        }

        // Constructor signatures are part of what callers of `new` rely on.
        let mut contract = self.tokens(n, header_end, Some(name_node.id()), &[]);
        for ctor in members
            .iter()
            .filter(|m| m.kind() == "constructor_declaration")
        {
            let end = ctor
                .child_by_field_name("body")
                .map_or(ctor.end_byte(), |b| b.start_byte());
            contract.push_str(&self.tokens(
                *ctor,
                end,
                ctor.child_by_field_name("name").map(|x| x.id()),
                &[],
            ));
        }
        let arity = (n.kind() == "record_declaration")
            .then(|| n.child_by_field_name("parameters").map(|p| named(p).len()))
            .flatten()
            .map(|count| (count, count));

        for c in named(n) {
            if matches!(
                c.kind(),
                "superclass" | "super_interfaces" | "extends_interfaces"
            ) {
                self.types(c, &key, RefKind::Super);
            }
        }
        self.facts.symbols.push(Symbol {
            key: key.clone(),
            kind: SymbolKind::Class,
            fqn: fqn.clone(),
            name: name.to_string(),
            container: parent_key.map(str::to_string),
            contract_hash: hash(&[&contract]),
            body_hash: hash(&[&body
                .map(|b| self.tokens(b, usize::MAX, None, &MEMBER_KINDS))
                .unwrap_or_default()]),
            arity,
            is_test: false,
            line: n.start_position().row + 1,
        });

        let mut scope = Scope::new();
        if let Some(params) = n.child_by_field_name("parameters") {
            self.params(params, &key, &mut scope);
        }
        for f in members.iter().filter(|m| m.kind() == "field_declaration") {
            if let Some(ty) = f.child_by_field_name("type") {
                for d in named(*f)
                    .into_iter()
                    .filter(|d| d.kind() == "variable_declarator")
                {
                    if let Some(id) = d.child_by_field_name("name") {
                        scope.insert(self.text(id).to_string(), self.type_name(ty));
                    }
                }
            }
        }
        for m in members {
            match m.kind() {
                k if TYPE_DECLS.contains(&k) => self.type_decl(m, &fqn, Some(&key)),
                "method_declaration" => self.method(m, &fqn, &key, &scope),
                "field_declaration" => self.field(m, &fqn, &key, &scope),
                // Constructors, initializer blocks, enum constants.
                _ => self.exprs(m, &key, &mut scope.clone()),
            }
        }
    }

    /// Adds formal parameters to the scope and returns their erased types and
    /// whether the last one is variadic.
    fn params(&mut self, params: Node, from: &str, scope: &mut Scope) -> (Vec<String>, bool) {
        let mut types = Vec::new();
        let mut variadic = false;
        for p in named(params) {
            match p.kind() {
                "formal_parameter" => {
                    let (Some(ty), Some(id)) =
                        (p.child_by_field_name("type"), p.child_by_field_name("name"))
                    else {
                        continue;
                    };
                    scope.insert(self.text(id).to_string(), self.type_name(ty));
                    types.push(self.type_name(ty));
                    self.types(ty, from, RefKind::Type);
                }
                "spread_parameter" => {
                    let parts = named(p);
                    let Some(ty) = parts.iter().find(|c| is_type(c.kind())) else {
                        continue;
                    };
                    if let Some(id) = parts
                        .iter()
                        .find(|c| c.kind() == "variable_declarator")
                        .and_then(|d| d.child_by_field_name("name"))
                    {
                        scope.insert(
                            self.text(id).to_string(),
                            format!("{}[]", self.type_name(*ty)),
                        );
                    }
                    types.push(format!("{}...", self.type_name(*ty)));
                    self.types(*ty, from, RefKind::Type);
                    variadic = true;
                }
                _ => {}
            }
        }
        (types, variadic)
    }

    fn method(&mut self, n: Node, class_fqn: &str, class_key: &str, scope: &Scope) {
        let Some(name_node) = n.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_node);
        let body = n.child_by_field_name("body");
        let header_end = body.map_or(n.end_byte(), |b| b.start_byte());
        let mut scope = scope.clone();
        // The key needs the parameter types before any reference is recorded.
        let params = n.child_by_field_name("parameters");
        let mut probe = Cx {
            src: self.src,
            facts: FileFacts::default(),
        };
        let (types, variadic) = params
            .map(|p| probe.params(p, "", &mut Scope::new()))
            .unwrap_or_default();
        let fqn = format!("{class_fqn}#{name}");
        let key = format!("java:{fqn}({})", types.join(","));
        let count = types.len();
        let annotations = self.annotations(n);

        self.facts.symbols.push(Symbol {
            key: key.clone(),
            kind: SymbolKind::Function,
            fqn,
            name: name.to_string(),
            container: Some(class_key.to_string()),
            contract_hash: hash(&[&self.tokens(n, header_end, Some(name_node.id()), &[])]),
            body_hash: hash(&[&body
                .map(|b| self.tokens(b, usize::MAX, None, &[]))
                .unwrap_or_default()]),
            arity: Some(if variadic {
                (count - 1, usize::MAX)
            } else {
                (count, count)
            }),
            is_test: annotations.iter().any(|a| a.contains("Test")),
            line: n.start_position().row + 1,
        });
        if let Some(p) = params {
            self.params(p, &key, &mut scope);
        }
        // A `@Bean` method wires its return type into the application.
        let wired = annotations.iter().any(|a| WIRING.contains(a));
        if let Some(ret) = n.child_by_field_name("type") {
            self.types(
                ret,
                &key,
                if wired {
                    RefKind::Annotation
                } else {
                    RefKind::Type
                },
            );
        }
        for c in named(n) {
            if c.kind() == "throws" {
                self.types(c, &key, RefKind::Type);
            }
        }
        if let Some(b) = body {
            self.exprs(b, &key, &mut scope);
        }
    }

    fn field(&mut self, n: Node, class_fqn: &str, class_key: &str, scope: &Scope) {
        let Some(ty) = n.child_by_field_name("type") else {
            return;
        };
        let wired = self.annotations(n).iter().any(|a| WIRING.contains(a));
        let declarators: Vec<Node> = named(n)
            .into_iter()
            .filter(|d| d.kind() == "variable_declarator")
            .collect();
        let header_end = declarators.first().map_or(n.end_byte(), |d| d.start_byte());
        let header = self.tokens(n, header_end, None, &[]);
        for d in declarators {
            let Some(name_node) = d.child_by_field_name("name") else {
                continue;
            };
            let name = self.text(name_node);
            let fqn = format!("{class_fqn}#{name}");
            let key = format!("java:{fqn}");
            self.facts.symbols.push(Symbol {
                key: key.clone(),
                kind: SymbolKind::Property,
                fqn,
                name: name.to_string(),
                container: Some(class_key.to_string()),
                contract_hash: hash(&[&header]),
                body_hash: hash(&[
                    &header,
                    &self.tokens(d, usize::MAX, Some(name_node.id()), &[]),
                ]),
                arity: None,
                is_test: false,
                line: n.start_position().row + 1,
            });
            self.types(
                ty,
                &key,
                if wired {
                    RefKind::Annotation
                } else {
                    RefKind::Type
                },
            );
            if let Some(value) = d.child_by_field_name("value") {
                self.exprs(value, &key, &mut scope.clone());
            }
        }
    }

    /// Walks statements and expressions, recording calls and type references
    /// made by `from` and tracking the types of locals.
    fn exprs(&mut self, n: Node, from: &str, scope: &mut Scope) {
        match n.kind() {
            "type_identifier" | "scoped_type_identifier" => {
                return self.types(n, from, RefKind::Type);
            }
            "method_invocation" => self.invocation(n, from, scope),
            "object_creation_expression" => {
                if let Some(ty) = n.child_by_field_name("type") {
                    let arity = n.child_by_field_name("arguments").map(|a| named(a).len());
                    self.push_ref(
                        from,
                        self.type_name(ty),
                        Receiver::None,
                        RefKind::Call,
                        arity,
                    );
                }
            }
            "local_variable_declaration" => {
                if let Some(ty) = n.child_by_field_name("type") {
                    for d in named(n)
                        .into_iter()
                        .filter(|d| d.kind() == "variable_declarator")
                    {
                        let Some(id) = d.child_by_field_name("name") else {
                            continue;
                        };
                        // `var x = new Foo()` takes its type from the constructor.
                        let inferred = d
                            .child_by_field_name("value")
                            .filter(|v| {
                                v.kind() == "object_creation_expression" && self.text(ty) == "var"
                            })
                            .and_then(|v| v.child_by_field_name("type"));
                        scope.insert(
                            self.text(id).to_string(),
                            self.type_name(inferred.unwrap_or(ty)),
                        );
                    }
                }
            }
            "formal_parameter" | "catch_formal_parameter" => {
                let ty = n
                    .child_by_field_name("type")
                    .or_else(|| named(n).into_iter().find(|c| is_type(c.kind())));
                if let (Some(ty), Some(id)) = (ty, n.child_by_field_name("name")) {
                    scope.insert(self.text(id).to_string(), self.type_name(ty));
                }
            }
            _ => {}
        }
        for c in named(n) {
            self.exprs(c, from, scope);
        }
    }

    fn invocation(&mut self, n: Node, from: &str, scope: &Scope) {
        let Some(name) = n.child_by_field_name("name") else {
            return;
        };
        let arity = n.child_by_field_name("arguments").map(|a| named(a).len());
        let receiver = match n.child_by_field_name("object") {
            None => Receiver::None,
            Some(o) => match o.kind() {
                "this" | "super" => Receiver::None,
                "identifier" => {
                    let t = self.text(o);
                    match scope.get(t) {
                        Some(ty) => Receiver::Typed(ty.clone()),
                        None if t.starts_with(char::is_uppercase) => {
                            Receiver::Static(t.to_string())
                        }
                        None => Receiver::Unknown,
                    }
                }
                "field_access" => {
                    let object = o.child_by_field_name("object");
                    let field = o
                        .child_by_field_name("field")
                        .map(|f| self.text(f))
                        .unwrap_or("");
                    if object.is_some_and(|x| x.kind() == "this") {
                        scope
                            .get(field)
                            .map_or(Receiver::Unknown, |ty| Receiver::Typed(ty.clone()))
                    } else if field.starts_with(char::is_uppercase) {
                        // `com.shop.Helper.log()` or `Outer.Inner.f()`.
                        Receiver::Static(self.squeezed(o))
                    } else {
                        Receiver::Unknown
                    }
                }
                _ => Receiver::Unknown,
            },
        };
        self.push_ref(
            from,
            self.text(name).to_string(),
            receiver,
            RefKind::Call,
            arity,
        );
    }
}

/// Extracts symbols, hashes and raw references from Java source.
pub fn extract(text: &str) -> FileFacts {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_java::LANGUAGE.into())
        .expect("grammar matches the pinned tree-sitter");
    let Some(tree) = parser.parse(text, None) else {
        return FileFacts::default();
    };
    let mut cx = Cx {
        src: text,
        facts: FileFacts::default(),
    };
    let top = named(tree.root_node());
    for n in &top {
        match n.kind() {
            "package_declaration" => {
                if let Some(id) = named(*n)
                    .into_iter()
                    .find(|c| matches!(c.kind(), "scoped_identifier" | "identifier"))
                {
                    cx.facts.package = cx.squeezed(id);
                }
            }
            "import_declaration" => {
                let parts = named(*n);
                let Some(id) = parts
                    .iter()
                    .find(|c| matches!(c.kind(), "scoped_identifier" | "identifier"))
                else {
                    continue;
                };
                let wildcard = parts.iter().any(|c| c.kind() == "asterisk");
                let mut path = cx.squeezed(*id);
                let mut alias = None;
                // `import static a.B.helper` names a member: `a.B#helper`.
                let is_static = cx
                    .text(*n)
                    .trim_start_matches("import")
                    .trim_start()
                    .starts_with("static");
                if is_static
                    && !wildcard
                    && let Some((owner, member)) = path.rsplit_once('.')
                {
                    alias = Some(member.to_string());
                    path = format!("{owner}#{member}");
                }
                cx.facts.imports.push(Import {
                    path,
                    wildcard,
                    alias,
                });
            }
            _ => {}
        }
    }
    let package = cx.facts.package.clone();
    for n in top {
        if TYPE_DECLS.contains(&n.kind()) {
            cx.type_decl(n, &package, None);
        }
    }
    cx.facts
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVICE: &str = r#"
package com.shop;

import com.shop.pay.Gateway;
import java.util.*;
import static com.shop.Util.helper;

@Service
public class OrderService extends Base implements Auditable, Other<String> {
    @Autowired private Gateway gateway;
    private final Map<String, List<Money>> cache = new HashMap<>();

    public OrderService(Gateway g) { this.gateway = g; }

    @Transactional
    public Receipt charge(Money amount, List<String> tags, int... extra) throws PayException {
        Receipt r = gateway.authorize(amount);
        helper(r);
        var s = new Store();
        s.save(r);
        Helper.log(r);
        this.name();
        this.gateway.ping();
        unknown().thing(1, 2);
        return new Receipt(r);
    }

    public Receipt charge(Money amount) { return charge(amount, List.of()); }

    @Override public String name() { return "n"; }

    @Bean public Gateway gatewayBean() { return new Gateway(); }

    static class Inner {}
    interface Cb { default void run() {} void go(int[] a); }
}

enum Color { RED, GREEN; int code() { return 1; } }
record Point(int x, int y) {}
class OrderServiceTest { @Test void charges() { new OrderService(null).name(); } }
"#;

    fn sym<'a>(f: &'a FileFacts, key: &str) -> &'a Symbol {
        f.symbols.iter().find(|s| s.key == key).unwrap_or_else(|| {
            panic!(
                "no symbol {key}; have {:#?}",
                f.symbols.iter().map(|s| &s.key).collect::<Vec<_>>()
            )
        })
    }

    const CHARGE: &str = "java:com.shop.OrderService#charge(Money,List,int...)";
    const CLASS: &str = "java:com.shop.OrderService";

    #[test]
    fn symbols_and_keys() {
        let f = extract(SERVICE);
        assert_eq!(f.package, "com.shop");
        assert_eq!(
            f.imports,
            [
                Import {
                    path: "com.shop.pay.Gateway".into(),
                    wildcard: false,
                    alias: None
                },
                Import {
                    path: "java.util".into(),
                    wildcard: true,
                    alias: None
                },
                Import {
                    path: "com.shop.Util#helper".into(),
                    wildcard: false,
                    alias: Some("helper".into())
                },
            ]
        );
        let keys: Vec<&str> = f.symbols.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                CLASS,
                "java:com.shop.OrderService#gateway",
                "java:com.shop.OrderService#cache",
                CHARGE,
                // Overloads are separate symbols, keyed by erased types.
                "java:com.shop.OrderService#charge(Money)",
                "java:com.shop.OrderService#name()",
                "java:com.shop.OrderService#gatewayBean()",
                "java:com.shop.OrderService.Inner",
                "java:com.shop.OrderService.Cb",
                "java:com.shop.OrderService.Cb#run()",
                "java:com.shop.OrderService.Cb#go(int[])",
                "java:com.shop.Color",
                "java:com.shop.Color#code()",
                "java:com.shop.Point",
                "java:com.shop.OrderServiceTest",
                "java:com.shop.OrderServiceTest#charges()",
            ]
        );
        assert_eq!(sym(&f, CHARGE).arity, Some((2, usize::MAX)));
        assert_eq!(
            sym(&f, "java:com.shop.OrderService#charge(Money)").arity,
            Some((1, 1))
        );
        assert_eq!(sym(&f, "java:com.shop.Point").arity, Some((2, 2)));
        assert_eq!(sym(&f, CHARGE).container.as_deref(), Some(CLASS));
        assert_eq!(
            sym(&f, "java:com.shop.OrderService.Inner")
                .container
                .as_deref(),
            Some(CLASS)
        );
        assert!(sym(&f, "java:com.shop.OrderServiceTest#charges()").is_test);
    }

    #[test]
    fn references() {
        let f = extract(SERVICE);
        let typed = |t: &str| Receiver::Typed(t.into());
        let calls: Vec<(&str, &Receiver, Option<usize>)> = f
            .refs
            .iter()
            .filter(|r| r.from == CHARGE && r.kind == RefKind::Call)
            .map(|r| (r.name.as_str(), &r.receiver, r.arity))
            .collect();
        assert_eq!(
            calls,
            [
                ("authorize", &typed("Gateway"), Some(1)),
                ("helper", &Receiver::None, Some(1)),
                ("Store", &Receiver::None, Some(0)),
                ("save", &typed("Store"), Some(1)),
                ("log", &Receiver::Static("Helper".into()), Some(1)),
                ("name", &Receiver::None, Some(0)),
                ("ping", &typed("Gateway"), Some(0)),
                ("thing", &Receiver::Unknown, Some(2)),
                ("unknown", &Receiver::None, Some(0)),
                ("Receipt", &Receiver::None, Some(1)),
            ]
        );
        let supers: Vec<&str> = f
            .refs
            .iter()
            .filter(|r| r.kind == RefKind::Super)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(supers, ["Base", "Auditable", "Other", "String"]);
        // Spring wiring: the autowired field and the bean's return type.
        let wired: Vec<(&str, &str)> = f
            .refs
            .iter()
            .filter(|r| r.kind == RefKind::Annotation)
            .map(|r| (r.from.as_str(), r.name.as_str()))
            .collect();
        assert_eq!(
            wired,
            [
                ("java:com.shop.OrderService#gateway", "Gateway"),
                ("java:com.shop.OrderService#gatewayBean()", "Gateway")
            ]
        );
        // The constructor's references belong to the class.
        assert!(
            f.refs
                .iter()
                .any(|r| r.from == CLASS && r.name == "Gateway" && r.kind == RefKind::Type)
        );
    }

    #[test]
    fn hashes_ignore_formatting_and_separate_contract_from_body() {
        let base = extract(SERVICE);
        let charge = sym(&base, CHARGE);

        let reformatted = SERVICE
            .replace("public Receipt charge(Money amount, List<String> tags,", "public Receipt charge(\n            Money amount, // amount\n            List<String> tags,")
            .replace("helper(r);", "helper( r );  /* audit */");
        let r = extract(&reformatted);
        assert_eq!(
            (&sym(&r, CHARGE).contract_hash, &sym(&r, CHARGE).body_hash),
            (&charge.contract_hash, &charge.body_hash)
        );

        let body = extract(&SERVICE.replace("helper(r);", "helper(null);"));
        assert_eq!(sym(&body, CHARGE).contract_hash, charge.contract_hash);
        assert_ne!(sym(&body, CHARGE).body_hash, charge.body_hash);
        assert_eq!(
            sym(&body, CLASS).contract_hash,
            sym(&base, CLASS).contract_hash
        );
        assert_eq!(sym(&body, CLASS).body_hash, sym(&base, CLASS).body_hash);

        // Return type, thrown types, visibility and annotations are contract.
        for (from, to) in [
            (
                "public Receipt charge(Money amount, List",
                "public Object charge(Money amount, List",
            ),
            ("throws PayException", "throws PayException, OtherException"),
            (
                "@Transactional\n    public",
                "@Transactional\n    protected",
            ),
            ("@Transactional", "@Transactional(readOnly = true)"),
        ] {
            let changed = extract(&SERVICE.replace(from, to));
            assert_ne!(
                sym(&changed, CHARGE).contract_hash,
                charge.contract_hash,
                "{from} -> {to}"
            );
            assert_eq!(
                sym(&changed, CHARGE).body_hash,
                charge.body_hash,
                "{from} -> {to}"
            );
        }

        // A constructor signature is part of the class contract; its body is not.
        let ctor = extract(&SERVICE.replace(
            "public OrderService(Gateway g)",
            "public OrderService(Gateway g, Store s)",
        ));
        assert_ne!(
            sym(&ctor, CLASS).contract_hash,
            sym(&base, CLASS).contract_hash
        );
        let ctor_body =
            extract(&SERVICE.replace("{ this.gateway = g; }", "{ this.gateway = g; init(); }"));
        assert_eq!(
            sym(&ctor_body, CLASS).contract_hash,
            sym(&base, CLASS).contract_hash
        );
        assert_ne!(
            sym(&ctor_body, CLASS).body_hash,
            sym(&base, CLASS).body_hash
        );

        // `default` distinguishes an interface method with a body.
        let cb = "java:com.shop.OrderService.Cb#run()";
        let abstracted = extract(&SERVICE.replace("default void run() {}", "void run();"));
        assert_ne!(
            sym(&abstracted, cb).contract_hash,
            sym(&base, cb).contract_hash
        );

        // A rename keeps both hashes.
        let renamed = extract(&SERVICE.replace("public String name()", "public String label()"));
        let (old, new) = (
            sym(&base, "java:com.shop.OrderService#name()"),
            sym(&renamed, "java:com.shop.OrderService#label()"),
        );
        assert_eq!(
            (&old.contract_hash, &old.body_hash),
            (&new.contract_hash, &new.body_hash)
        );

        // A field's type is its contract, its initializer its body.
        let field = "java:com.shop.OrderService#cache";
        let init = extract(&SERVICE.replace("new HashMap<>()", "new TreeMap<>()"));
        assert_eq!(
            sym(&init, field).contract_hash,
            sym(&base, field).contract_hash
        );
        assert_ne!(sym(&init, field).body_hash, sym(&base, field).body_hash);
    }
}
