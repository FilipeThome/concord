//! Concord code graph.
//!
//! Language adapters turn source files into [`FileFacts`]; this crate
//! assembles them into a [`Graph`] per git tree, resolves references into
//! confidence-weighted edges, and caches both facts (by blob id) and
//! snapshots (by tree id) through a caller-supplied [`BytesStore`].

mod artifacts;
mod facts;
pub mod git;
mod graph;
mod index;
mod resolve;
mod snapshot;

pub use artifacts::ArtifactsAdapter;
pub use facts::{
    FileContext, FileFacts, Import, LanguageAdapter, LanguageId, RawRef, Receiver, RefKind,
    SourceFile, Symbol, classify, hash,
};
pub use graph::{Graph, SymbolChange, diff};
pub use index::{IndexedSymbol, SymbolIndex};
pub use resolve::resolve_refs;
pub use snapshot::{
    BytesStore, FileInput, SCHEMA_VERSION, adapter_signature, assemble, flyway_key, flyway_version,
    is_test_path, load_snapshot, prune, snapshot_key,
};
