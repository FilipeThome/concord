//! Concord durable state.
//!
//! The lease table is the only state that must be durable and shared. It is
//! reached through [`LeaseStore`], whose single operation runs a closure in
//! one exclusive transaction, so the admission check and the grant are
//! atomic. [`Coordinator`] implements declare, extend, heartbeat, release and
//! fencing on top of it and knows nothing about SQLite.

mod coordinator;
mod sqlite;

pub use coordinator::{Coordinator, DeclareOutcome, ExtendOutcome, Woken};
pub use sqlite::{SqliteGraphStore, SqliteLeaseStore};

use concord_core::{Intent, LeaseRow, PlanError, ResolvedIntent, SymbolKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Lifecycle of a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseState {
    Active,
    Queued,
    Released,
    Expired,
}

impl LeaseState {
    pub fn as_str(self) -> &'static str {
        match self {
            LeaseState::Active => "active",
            LeaseState::Queued => "queued",
            LeaseState::Released => "released",
            LeaseState::Expired => "expired",
        }
    }

    pub fn parse(s: &str) -> Option<LeaseState> {
        Some(match s {
            "active" => LeaseState::Active,
            "queued" => LeaseState::Queued,
            "released" => LeaseState::Released,
            "expired" => LeaseState::Expired,
            _ => return None,
        })
    }
}

/// One row of the lease table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaseRecord {
    pub lease_id: String,
    /// The intent as declared, plus extensions.
    pub intent: Intent,
    /// The intent resolved against its base snapshot. Queued intents are
    /// re-checked from this, without the graph.
    pub resolved: ResolvedIntent,
    pub agent: String,
    /// Git tree of the intent's base commit.
    pub tree: String,
    /// Strictly increasing per coordinator; 0 until the lease is granted.
    pub fencing_token: u64,
    /// Queue position; 0 for intents that never waited.
    pub enqueue_seq: u64,
    /// Unix seconds.
    pub expires_at: i64,
    pub state: LeaseState,
}

/// Errors of the store and the coordinator.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("lease store: {0}")]
    Backend(String),
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error("unknown lease {0}")]
    NotFound(String),
    #[error("lease {lease} is {state}, not active")]
    NotActive { lease: String, state: &'static str },
    #[error("fencing check failed: {0}")]
    Fencing(String),
}

/// Result alias for store operations.
pub type Result<T> = std::result::Result<T, StoreError>;

/// The lease table as seen from inside one exclusive transaction.
pub trait LeaseTxn {
    /// Marks active and queued leases whose expiry is at or before `now` as
    /// expired and drops their symbol rows. Returns how many expired.
    fn expire_stale(&mut self, now: i64) -> Result<usize>;
    /// Rows that active leases hold on any of `keys`, except those of
    /// `exclude`.
    fn rows_for(&self, keys: &BTreeSet<SymbolKey>, exclude: Option<&str>) -> Result<Vec<LeaseRow>>;
    fn get(&self, lease_id: &str) -> Result<Option<LeaseRecord>>;
    /// Leases in the given states, ordered by queue position then token.
    fn list(&self, states: &[LeaseState]) -> Result<Vec<LeaseRecord>>;
    /// Inserts or replaces a lease.
    fn put(&mut self, lease: &LeaseRecord) -> Result<()>;
    /// Replaces the symbol rows of a lease.
    fn set_rows(&mut self, lease_id: &str, rows: &[LeaseRow]) -> Result<()>;
    /// Next fencing token: strictly greater than every token issued before.
    fn next_token(&mut self) -> Result<u64>;
    /// Next queue position.
    fn next_seq(&mut self) -> Result<u64>;
}

/// A durable lease table.
pub trait LeaseStore {
    /// Runs `f` in one exclusive transaction: committed when `f` returns
    /// `Ok`, rolled back otherwise. No other writer runs in between.
    fn transact<T>(&mut self, f: impl FnOnce(&mut dyn LeaseTxn) -> Result<T>) -> Result<T>;
}

/// Byte-level cache for the rebuildable code graph. The store does not know
/// what the bytes mean; serialization lives in `concord-graph`.
pub trait GraphStore {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    fn put(&mut self, key: &str, value: &[u8]) -> Result<()>;
    fn delete(&mut self, key: &str) -> Result<()>;
    /// Keys starting with `prefix`, sorted.
    fn keys(&self, prefix: &str) -> Result<Vec<String>>;
}
