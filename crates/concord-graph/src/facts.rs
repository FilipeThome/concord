use crate::index::SymbolIndex;
use concord_core::{ChangeKind, Edge, SymbolKey, SymbolKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;

/// Short stable name of a language adapter, also the symbol key prefix.
///
/// Built-in adapters borrow a literal; a language pack owns the name read
/// from the policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageId(pub Cow<'static, str>);

/// One file handed to an adapter.
pub struct SourceFile<'a> {
    pub path: &'a str,
    pub text: &'a str,
}

/// A named code element found in a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Symbol {
    pub key: SymbolKey,
    pub kind: SymbolKind,
    /// The key without language prefix and parameter list, for example
    /// `com.shop.OrderService#charge`.
    pub fqn: String,
    /// Simple name.
    pub name: String,
    /// Enclosing class, or `None` for top-level symbols (the file becomes the
    /// container when the snapshot is assembled).
    pub container: Option<SymbolKey>,
    /// Hash of what dependants rely on: normalized signature, visibility,
    /// annotations, supertypes. It excludes the symbol's own name so a rename
    /// keeps the hash.
    pub contract_hash: String,
    /// Hash of the implementation, whitespace-insensitive.
    pub body_hash: String,
    /// Accepted argument counts `(min, max)` for callables.
    pub arity: Option<(usize, usize)>,
    /// True for test code.
    pub is_test: bool,
    /// 1-based line of the declaration.
    pub line: usize,
}

/// What a reference names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    Call,
    Type,
    Super,
    /// Annotation-driven wiring such as Spring `@Autowired`.
    Annotation,
}

/// What a call is made on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Receiver {
    /// Unqualified, or on `this`.
    None,
    /// A type or object name: `Foo.bar()`.
    Static(String),
    /// A variable whose declared type is known.
    Typed(String),
    /// A value of unknown type.
    Unknown,
}

/// An unresolved reference from a symbol to a name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawRef {
    pub from: SymbolKey,
    /// Simple or dotted name.
    pub name: String,
    pub receiver: Receiver,
    pub kind: RefKind,
    /// Argument count of a call, when known.
    pub arity: Option<usize>,
}

/// One import statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Import {
    /// Dotted path without a trailing `.*`.
    pub path: String,
    pub wildcard: bool,
    pub alias: Option<String>,
}

/// Everything an adapter learns from one file. It depends only on the file's
/// content, never on its path, so it can be cached by blob id.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FileFacts {
    pub package: String,
    pub imports: Vec<Import>,
    pub symbols: Vec<Symbol>,
    pub refs: Vec<RawRef>,
}

/// Per-file context for reference resolution.
pub struct FileContext<'a> {
    pub path: &'a str,
    pub package: &'a str,
    pub imports: &'a [Import],
    pub is_test: bool,
}

/// Compares two versions of a surviving symbol by hash: a different contract
/// hash is a contract change, otherwise it is a body change.
pub fn classify(before: &Symbol, after: &Symbol) -> ChangeKind {
    if before.contract_hash != after.contract_hash {
        ChangeKind::Contract
    } else {
        ChangeKind::Body
    }
}

/// A language front end.
///
/// The design's trait takes only `refs` and `index` in `resolve`; the file
/// context is passed as well because facts are cached by blob id and so
/// cannot carry the path, package or imports themselves.
pub trait LanguageAdapter: Send + Sync {
    fn language(&self) -> LanguageId;
    /// Bump when extraction output changes, to invalidate cached facts.
    fn version(&self) -> u32;
    /// Identity of everything the extraction output depends on. Cached facts
    /// are keyed by it and it is part of the snapshot signature, so two
    /// adapters of one language with different fingerprints never share a
    /// cache entry. An adapter whose output depends on more than its version
    /// (a grammar, a query) overrides this.
    fn fingerprint(&self) -> String {
        self.version().to_string()
    }
    /// File extensions claimed through configuration, part of the snapshot
    /// signature: the same extractor on a different set of files builds a
    /// different graph. Adapters with a fixed file set leave this empty.
    fn extensions(&self) -> Vec<String> {
        Vec::new()
    }
    /// Whether this adapter extracts the file at `path`.
    fn handles(&self, path: &str) -> bool;
    /// Symbols, raw references and hashes of one file. An error means the
    /// file could not be extracted at all; it is never cached and never
    /// replaced by partial facts.
    fn extract(&self, file: &SourceFile) -> anyhow::Result<FileFacts>;
    /// Cross-file edges with confidence.
    fn resolve(&self, ctx: &FileContext, refs: &[RawRef], index: &SymbolIndex) -> Vec<Edge>;
    /// Body or contract, for a symbol present before and after.
    fn classify(&self, before: &Symbol, after: &Symbol) -> ChangeKind {
        classify(before, after)
    }
}

/// Hex SHA-256 (first 16 bytes) over the parts, each length-prefixed so that
/// `["ab", "c"]` and `["a", "bc"]` differ.
pub fn hash(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    h.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
