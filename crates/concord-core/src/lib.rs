//! Concord core: the deterministic admission engine.
//!
//! This crate is pure. It performs no I/O, reads no clock and uses no
//! randomness, so the same graph, leases and policy always give the same
//! verdict. Storage and the code graph are reached through [`GraphView`] and
//! [`LeaseTable`].

mod admit;
mod closure;
mod model;
mod policy;

pub use admit::{Hit, PlanError, Rule, Verdict, admit, decide, modes_conflict, plan};
pub use closure::impact_closure;
pub use model::{
    ChangeKind, ClosureEntry, Edge, EdgeKind, GraphView, Intent, LeaseRow, LeaseTable, Mode, Path,
    ResolvedIntent, SymbolId, SymbolKey, SymbolKind, WriteDecl,
};
pub use policy::{LanguagePin, Policy, PolicyError, VerifyPolicy, Weights, glob_match};
