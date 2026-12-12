use crate::facts::Symbol;
use concord_core::{SymbolKey, SymbolKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A symbol together with the file that declares it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedSymbol {
    pub sym: Symbol,
    /// Repository-relative path.
    pub file: String,
}

/// Lookup tables over all symbols of one snapshot.
#[derive(Debug, Clone, Default)]
pub struct SymbolIndex {
    symbols: BTreeMap<SymbolKey, IndexedSymbol>,
    by_fqn: BTreeMap<String, Vec<SymbolKey>>,
    by_name: BTreeMap<String, Vec<SymbolKey>>,
    children: BTreeMap<SymbolKey, Vec<SymbolKey>>,
    supers: BTreeMap<SymbolKey, Vec<(SymbolKey, f64)>>,
}

impl SymbolIndex {
    /// Adds a symbol. A key declared twice (the same dependency in two build
    /// files) is merged: either declaration changing changes the hash.
    pub fn insert(&mut self, sym: Symbol, file: &str) {
        if let Some(cur) = self.symbols.get_mut(&sym.key) {
            cur.sym.contract_hash = crate::hash(&[&cur.sym.contract_hash, &sym.contract_hash]);
            cur.sym.body_hash = crate::hash(&[&cur.sym.body_hash, &sym.body_hash]);
        } else {
            self.by_fqn
                .entry(sym.fqn.clone())
                .or_default()
                .push(sym.key.clone());
            self.by_name
                .entry(sym.name.clone())
                .or_default()
                .push(sym.key.clone());
            self.symbols.insert(
                sym.key.clone(),
                IndexedSymbol {
                    sym: sym.clone(),
                    file: file.to_string(),
                },
            );
        }
        if let Some(c) = &sym.container {
            let kids = self.children.entry(c.clone()).or_default();
            if !kids.contains(&sym.key) {
                kids.push(sym.key);
            }
        }
    }

    /// Restores the containment recorded when the snapshot was assembled. A
    /// key declared in two files is a child of both; re-inserting symbols
    /// one by one would keep only the first container.
    pub(crate) fn set_children(&mut self, children: BTreeMap<SymbolKey, Vec<SymbolKey>>) {
        self.children = children;
    }

    /// Containment: every file or class with its direct children.
    pub fn all_children(&self) -> &BTreeMap<SymbolKey, Vec<SymbolKey>> {
        &self.children
    }

    /// Records the resolved supertypes of a class.
    pub fn set_supers(&mut self, supers: BTreeMap<SymbolKey, Vec<(SymbolKey, f64)>>) {
        self.supers = supers;
    }

    pub fn get(&self, key: &str) -> Option<&IndexedSymbol> {
        self.symbols.get(key)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.symbols.contains_key(key)
    }

    /// All symbols ordered by key.
    pub fn iter(&self) -> impl Iterator<Item = &IndexedSymbol> {
        self.symbols.values()
    }

    pub fn len(&self) -> usize {
        self.symbols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    /// Symbols with exactly this fully qualified name (all overloads).
    pub fn by_fqn(&self, fqn: &str) -> &[SymbolKey] {
        self.by_fqn.get(fqn).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Symbols with this simple name.
    pub fn by_name(&self, name: &str) -> &[SymbolKey] {
        self.by_name.get(name).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Direct children of a file or class.
    pub fn children(&self, key: &str) -> &[SymbolKey] {
        self.children.get(key).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Resolved supertypes of a class with their confidence.
    pub fn supers(&self, key: &str) -> &[(SymbolKey, f64)] {
        self.supers.get(key).map(Vec::as_slice).unwrap_or(&[])
    }

    pub(crate) fn all_supers(&self) -> &BTreeMap<SymbolKey, Vec<(SymbolKey, f64)>> {
        &self.supers
    }

    /// Everything nested inside `key`, at any depth, sorted.
    pub fn descendants(&self, key: &str) -> Vec<SymbolKey> {
        let mut out = BTreeSet::new();
        let mut stack: Vec<&str> = vec![key];
        while let Some(k) = stack.pop() {
            for c in self.children(k) {
                if out.insert(c.clone()) {
                    stack.push(c);
                }
            }
        }
        out.into_iter().collect()
    }

    /// The nearest enclosing class of a symbol, or the symbol itself when it
    /// is a class.
    pub fn enclosing_class(&self, key: &str) -> Option<&IndexedSymbol> {
        let mut cur = self.get(key)?;
        loop {
            if cur.sym.kind == SymbolKind::Class {
                return Some(cur);
            }
            cur = self.get(cur.sym.container.as_deref()?)?;
        }
    }

    /// Resolves a declared pattern to symbol keys, sorted and unique.
    ///
    /// Accepted forms: an exact key; `file:<path>` or a bare path; a fully
    /// qualified or suffix name with or without a language prefix
    /// (`OrderService#charge`, `com.shop.OrderService`), which matches every
    /// overload; a name with a parameter list, which matches that overload;
    /// `Type#*` or `Type.*`, which matches the members of a type.
    pub fn resolve_pattern(&self, pattern: &str) -> Vec<SymbolKey> {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return Vec::new();
        }
        if self.contains(pattern) {
            return vec![pattern.to_string()];
        }
        let as_file = format!("file:{}", pattern.replace('\\', "/"));
        if self.contains(&as_file) {
            return vec![as_file];
        }
        // An optional `lang:` prefix restricts the match to that language.
        let (lang, rest) = match pattern.split_once(':') {
            Some((l, r)) if !l.is_empty() && l.chars().all(|c| c.is_ascii_lowercase()) => {
                (Some(l), r)
            }
            _ => (None, pattern),
        };
        let in_lang =
            |k: &SymbolKey| lang.is_none_or(|l| k.starts_with(l) && k[l.len()..].starts_with(':'));

        let mut out = BTreeSet::new();
        if let Some(container) = rest.strip_suffix("#*").or_else(|| rest.strip_suffix(".*")) {
            for k in self.match_fqn(container) {
                if in_lang(&k) {
                    out.extend(self.descendants(&k));
                }
            }
        } else if let Some(open) = rest.find('(') {
            let (name, params) = rest.split_at(open);
            let params: String = params.chars().filter(|c| !c.is_whitespace()).collect();
            for k in self.match_fqn(name) {
                if in_lang(&k) && k.ends_with(&params) {
                    out.insert(k);
                }
            }
        } else {
            out.extend(self.match_fqn(rest).into_iter().filter(in_lang));
        }
        out.into_iter().collect()
    }

    /// Keys whose fqn equals `name` or ends with `.name`.
    fn match_fqn(&self, name: &str) -> Vec<SymbolKey> {
        let exact = self.by_fqn(name);
        if !exact.is_empty() {
            return exact.to_vec();
        }
        let suffix = format!(".{name}");
        self.by_fqn
            .iter()
            .filter(|(f, _)| f.ends_with(&suffix))
            .flat_map(|(_, ks)| ks.iter().cloned())
            .collect()
    }
}
