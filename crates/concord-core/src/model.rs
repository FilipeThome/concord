use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Stable textual identity of a symbol, for example
/// `kotlin:com.shop.OrderService#charge(Money,CardToken)` or `file:src/A.kt`.
pub type SymbolKey = String;

/// Interned handle used inside one in-memory graph. It is never persisted and
/// no ordering may depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SymbolId(pub u64);

/// What kind of code element a symbol is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    File,
    Class,
    Function,
    Property,
    Dependency,
    Migration,
}

/// Typed relation between two symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Calls,
    Overrides,
    Implements,
    References,
    Imports,
    Tests,
}

impl EdgeKind {
    /// Lower-case name used in explanations.
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeKind::Calls => "calls",
            EdgeKind::Overrides => "overrides",
            EdgeKind::Implements => "implements",
            EdgeKind::References => "references",
            EdgeKind::Imports => "imports",
            EdgeKind::Tests => "tests",
        }
    }
}

/// `from` depends on `to` with the given confidence in `[0, 1]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    pub from: SymbolKey,
    pub to: SymbolKey,
    pub kind: EdgeKind,
    pub confidence: f64,
}

/// How a write changes a symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Body,
    Contract,
    Add,
    Delete,
    Rename,
}

impl ChangeKind {
    /// True when dependants of the symbol can break: contract, delete, rename.
    pub fn changes_contract(self) -> bool {
        matches!(
            self,
            ChangeKind::Contract | ChangeKind::Delete | ChangeKind::Rename
        )
    }

    /// True when the symbol's name stops existing: delete, rename.
    pub fn removes(self) -> bool {
        matches!(self, ChangeKind::Delete | ChangeKind::Rename)
    }

    /// Lower-case name used in explanations.
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeKind::Body => "body",
            ChangeKind::Contract => "contract",
            ChangeKind::Add => "add",
            ChangeKind::Delete => "delete",
            ChangeKind::Rename => "rename",
        }
    }

    /// Strength order used when one symbol is declared twice: add, body,
    /// contract, rename, delete. The stronger kind wins.
    pub(crate) fn rank(self) -> u8 {
        match self {
            ChangeKind::Add => 0,
            ChangeKind::Body => 1,
            ChangeKind::Contract => 2,
            ChangeKind::Rename => 3,
            ChangeKind::Delete => 4,
        }
    }

    /// Lease mode a write of this kind is stored under.
    pub fn mode(self) -> Mode {
        if self.changes_contract() {
            Mode::WriteContract
        } else {
            Mode::WriteBody
        }
    }
}

/// One declared write: a symbol pattern and the expected change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteDecl {
    pub symbol: String,
    pub change: ChangeKind,
}

fn default_ttl() -> u64 {
    1800
}

/// A declared unit of work, as submitted by an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    pub agent: String,
    /// The commit the work starts from. The core does not interpret it: the
    /// caller resolves it and passes the graph of that commit.
    pub base: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub writes: Vec<WriteDecl>,
    #[serde(default)]
    pub reads: Vec<String>,
    #[serde(default = "default_ttl")]
    pub ttl_seconds: u64,
    /// When blocked, wait in the queue instead of being rejected.
    #[serde(default)]
    pub queue: bool,
}

/// Read access to the code graph at one snapshot. Implementations must return
/// sorted, duplicate-free results.
pub trait GraphView {
    /// Symbols matching a declared pattern. Empty when nothing matches.
    fn resolve(&self, pattern: &str) -> Vec<SymbolKey>;
    /// Symbols nested inside a file or class, at any depth.
    fn contained(&self, symbol: &str) -> Vec<SymbolKey>;
    /// Reverse edges: symbols that depend on `symbol`.
    fn dependents(&self, symbol: &str) -> Vec<(SymbolKey, EdgeKind, f64)>;
    /// Every class or file `key` sits in, up to its `file:` symbol. For a
    /// key the graph does not have (a member about to be added), the
    /// containers of its owner: the part of `owner#member` before the `#`,
    /// when the graph has it. Empty when no container is known.
    fn containers(&self, key: &str) -> Vec<SymbolKey>;
}

/// A dependency path. `symbols[0]` is the dependant, the last element is the
/// symbol whose contract changes; `edges[i]` links `symbols[i]` to `symbols[i + 1]`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Path {
    pub symbols: Vec<SymbolKey>,
    pub edges: Vec<EdgeKind>,
}

impl Path {
    /// Renders `a -> calls -> b -> calls -> c`.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (i, s) in self.symbols.iter().enumerate() {
            if i > 0 {
                out.push_str(" -> ");
                out.push_str(self.edges[i - 1].as_str());
                out.push_str(" -> ");
            }
            out.push_str(s);
        }
        out
    }
}

/// One member of an impact closure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClosureEntry {
    /// The contract-changing write this symbol depends on.
    pub origin: SymbolKey,
    /// Best product of edge confidences over any path within the hop limit.
    pub confidence: f64,
    pub path: Path,
}

/// An intent after normalization and expansion against a snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ResolvedIntent {
    pub agent: String,
    pub writes: BTreeMap<SymbolKey, ChangeKind>,
    pub reads: BTreeSet<SymbolKey>,
    pub closure: BTreeMap<SymbolKey, ClosureEntry>,
    /// Containers of the written symbols that the intent does not write
    /// itself. Held so that a write of the whole file or class by another
    /// agent conflicts with a write inside it, including one added after the
    /// other side was planned.
    #[serde(default)]
    pub inside: BTreeSet<SymbolKey>,
}

/// Mode a lease holds a symbol in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    WriteBody,
    WriteContract,
    Read,
    Closure,
    /// A container of a symbol the lease writes.
    Inside,
}

impl Mode {
    /// Storage name, for example `write-contract`.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::WriteBody => "write-body",
            Mode::WriteContract => "write-contract",
            Mode::Read => "read",
            Mode::Closure => "closure",
            Mode::Inside => "inside",
        }
    }

    /// Inverse of [`Mode::as_str`].
    pub fn parse(s: &str) -> Option<Mode> {
        Some(match s {
            "write-body" => Mode::WriteBody,
            "write-contract" => Mode::WriteContract,
            "read" => Mode::Read,
            "closure" => Mode::Closure,
            "inside" => Mode::Inside,
            _ => return None,
        })
    }

    fn is_write(self) -> bool {
        matches!(self, Mode::WriteBody | Mode::WriteContract)
    }
}

/// One symbol held by one active lease.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaseRow {
    pub lease_id: String,
    pub agent: String,
    pub fencing_token: u64,
    /// Unix seconds.
    pub expires_at: i64,
    pub symbol: SymbolKey,
    pub mode: Mode,
    /// Set for write modes.
    pub change: Option<ChangeKind>,
    /// 1.0 except for closure rows.
    pub confidence: f64,
    /// Closure rows: the symbol whose contract the lease changes.
    pub origin: Option<SymbolKey>,
    /// Closure rows: path from this symbol to `origin`.
    pub path: Option<Path>,
}

impl LeaseRow {
    pub(crate) fn is_write(&self) -> bool {
        self.mode.is_write()
    }
}

/// The active leases relevant to one decision, indexed by symbol.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LeaseTable {
    rows: BTreeMap<SymbolKey, Vec<LeaseRow>>,
}

impl LeaseTable {
    /// Empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a table from rows in any order.
    pub fn from_rows(rows: impl IntoIterator<Item = LeaseRow>) -> Self {
        let mut t = Self::new();
        for r in rows {
            t.insert(r);
        }
        t
    }

    /// Adds one row.
    pub fn insert(&mut self, row: LeaseRow) {
        self.rows.entry(row.symbol.clone()).or_default().push(row);
    }

    /// Rows held on `symbol`.
    pub fn rows_for(&self, symbol: &str) -> &[LeaseRow] {
        self.rows.get(symbol).map(Vec::as_slice).unwrap_or(&[])
    }

    /// All rows, ordered by symbol.
    pub fn iter(&self) -> impl Iterator<Item = &LeaseRow> {
        self.rows.values().flatten()
    }
}

impl ResolvedIntent {
    /// Every symbol key this intent touches; the keys whose lease rows a
    /// decision needs.
    pub fn keys(&self) -> BTreeSet<SymbolKey> {
        let mut k: BTreeSet<SymbolKey> = self.writes.keys().cloned().collect();
        k.extend(self.reads.iter().cloned());
        k.extend(self.closure.keys().cloned());
        k.extend(self.inside.iter().cloned());
        k
    }

    /// Lease rows to persist once this intent is granted.
    pub fn lease_rows(&self, lease_id: &str, fencing_token: u64, expires_at: i64) -> Vec<LeaseRow> {
        let base = |symbol: &SymbolKey, mode| LeaseRow {
            lease_id: lease_id.to_string(),
            agent: self.agent.clone(),
            fencing_token,
            expires_at,
            symbol: symbol.clone(),
            mode,
            change: None,
            confidence: 1.0,
            origin: None,
            path: None,
        };
        let mut rows = Vec::new();
        for (s, ck) in &self.writes {
            rows.push(LeaseRow {
                change: Some(*ck),
                ..base(s, ck.mode())
            });
        }
        for s in &self.reads {
            rows.push(base(s, Mode::Read));
        }
        for (s, e) in &self.closure {
            rows.push(LeaseRow {
                confidence: e.confidence,
                origin: Some(e.origin.clone()),
                path: Some(e.path.clone()),
                ..base(s, Mode::Closure)
            });
        }
        for s in &self.inside {
            rows.push(base(s, Mode::Inside));
        }
        rows
    }

    /// Merges an extension into this intent. Writes keep the stronger change
    /// kind (so `contract` can be upgraded to `delete` or `rename`); closure entries keep the higher confidence.
    pub fn merge(&mut self, delta: ResolvedIntent) {
        for (s, ck) in delta.writes {
            let cur = self.writes.entry(s).or_insert(ck);
            if ck.rank() > cur.rank() {
                *cur = ck;
            }
        }
        self.reads.extend(delta.reads);
        self.inside.extend(delta.inside);
        let writes = &self.writes;
        self.inside.retain(|k| !writes.contains_key(k));
        for (s, e) in delta.closure {
            match self.closure.get(&s) {
                Some(cur) if cur.confidence >= e.confidence => {}
                _ => {
                    self.closure.insert(s, e);
                }
            }
        }
    }
}
