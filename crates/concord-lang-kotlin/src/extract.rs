use concord_core::SymbolKind;
use concord_graph::{FileFacts, Import, RawRef, Receiver, RefKind, Symbol, hash};
use std::collections::BTreeMap;
use tree_sitter::{Node, Parser};

/// Declarations that become symbols of their own; their tokens are excluded
/// from the enclosing class's body hash.
const MEMBER_KINDS: [&str; 5] = [
    "function_declaration",
    "class_declaration",
    "object_declaration",
    "companion_object",
    "property_declaration",
];

/// Declared types of names in scope: constructor parameters, properties,
/// function parameters and locals.
type Scope = BTreeMap<String, String>;

/// Appends `;` before a `}` that closes a block on the same line as code.
///
/// The grammar needs a statement terminator before `}`; without one a
/// one-line body such as `interface A { fun f(): String }` becomes an ERROR
/// node that swallows the rest of the file. Line numbers are unchanged, and
/// `;` tokens are dropped from hashes, so the pass never affects a hash.
fn normalize(text: &str) -> String {
    #[derive(PartialEq)]
    enum State {
        Code,
        LineComment,
        BlockComment,
        Str,
        RawStr,
        Char,
    }
    let mut out = String::with_capacity(text.len() + 64);
    let mut state = State::Code;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match state {
            State::Code => match c {
                '/' if chars.peek() == Some(&'/') => state = State::LineComment,
                '/' if chars.peek() == Some(&'*') => state = State::BlockComment,
                '"' => {
                    if out.ends_with("\"\"") {
                        state = State::RawStr;
                    } else {
                        state = State::Str;
                    }
                }
                '\'' => state = State::Char,
                '}' => {
                    let line = out.rsplit('\n').next().unwrap_or("");
                    if line
                        .trim_end()
                        .chars()
                        .last()
                        .is_some_and(|p| !matches!(p, '{' | ';'))
                    {
                        out.push(';');
                    }
                }
                _ => {}
            },
            State::LineComment => {
                if c == '\n' {
                    state = State::Code;
                }
            }
            State::BlockComment => {
                if c == '*' && chars.peek() == Some(&'/') {
                    out.push(c);
                    out.push(chars.next().unwrap_or('/'));
                    state = State::Code;
                    continue;
                }
            }
            State::Str | State::Char => {
                if c == '\\' {
                    out.push(c);
                    if let Some(n) = chars.next() {
                        out.push(n);
                    }
                    continue;
                }
                let close = if state == State::Str { '"' } else { '\'' };
                if c == close || c == '\n' {
                    state = State::Code;
                }
            }
            State::RawStr => {
                if c == '"' && out.ends_with("\"\"") {
                    state = State::Code;
                }
            }
        }
        out.push(c);
    }
    out
}

fn named(n: Node) -> Vec<Node> {
    let mut c = n.walk();
    n.named_children(&mut c).collect()
}

fn child_of_kind<'t>(n: Node<'t>, kinds: &[&str]) -> Option<Node<'t>> {
    named(n).into_iter().find(|c| kinds.contains(&c.kind()))
}

struct Cx<'a> {
    src: &'a str,
    package: String,
    facts: FileFacts,
}

/// Where a declaration sits: the package, or a class.
struct Parent<'a> {
    fqn: &'a str,
    class_key: Option<&'a str>,
}

impl<'a> Cx<'a> {
    fn text(&self, n: Node) -> &'a str {
        &self.src[n.byte_range()]
    }

    /// Leaf tokens of `n` that start before `stop`, joined by spaces.
    /// Comments, `;`, the node `skip_id` and subtrees of `skip_kinds` are left
    /// out, which makes the result insensitive to formatting.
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
                let t = self.text(cur);
                if t != ";" && !t.is_empty() {
                    out.push_str(t);
                    out.push(' ');
                }
                continue;
            }
            let mut c = cur.walk();
            let kids: Vec<Node> = cur.children(&mut c).collect();
            stack.extend(kids.into_iter().rev());
        }
        out
    }

    /// Type name for keys and lookups: generics and nullability erased.
    fn type_name(&self, n: Node) -> String {
        match n.kind() {
            "user_type" => {
                let ids: Vec<&str> = named(n)
                    .into_iter()
                    .filter(|c| c.kind() == "identifier")
                    .map(|c| self.text(c))
                    .collect();
                ids.join(".")
            }
            "nullable_type" | "parenthesized_type" | "type_projection" => named(n)
                .first()
                .map(|c| self.type_name(*c))
                .unwrap_or_default(),
            "function_type" => "Function".to_string(),
            _ => self
                .text(n)
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect(),
        }
    }

    fn is_type(kind: &str) -> bool {
        matches!(
            kind,
            "user_type" | "nullable_type" | "function_type" | "parenthesized_type" | "dynamic_type"
        )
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

    fn line(n: Node) -> usize {
        n.start_position().row + 1
    }

    fn is_test(&self, n: Node) -> bool {
        child_of_kind(n, &["modifiers"]).is_some_and(|m| {
            named(m).into_iter().any(|a| {
                a.kind() == "annotation" && self.text(a).trim_start_matches('@').contains("Test")
            })
        })
    }

    fn decl(&mut self, n: Node, parent: &Parent, scope: &Scope) {
        match n.kind() {
            "class_declaration" | "object_declaration" | "companion_object" => {
                self.class(n, parent)
            }
            "function_declaration" => self.function(n, parent, scope),
            "property_declaration" => {
                self.property(n, parent, scope);
            }
            _ => {}
        }
    }

    fn class(&mut self, n: Node, parent: &Parent) {
        let name_node = n.child_by_field_name("name");
        let name = name_node.map_or("Companion", |x| self.text(x));
        let fqn = if parent.fqn.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", parent.fqn)
        };
        let key = format!("kotlin:{fqn}");
        let body = child_of_kind(n, &["class_body", "enum_class_body"]);
        let header_end = body.map_or(n.end_byte(), |b| b.start_byte());
        let mut scope = Scope::new();
        // Types of the primary constructor parameters, in order.
        let mut components: Vec<String> = Vec::new();

        // Primary constructor: parameter types, defaults and scope.
        let mut arity = None;
        if let Some(params) = child_of_kind(n, &["primary_constructor"])
            .and_then(|p| child_of_kind(p, &["class_parameters"]))
        {
            let (mut min, mut max) = (0, 0);
            for p in named(params)
                .into_iter()
                .filter(|p| p.kind() == "class_parameter")
            {
                let parts = named(p);
                let Some(id) = parts.iter().position(|c| c.kind() == "identifier") else {
                    continue;
                };
                if let Some(ty) = parts.get(id + 1).filter(|t| Self::is_type(t.kind())) {
                    self.bind(&mut scope, self.text(parts[id]), *ty);
                    self.types(*ty, &key);
                    components.push(self.tokens(*ty, usize::MAX, None, &[]));
                }
                max += 1;
                match parts.get(id + 2) {
                    Some(default) => self.exprs(*default, &key, &mut scope.clone()),
                    None => min += 1,
                }
            }
            arity = Some((min, max));
        }
        for spec in child_of_kind(n, &["delegation_specifiers"])
            .map(named)
            .unwrap_or_default()
        {
            for part in named(spec) {
                match part.kind() {
                    "user_type" => self.push_ref(
                        &key,
                        self.type_name(part),
                        Receiver::None,
                        RefKind::Super,
                        None,
                    ),
                    "constructor_invocation" => {
                        for c in named(part) {
                            if c.kind() == "user_type" {
                                self.push_ref(
                                    &key,
                                    self.type_name(c),
                                    Receiver::None,
                                    RefKind::Super,
                                    None,
                                );
                            } else {
                                self.exprs(c, &key, &mut scope.clone());
                            }
                        }
                    }
                    _ => self.exprs(part, &key, &mut scope.clone()),
                }
            }
        }

        self.facts.symbols.push(Symbol {
            key: key.clone(),
            kind: SymbolKind::Class,
            fqn: fqn.clone(),
            name: name.to_string(),
            container: parent.class_key.map(str::to_string),
            contract_hash: hash(&[&self.tokens(n, header_end, name_node.map(|x| x.id()), &[])]),
            body_hash: hash(&[&body
                .map(|b| self.tokens(b, usize::MAX, None, &MEMBER_KINDS))
                .unwrap_or_default()]),
            arity,
            is_test: false,
            line: Self::line(n),
        });

        // A data class has one `componentN()` per constructor property, used
        // by destructuring. Its contract is the property type at that
        // position, so reordering the properties changes it.
        let is_data = child_of_kind(n, &["modifiers"]).is_some_and(|m| {
            named(m)
                .into_iter()
                .any(|c| c.kind() == "class_modifier" && self.text(c) == "data")
        });
        if is_data {
            for (i, ty) in components.iter().enumerate() {
                let name = format!("component{}", i + 1);
                self.facts.symbols.push(Symbol {
                    key: format!("kotlin:{fqn}#{name}()"),
                    kind: SymbolKind::Function,
                    fqn: format!("{fqn}#{name}"),
                    name,
                    container: Some(key.clone()),
                    contract_hash: hash(&[ty]),
                    body_hash: String::new(),
                    arity: Some((0, 0)),
                    is_test: false,
                    line: Self::line(n),
                });
            }
        }

        let Some(body) = body else { return };
        let members = named(body);
        // Properties first, so member functions see their types whatever the
        // declaration order.
        for m in members
            .iter()
            .filter(|m| m.kind() == "property_declaration")
        {
            self.bind_declared(*m, &mut scope);
            if let Some((name, Some(ty))) = self.property_type(*m) {
                scope.insert(name, ty);
            }
        }
        let me = Parent {
            fqn: &fqn,
            class_key: Some(&key),
        };
        for m in members {
            if MEMBER_KINDS.contains(&m.kind()) {
                self.decl(m, &me, &scope);
            } else {
                // Initializer blocks, secondary constructors, enum entries.
                self.exprs(m, &key, &mut scope.clone());
            }
        }
    }

    /// Name and type of a property: the declared type, or the class of a
    /// constructor call used as initializer.
    /// Element type of a property declared with an explicit type.
    fn bind_declared(&self, n: Node, scope: &mut Scope) {
        let decl = child_of_kind(n, &["variable_declaration"]);
        if let Some([name, ty, ..]) = decl.map(named).as_deref() {
            self.bind(scope, self.text(*name), *ty);
        }
    }

    fn property_type(&self, n: Node) -> Option<(String, Option<String>)> {
        let parts = named(n);
        let decl = parts.iter().find(|c| c.kind() == "variable_declaration")?;
        let inner = named(*decl);
        let name = self.text(*inner.first()?).to_string();
        if let Some(ty) = inner.get(1) {
            return Some((name, Some(self.type_name(*ty))));
        }
        let inferred = parts
            .iter()
            .find(|c| c.kind() == "call_expression")
            .and_then(|call| {
                let callee = named(*call).into_iter().next()?;
                let t = self.text(callee);
                (callee.kind() == "identifier" && t.starts_with(char::is_uppercase))
                    .then(|| t.to_string())
            });
        Some((name, inferred))
    }

    fn function(&mut self, n: Node, parent: &Parent, scope: &Scope) {
        let Some(name_node) = n.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_node);
        let body = child_of_kind(n, &["function_body"]);
        let header_end = body.map_or(n.end_byte(), |b| b.start_byte());
        let mut scope = scope.clone();
        let mut key_params: Vec<String> = Vec::new();
        let mut header_types: Vec<Node> = Vec::new();
        let mut defaults: Vec<Node> = Vec::new();
        let (mut min, mut max) = (0usize, 0usize);

        for c in named(n) {
            if c.start_byte() >= header_end {
                break;
            }
            match c.kind() {
                k if Self::is_type(k) => {
                    // A type before the name is an extension receiver.
                    if c.start_byte() < name_node.start_byte() {
                        key_params.push(format!("{}.", self.type_name(c)));
                    }
                    header_types.push(c);
                }
                "function_value_parameters" => {
                    let mut vararg = false;
                    let mut last_has_default = true;
                    for p in named(c) {
                        match p.kind() {
                            "parameter_modifiers" => vararg = self.text(p).contains("vararg"),
                            "parameter" => {
                                let parts = named(p);
                                let (Some(id), Some(ty)) = (parts.first(), parts.get(1)) else {
                                    continue;
                                };
                                self.bind(&mut scope, self.text(*id), *ty);
                                key_params.push(self.type_name(*ty));
                                header_types.push(*ty);
                                if vararg {
                                    max = usize::MAX;
                                } else {
                                    min += 1;
                                    max = max.saturating_add(1);
                                }
                                last_has_default = vararg;
                                vararg = false;
                            }
                            _ => {
                                // An expression after a parameter is its default.
                                if !last_has_default {
                                    min -= 1;
                                    last_has_default = true;
                                }
                                defaults.push(p);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let (fqn, container) = match parent.class_key {
            Some(class) => (format!("{}#{name}", parent.fqn), Some(class.to_string())),
            None if self.package.is_empty() => (name.to_string(), None),
            None => (format!("{}.{name}", self.package), None),
        };
        let key = format!("kotlin:{fqn}({})", key_params.join(","));
        self.facts.symbols.push(Symbol {
            key: key.clone(),
            kind: SymbolKind::Function,
            fqn,
            name: name.to_string(),
            container,
            contract_hash: hash(&[&self.tokens(n, header_end, Some(name_node.id()), &[])]),
            body_hash: hash(&[&body
                .map(|b| self.tokens(b, usize::MAX, None, &[]))
                .unwrap_or_default()]),
            arity: Some((min, max)),
            is_test: self.is_test(n),
            line: Self::line(n),
        });
        for t in header_types {
            self.types(t, &key);
        }
        for d in defaults {
            self.exprs(d, &key, &mut scope.clone());
        }
        if let Some(b) = body {
            self.exprs(b, &key, &mut scope);
        }
    }

    fn property(&mut self, n: Node, parent: &Parent, scope: &Scope) {
        let Some(decl) = child_of_kind(n, &["variable_declaration"]) else {
            // Destructuring declaration: no symbol, but its initializer counts.
            if let Some(owner) = parent.class_key {
                self.exprs(n, owner, &mut scope.clone());
            }
            return;
        };
        let Some(name_node) = named(decl).into_iter().next() else {
            return;
        };
        let name = self.text(name_node);
        let (fqn, container) = match parent.class_key {
            Some(class) => (format!("{}#{name}", parent.fqn), Some(class.to_string())),
            None if self.package.is_empty() => (name.to_string(), None),
            None => (format!("{}.{name}", self.package), None),
        };
        let key = format!("kotlin:{fqn}");
        self.facts.symbols.push(Symbol {
            key: key.clone(),
            kind: SymbolKind::Property,
            fqn,
            name: name.to_string(),
            container,
            contract_hash: hash(&[&self.tokens(n, decl.end_byte(), Some(name_node.id()), &[])]),
            body_hash: hash(&[&self.tokens(n, usize::MAX, Some(name_node.id()), &[])]),
            arity: None,
            is_test: false,
            line: Self::line(n),
        });
        let mut scope = scope.clone();
        for c in named(n) {
            if c.kind() != "modifiers" {
                self.exprs(c, &key, &mut scope);
            }
        }
    }

    /// Records a type reference for every named type inside `n`.
    fn types(&mut self, n: Node, from: &str) {
        if n.kind() == "user_type" {
            self.push_ref(from, self.type_name(n), Receiver::None, RefKind::Type, None);
        }
        for c in named(n) {
            if c.kind() != "identifier" {
                self.types(c, from);
            }
        }
    }

    /// Walks an expression or statement subtree, recording calls and type
    /// references made by `from` and tracking the types of locals.
    fn exprs(&mut self, n: Node, from: &str, scope: &mut Scope) {
        match n.kind() {
            "user_type" => return self.types(n, from),
            "call_expression" => {
                self.call(n, from, scope);
                self.lambda_destructuring(n, from, scope);
            }
            "for_statement" => self.loop_destructuring(n, from, scope),
            "property_declaration" => {
                if let Some((name, Some(ty))) = self.property_type(n) {
                    scope.insert(name, ty);
                }
                self.bind_declared(n, scope);
                self.destructuring(n, from, scope);
            }
            "parameter" | "class_parameter" => {
                let parts = named(n);
                if let (Some(id), Some(ty)) = (parts.first(), parts.get(1)) {
                    self.bind(scope, self.text(*id), *ty);
                }
            }
            _ => {}
        }
        for c in named(n) {
            self.exprs(c, from, scope);
        }
    }

    /// The single type argument of a type: `Money` for `List<Money>`.
    fn element_type(&self, ty: Node) -> Option<String> {
        match ty.kind() {
            "nullable_type" | "parenthesized_type" => {
                named(ty).first().and_then(|c| self.element_type(*c))
            }
            "user_type" => {
                let args = child_of_kind(ty, &["type_arguments"])?;
                match named(args).as_slice() {
                    [only] => Some(self.type_name(*only)).filter(|t| !t.is_empty() && t != "*"),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Records the type of a name and, under `name[]`, of its elements.
    fn bind(&self, scope: &mut Scope, name: &str, ty: Node) {
        scope.insert(name.to_string(), self.type_name(ty));
        if let Some(element) = self.element_type(ty) {
            scope.insert(format!("{name}[]"), element);
        }
    }

    /// Destructuring calls `component1()`, `component2()`... on the value.
    /// With a known type the calls are typed; otherwise they are resolved by
    /// name, like any call on an unknown receiver.
    fn components(&mut self, vars: Node, ty: Option<String>, from: &str) {
        let receiver = ty.map_or(Receiver::Unknown, Receiver::Typed);
        for i in 1..=named(vars).len() {
            self.push_ref(
                from,
                format!("component{i}"),
                receiver.clone(),
                RefKind::Call,
                Some(0),
            );
        }
    }

    /// `val (a, b) = x`: the type of `x` is a typed name in scope or a
    /// constructor call.
    fn destructuring(&mut self, n: Node, from: &str, scope: &Scope) {
        let parts = named(n);
        let Some(vars) = parts
            .iter()
            .find(|c| c.kind() == "multi_variable_declaration")
        else {
            return;
        };
        let Some(init) = parts.last().filter(|i| i.id() != vars.id()) else {
            return;
        };
        let ty = match init.kind() {
            "identifier" => scope.get(self.text(*init)).cloned(),
            "call_expression" => named(*init).first().and_then(|callee| {
                let t = self.text(*callee);
                (callee.kind() == "identifier" && t.starts_with(char::is_uppercase))
                    .then(|| t.to_string())
            }),
            _ => None,
        };
        self.components(*vars, ty, from);
    }

    /// `for ((a, b) in xs)`: the element type of `xs`.
    fn loop_destructuring(&mut self, n: Node, from: &str, scope: &Scope) {
        let parts = named(n);
        let Some(pos) = parts
            .iter()
            .position(|c| c.kind() == "multi_variable_declaration")
        else {
            return;
        };
        let ty = parts
            .get(pos + 1)
            .filter(|x| x.kind() == "identifier")
            .and_then(|x| scope.get(&format!("{}[]", self.text(*x))).cloned());
        self.components(parts[pos], ty, from);
    }

    /// `xs.forEach { (a, b) -> }`: the element type of `xs`.
    fn lambda_destructuring(&mut self, call: Node, from: &str, scope: &Scope) {
        let parts = named(call);
        let Some(callee) = parts.first() else { return };
        let receiver = (callee.kind() == "navigation_expression")
            .then(|| named(*callee).into_iter().next())
            .flatten()
            .filter(|x| x.kind() == "identifier")
            .and_then(|x| scope.get(&format!("{}[]", self.text(x))).cloned());
        for p in &parts[1..] {
            let lambda = match p.kind() {
                "annotated_lambda" => child_of_kind(*p, &["lambda_literal"]),
                "lambda_literal" => Some(*p),
                _ => None,
            };
            let vars = lambda
                .and_then(|l| child_of_kind(l, &["lambda_parameters"]))
                .and_then(|ps| child_of_kind(ps, &["multi_variable_declaration"]));
            if let Some(vars) = vars {
                self.components(vars, receiver.clone(), from);
            }
        }
    }

    fn call(&mut self, n: Node, from: &str, scope: &Scope) {
        let parts = named(n);
        let Some(callee) = parts.first().copied() else {
            return;
        };
        let mut arity = 0;
        for p in &parts[1..] {
            match p.kind() {
                "value_arguments" => {
                    arity += named(*p)
                        .iter()
                        .filter(|a| a.kind() == "value_argument")
                        .count()
                }
                "annotated_lambda" | "lambda_literal" => arity += 1,
                _ => {}
            }
        }
        let (name, receiver) = match callee.kind() {
            "identifier" => (self.text(callee).to_string(), Receiver::None),
            "navigation_expression" => {
                let nav = named(callee);
                let (Some(target), Some(member)) = (nav.first().copied(), nav.last().copied())
                else {
                    return;
                };
                let receiver = match target.kind() {
                    "this_expression" | "super_expression" => Receiver::None,
                    "identifier" => {
                        let t = self.text(target);
                        match scope.get(t) {
                            Some(ty) => Receiver::Typed(ty.clone()),
                            None if t.starts_with(char::is_uppercase) => {
                                Receiver::Static(t.to_string())
                            }
                            None => Receiver::Unknown,
                        }
                    }
                    // `Outer.Inner.f()` or `com.shop.Helper.f()`.
                    "navigation_expression" => {
                        let t: String = self
                            .text(target)
                            .chars()
                            .filter(|c| !c.is_whitespace())
                            .collect();
                        let dotted = t.split('.').all(|s| {
                            !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_')
                        });
                        let typeish = t
                            .rsplit('.')
                            .next()
                            .is_some_and(|s| s.starts_with(char::is_uppercase));
                        if dotted && typeish {
                            Receiver::Static(t)
                        } else {
                            Receiver::Unknown
                        }
                    }
                    _ => Receiver::Unknown,
                };
                (self.text(member).to_string(), receiver)
            }
            // `foo()()` and similar: the inner call is recorded on recursion.
            _ => return,
        };
        self.push_ref(from, name, receiver, RefKind::Call, Some(arity));
    }
}

/// Extracts symbols, hashes and raw references from Kotlin source.
pub fn extract(text: &str) -> FileFacts {
    let src = normalize(text);
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_kotlin_ng::LANGUAGE.into())
        .expect("grammar matches the pinned tree-sitter");
    let Some(tree) = parser.parse(&src, None) else {
        return FileFacts::default();
    };
    let mut cx = Cx {
        src: &src,
        package: String::new(),
        facts: FileFacts::default(),
    };
    let dotted = |cx: &Cx, q: Node| -> String {
        named(q)
            .into_iter()
            .map(|i| cx.text(i))
            .collect::<Vec<_>>()
            .join(".")
    };

    let top = named(tree.root_node());
    for n in &top {
        match n.kind() {
            "package_header" => {
                if let Some(q) = child_of_kind(*n, &["qualified_identifier"]) {
                    cx.package = dotted(&cx, q);
                }
            }
            "import" => {
                let parts = named(*n);
                let Some(q) = parts.first().filter(|q| q.kind() == "qualified_identifier") else {
                    continue;
                };
                let alias = parts
                    .get(1)
                    .filter(|a| a.kind() == "identifier")
                    .map(|a| cx.text(*a).to_string());
                let wildcard = cx.text(*n).trim_end().ends_with('*');
                let path = dotted(&cx, *q);
                cx.facts.imports.push(Import {
                    path,
                    wildcard,
                    alias,
                });
            }
            _ => {}
        }
    }
    cx.facts.package = cx.package.clone();
    let package = cx.package.clone();
    let root = Parent {
        fqn: &package,
        class_key: None,
    };
    for n in top {
        cx.decl(n, &root, &Scope::new());
    }
    cx.facts
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVICE: &str = r#"
package com.shop

import com.shop.pay.Gateway
import com.shop.util.*
import org.x.Foo as Bar

@Service
open class OrderService(private val gateway: Gateway, val store: Store = Store()) : Base(gateway), Auditable {
    private val cache: Cache = Cache()
    val helper = Helper()

    @Transactional
    suspend fun charge(amount: Money, token: CardToken = CardToken.none(), vararg tags: String): Receipt {
        val r = gateway.authorize(amount)
        audit("x")
        val s: Store = store
        s.save(r)
        Helper.log(r)
        helper.log(r)
        unknown.thing(1, 2)
        list.map { it.go() }
        return Receipt(r)
    }

    override fun name() = "n"

    companion object {
        fun create(): OrderService = OrderService(Gateway())
    }
}

data class Money(val cents: Long, val currency: String = "EUR")
interface Auditable { fun name(): String }
object Helper { fun log(x: Any) {} }
fun String.shout(times: Int = 1): String = this.uppercase()
fun topLevel(a: Int) { println(a) }
class OrderServiceTest { @Test fun charges() { OrderService(g).name() } }
"#;

    fn sym<'a>(f: &'a FileFacts, key: &str) -> &'a Symbol {
        f.symbols.iter().find(|s| s.key == key).unwrap_or_else(|| {
            panic!(
                "no symbol {key}; have {:#?}",
                f.symbols.iter().map(|s| &s.key).collect::<Vec<_>>()
            )
        })
    }

    fn calls<'a>(f: &'a FileFacts, from: &str) -> Vec<(&'a str, &'a Receiver, Option<usize>)> {
        f.refs
            .iter()
            .filter(|r| r.from == from && r.kind == RefKind::Call)
            .map(|r| (r.name.as_str(), &r.receiver, r.arity))
            .collect()
    }

    const CHARGE: &str = "kotlin:com.shop.OrderService#charge(Money,CardToken,String)";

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
                    path: "com.shop.util".into(),
                    wildcard: true,
                    alias: None
                },
                Import {
                    path: "org.x.Foo".into(),
                    wildcard: false,
                    alias: Some("Bar".into())
                },
            ]
        );
        let keys: Vec<&str> = f.symbols.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "kotlin:com.shop.OrderService",
                "kotlin:com.shop.OrderService#cache",
                "kotlin:com.shop.OrderService#helper",
                CHARGE,
                "kotlin:com.shop.OrderService#name()",
                "kotlin:com.shop.OrderService.Companion",
                "kotlin:com.shop.OrderService.Companion#create()",
                "kotlin:com.shop.Money",
                "kotlin:com.shop.Money#component1()",
                "kotlin:com.shop.Money#component2()",
                "kotlin:com.shop.Auditable",
                "kotlin:com.shop.Auditable#name()",
                "kotlin:com.shop.Helper",
                "kotlin:com.shop.Helper#log(Any)",
                "kotlin:com.shop.shout(String.,Int)",
                "kotlin:com.shop.topLevel(Int)",
                "kotlin:com.shop.OrderServiceTest",
                "kotlin:com.shop.OrderServiceTest#charges()",
            ]
        );
        let charge = sym(&f, CHARGE);
        assert_eq!(
            (charge.fqn.as_str(), charge.name.as_str()),
            ("com.shop.OrderService#charge", "charge")
        );
        assert_eq!(
            charge.container.as_deref(),
            Some("kotlin:com.shop.OrderService")
        );
        // One required parameter, one default, one vararg.
        assert_eq!(charge.arity, Some((1, usize::MAX)));
        assert_eq!(
            sym(&f, "kotlin:com.shop.shout(String.,Int)").arity,
            Some((0, 1))
        );
        assert_eq!(sym(&f, "kotlin:com.shop.OrderService").arity, Some((1, 2)));
        assert_eq!(sym(&f, "kotlin:com.shop.Money").arity, Some((1, 2)));
        assert_eq!(sym(&f, "kotlin:com.shop.Helper").arity, None);
        assert!(sym(&f, "kotlin:com.shop.OrderServiceTest#charges()").is_test);
        assert!(!charge.is_test);
        // The declaration starts at its annotation.
        assert_eq!(charge.line, 13);
    }

    #[test]
    fn references() {
        let f = extract(SERVICE);
        let typed = |t: &str| Receiver::Typed(t.into());
        assert_eq!(
            calls(&f, CHARGE),
            [
                // The default value of `token` is evaluated by the function.
                ("none", &Receiver::Static("CardToken".into()), Some(0)),
                ("authorize", &typed("Gateway"), Some(1)),
                ("audit", &Receiver::None, Some(1)),
                ("save", &typed("Store"), Some(1)),
                ("log", &Receiver::Static("Helper".into()), Some(1)),
                ("log", &typed("Helper"), Some(1)),
                ("thing", &Receiver::Unknown, Some(2)),
                ("map", &Receiver::Unknown, Some(1)),
                ("go", &Receiver::Unknown, Some(0)),
                ("Receipt", &Receiver::None, Some(1)),
            ]
        );
        let supers: Vec<&str> = f
            .refs
            .iter()
            .filter(|r| r.kind == RefKind::Super)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(supers, ["Base", "Auditable"]);
        let types: Vec<&str> = f
            .refs
            .iter()
            .filter(|r| r.from == CHARGE && r.kind == RefKind::Type)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(types, ["Money", "CardToken", "String", "Receipt", "Store"]);
        assert_eq!(
            calls(&f, "kotlin:com.shop.OrderServiceTest#charges()")[0],
            ("name", &Receiver::Unknown, Some(0))
        );
    }

    #[test]
    fn hashes_ignore_formatting_and_separate_contract_from_body() {
        let base = extract(SERVICE);
        let charge = sym(&base, CHARGE);

        // Reformatting and comments change nothing.
        let reformatted = SERVICE
            .replace(
                "suspend fun charge(amount: Money, token",
                "suspend fun charge(\n        amount: Money, // the amount\n        token",
            )
            .replace("audit(\"x\")", "audit( \"x\" )   /* why */")
            .replace(
                "interface Auditable { fun name(): String }",
                "interface Auditable {\n    fun name(): String\n}",
            );
        let r = extract(&reformatted);
        assert_eq!(sym(&r, CHARGE).contract_hash, charge.contract_hash);
        assert_eq!(sym(&r, CHARGE).body_hash, charge.body_hash);
        for key in [
            "kotlin:com.shop.Auditable",
            "kotlin:com.shop.Auditable#name()",
            "kotlin:com.shop.OrderService",
        ] {
            assert_eq!(
                sym(&r, key).contract_hash,
                sym(&base, key).contract_hash,
                "{key}"
            );
            assert_eq!(sym(&r, key).body_hash, sym(&base, key).body_hash, "{key}");
        }

        // A body edit changes only the body hash, and only of that function.
        let body = extract(&SERVICE.replace("audit(\"x\")", "audit(\"y\")"));
        assert_eq!(sym(&body, CHARGE).contract_hash, charge.contract_hash);
        assert_ne!(sym(&body, CHARGE).body_hash, charge.body_hash);
        let class = "kotlin:com.shop.OrderService";
        assert_eq!(
            sym(&body, class).contract_hash,
            sym(&base, class).contract_hash
        );
        assert_eq!(sym(&body, class).body_hash, sym(&base, class).body_hash);

        // `suspend`, the return type, a default value, visibility and
        // annotations are contract.
        for (from, to) in [
            ("suspend fun charge", "fun charge"),
            ("): Receipt {", "): Receipt? {"),
            ("CardToken.none()", "CardToken.empty()"),
            (
                "@Transactional\n    suspend",
                "@Transactional\n    internal suspend",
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

        // A rename keeps both hashes, so the diff can pair old and new.
        let renamed = extract(&SERVICE.replace("fun charge(", "fun bill("));
        let bill = sym(
            &renamed,
            "kotlin:com.shop.OrderService#bill(Money,CardToken,String)",
        );
        assert_eq!(
            (&bill.contract_hash, &bill.body_hash),
            (&charge.contract_hash, &charge.body_hash)
        );

        // Supertypes and constructor parameters are the class contract.
        let data = "kotlin:com.shop.Money";
        let wider = extract(&SERVICE.replace(
            "val currency: String = \"EUR\")",
            "val currency: String = \"EUR\", val scale: Int = 2)",
        ));
        assert_ne!(
            sym(&wider, data).contract_hash,
            sym(&base, data).contract_hash
        );
        let fewer = extract(&SERVICE.replace(": Base(gateway), Auditable {", ": Base(gateway) {"));
        assert_ne!(
            sym(&fewer, class).contract_hash,
            sym(&base, class).contract_hash
        );
    }

    #[test]
    fn one_line_bodies_do_not_lose_the_rest_of_the_file() {
        let f = extract(
            "package a\ninterface I { fun f(): String }\nobject O { fun g() {} }\nclass C { fun h() { val s = \"}\"; O.g() } }\nfun last() {}\n",
        );
        let keys: Vec<&str> = f.symbols.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "kotlin:a.I",
                "kotlin:a.I#f()",
                "kotlin:a.O",
                "kotlin:a.O#g()",
                "kotlin:a.C",
                "kotlin:a.C#h()",
                "kotlin:a.last()"
            ]
        );
        assert_eq!(
            calls(&f, "kotlin:a.C#h()"),
            [("g", &Receiver::Static("O".into()), Some(0))]
        );
    }

    #[test]
    fn data_class_components_and_destructuring() {
        let src = "package a\ndata class Pair(val left: Int, val right: String)\nclass Plain(val x: Int)\nfun use(p: Pair) {\n    val (l, r) = p\n    val (m, _) = Pair(1, \"s\")\n    val (u, v) = unknown()\n}\n";
        let f = extract(src);
        let keys: Vec<&str> = f.symbols.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "kotlin:a.Pair",
                "kotlin:a.Pair#component1()",
                "kotlin:a.Pair#component2()",
                "kotlin:a.Plain",
                "kotlin:a.use(Pair)"
            ]
        );
        let pair = Receiver::Typed("Pair".into());
        let components: Vec<_> = calls(&f, "kotlin:a.use(Pair)")
            .into_iter()
            .filter(|c| c.0.starts_with("component"))
            .collect();
        assert_eq!(
            components,
            [
                ("component1", &pair, Some(0)),
                ("component2", &pair, Some(0)),
                ("component1", &pair, Some(0)),
                ("component2", &pair, Some(0)),
                // The type of `unknown()` is not visible: resolved by name.
                ("component1", &Receiver::Unknown, Some(0)),
                ("component2", &Receiver::Unknown, Some(0))
            ]
        );
        // Reordering the properties changes what each component returns.
        let swapped = extract(&src.replace(
            "val left: Int, val right: String",
            "val right: String, val left: Int",
        ));
        assert_ne!(
            sym(&swapped, "kotlin:a.Pair#component1()").contract_hash,
            sym(&f, "kotlin:a.Pair#component1()").contract_hash
        );
    }

    #[test]
    fn destructuring_in_loops_and_lambdas() {
        let src = "package a\ndata class Money(val cents: Long, val cur: String)\nclass U(private val ps: List<Money>, val other: Repo) {\n    val kept: Set<Money> = emptySet()\n    fun f(qs: Array<Money>) {\n        for ((c, cur) in ps) { }\n        qs.forEach { (c, cur) -> c }\n        kept.map { (c, _) -> c }\n        for ((x, y) in other.all()) { }\n        other.all().forEach { (x, y) -> x }\n    }\n}\n";
        let f = extract(src);
        let money = Receiver::Typed("Money".into());
        let components: Vec<_> = calls(&f, "kotlin:a.U#f(Array)")
            .into_iter()
            .filter(|c| c.0.starts_with("component"))
            .collect();
        let typed = [
            ("component1", &money, Some(0)),
            ("component2", &money, Some(0)),
        ];
        let by_name = [
            ("component1", &Receiver::Unknown, Some(0)),
            ("component2", &Receiver::Unknown, Some(0)),
        ];
        let expected: Vec<_> = [typed, typed, typed, by_name, by_name].concat();
        assert_eq!(components, expected);
    }

    #[test]
    fn normalize_leaves_strings_and_comments_alone() {
        assert_eq!(normalize("a { b }"), "a { b ;}");
        assert_eq!(normalize("a {}\n}"), "a {}\n}");
        assert_eq!(
            normalize("x = \"}\" // }\n/* } */ y = '}'"),
            "x = \"}\" // }\n/* } */ y = '}'"
        );
        assert_eq!(normalize("s = \"\"\" } \"\"\" }"), "s = \"\"\" } \"\"\" ;}");
        assert_eq!(normalize("f { g(); }"), "f { g(); }");
    }
}
