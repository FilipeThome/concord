use crate::{GraphStore, LeaseRecord, LeaseState, LeaseStore, LeaseTxn, Result, StoreError};
use concord_core::{LeaseRow, Mode, SymbolKey};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

/// How long a writer waits for another process's transaction.
const BUSY_TIMEOUT: Duration = Duration::from_secs(15);

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Backend(e.to_string())
    }
}

fn enc<T: Serialize>(v: &T) -> Result<String> {
    serde_json::to_string(v).map_err(|e| StoreError::Backend(e.to_string()))
}

fn dec<T: DeserializeOwned>(s: &str) -> Result<T> {
    serde_json::from_str(s).map_err(|e| StoreError::Backend(format!("corrupt row: {e}")))
}

fn open(path: Option<&Path>, schema: &str) -> Result<Connection> {
    let conn = match path {
        Some(p) => {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| StoreError::Backend(format!("{}: {e}", dir.display())))?;
            }
            Connection::open(p)?
        }
        None => Connection::open_in_memory()?,
    };
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // WAL lets readers proceed while one writer holds the lock. In-memory
    // databases report "memory" and ignore the request.
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    conn.execute_batch(schema)?;
    Ok(conn)
}

const LEASE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS leases (
    lease_id      TEXT PRIMARY KEY,
    intent        TEXT NOT NULL,
    resolved      TEXT NOT NULL,
    agent         TEXT NOT NULL,
    tree          TEXT NOT NULL,
    fencing_token INTEGER NOT NULL,
    enqueue_seq   INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL,
    state         TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS leases_state ON leases (state, expires_at);
CREATE TABLE IF NOT EXISTS lease_symbols (
    symbol_key    TEXT NOT NULL,
    lease_id      TEXT NOT NULL,
    mode          TEXT NOT NULL,
    change_kind   TEXT,
    confidence    REAL NOT NULL,
    origin_symbol TEXT,
    path_json     TEXT
);
CREATE INDEX IF NOT EXISTS lease_symbols_key ON lease_symbols (symbol_key);
CREATE INDEX IF NOT EXISTS lease_symbols_lease ON lease_symbols (lease_id);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
";

/// Lease table in SQLite (WAL). Every transaction starts with `BEGIN
/// IMMEDIATE`, so check and grant cannot interleave with another writer, in
/// this process or another.
pub struct SqliteLeaseStore {
    conn: Connection,
}

impl SqliteLeaseStore {
    /// Opens or creates the database file, for example `.concord/leases.db`.
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            conn: open(Some(path), LEASE_SCHEMA)?,
        })
    }

    /// A private in-memory database, for tests and embedding.
    pub fn in_memory() -> Result<Self> {
        Ok(Self {
            conn: open(None, LEASE_SCHEMA)?,
        })
    }
}

impl LeaseStore for SqliteLeaseStore {
    fn transact<T>(&mut self, f: impl FnOnce(&mut dyn LeaseTxn) -> Result<T>) -> Result<T> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&mut Txn { tx: &tx })?;
        tx.commit()?;
        Ok(out)
    }
}

struct Txn<'a> {
    tx: &'a Transaction<'a>,
}

const LEASE_COLUMNS: &str =
    "lease_id, intent, resolved, agent, tree, fencing_token, enqueue_seq, expires_at, state";

/// The `leases` columns in `LEASE_COLUMNS` order.
type RawLease = (
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
    i64,
    String,
);

fn lease_from(row: &Row) -> rusqlite::Result<RawLease> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
    ))
}

fn to_record(raw: RawLease) -> Result<LeaseRecord> {
    let (lease_id, intent, resolved, agent, tree, token, seq, expires_at, state) = raw;
    Ok(LeaseRecord {
        lease_id,
        intent: dec(&intent)?,
        resolved: dec(&resolved)?,
        agent,
        tree,
        fencing_token: token as u64,
        enqueue_seq: seq as u64,
        expires_at,
        state: LeaseState::parse(&state)
            .ok_or_else(|| StoreError::Backend(format!("corrupt state `{state}`")))?,
    })
}

impl Txn<'_> {
    fn bump(&mut self, key: &str) -> Result<u64> {
        self.tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, 1) ON CONFLICT (key) DO UPDATE SET value = value + 1",
            params![key],
        )?;
        let v: i64 =
            self.tx
                .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                    r.get(0)
                })?;
        Ok(v as u64)
    }
}

impl LeaseTxn for Txn<'_> {
    fn expire_stale(&mut self, now: i64) -> Result<usize> {
        self.tx.execute(
            "DELETE FROM lease_symbols WHERE lease_id IN
               (SELECT lease_id FROM leases WHERE state IN ('active', 'queued') AND expires_at <= ?1)",
            params![now],
        )?;
        Ok(self.tx.execute(
            "UPDATE leases SET state = 'expired' WHERE state IN ('active', 'queued') AND expires_at <= ?1",
            params![now],
        )?)
    }

    fn rows_for(&self, keys: &BTreeSet<SymbolKey>, exclude: Option<&str>) -> Result<Vec<LeaseRow>> {
        let mut stmt = self.tx.prepare_cached(
            "SELECT s.lease_id, l.agent, l.fencing_token, l.expires_at, s.mode, s.change_kind, s.confidence,
                    s.origin_symbol, s.path_json
               FROM lease_symbols s JOIN leases l ON l.lease_id = s.lease_id
              WHERE s.symbol_key = ?1 AND l.state = 'active'
              ORDER BY l.fencing_token, s.mode",
        )?;
        let mut out = Vec::new();
        for key in keys {
            let rows = stmt.query_map(params![key], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, f64>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                ))
            })?;
            for row in rows {
                let (lease_id, agent, token, expires_at, mode, change, confidence, origin, path) =
                    row?;
                if exclude == Some(lease_id.as_str()) {
                    continue;
                }
                out.push(LeaseRow {
                    lease_id,
                    agent,
                    fencing_token: token as u64,
                    expires_at,
                    symbol: key.clone(),
                    mode: Mode::parse(&mode)
                        .ok_or_else(|| StoreError::Backend(format!("corrupt mode `{mode}`")))?,
                    change: change.as_deref().map(dec).transpose()?,
                    confidence,
                    origin,
                    path: path.as_deref().map(dec).transpose()?,
                });
            }
        }
        Ok(out)
    }

    fn get(&self, lease_id: &str) -> Result<Option<LeaseRecord>> {
        let sql = format!("SELECT {LEASE_COLUMNS} FROM leases WHERE lease_id = ?1");
        self.tx
            .query_row(&sql, params![lease_id], lease_from)
            .optional()?
            .map(to_record)
            .transpose()
    }

    fn list(&self, states: &[LeaseState]) -> Result<Vec<LeaseRecord>> {
        // Filtered in SQL through the (state, expires_at) index: released and
        // expired leases stay in the table as history and must not be read
        // on every operation.
        let marks = vec!["?"; states.len()].join(", ");
        let sql = format!(
            "SELECT {LEASE_COLUMNS} FROM leases WHERE state IN ({marks})
             ORDER BY enqueue_seq, fencing_token, lease_id"
        );
        let mut stmt = self.tx.prepare(&sql)?;
        let names = states.iter().map(|s| s.as_str());
        let mut out = Vec::new();
        for raw in stmt.query_map(rusqlite::params_from_iter(names), lease_from)? {
            out.push(to_record(raw?)?);
        }
        Ok(out)
    }

    fn put(&mut self, l: &LeaseRecord) -> Result<()> {
        self.tx.execute(
            &format!("INSERT OR REPLACE INTO leases ({LEASE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"),
            params![
                l.lease_id,
                enc(&l.intent)?,
                enc(&l.resolved)?,
                l.agent,
                l.tree,
                l.fencing_token as i64,
                l.enqueue_seq as i64,
                l.expires_at,
                l.state.as_str()
            ],
        )?;
        Ok(())
    }

    fn set_rows(&mut self, lease_id: &str, rows: &[LeaseRow]) -> Result<()> {
        self.tx.execute(
            "DELETE FROM lease_symbols WHERE lease_id = ?1",
            params![lease_id],
        )?;
        let mut stmt = self.tx.prepare_cached(
            "INSERT INTO lease_symbols (symbol_key, lease_id, mode, change_kind, confidence, origin_symbol, path_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for r in rows {
            stmt.execute(params![
                r.symbol,
                lease_id,
                r.mode.as_str(),
                r.change.as_ref().map(enc).transpose()?,
                r.confidence,
                r.origin,
                r.path.as_ref().map(enc).transpose()?,
            ])?;
        }
        Ok(())
    }

    fn next_token(&mut self) -> Result<u64> {
        self.bump("fencing_token")
    }

    fn next_seq(&mut self) -> Result<u64> {
        self.bump("enqueue_seq")
    }
}

/// Graph cache in SQLite: one key-value table of opaque bytes, for example at
/// `.concord/graph.db`. It can be deleted at any time; the graph is rebuilt.
pub struct SqliteGraphStore {
    conn: Connection,
}

const GRAPH_SCHEMA: &str =
    "CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;";

impl SqliteGraphStore {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            conn: open(Some(path), GRAPH_SCHEMA)?,
        })
    }

    pub fn in_memory() -> Result<Self> {
        Ok(Self {
            conn: open(None, GRAPH_SCHEMA)?,
        })
    }
}

impl GraphStore for SqliteGraphStore {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    fn put(&mut self, key: &str, value: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO kv (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    fn delete(&mut self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM kv WHERE key = ?1", params![key])?;
        Ok(())
    }

    fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        // Range scan on the primary key; no LIKE, so `%` and `_` are literal.
        let mut stmt = self
            .conn
            .prepare_cached("SELECT key FROM kv WHERE key >= ?1 ORDER BY key")?;
        let mut out = Vec::new();
        for key in stmt.query_map(params![prefix], |r| r.get::<_, String>(0))? {
            let key = key?;
            if !key.starts_with(prefix) {
                break;
            }
            out.push(key);
        }
        Ok(out)
    }
}
