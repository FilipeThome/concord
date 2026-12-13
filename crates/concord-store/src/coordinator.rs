use crate::{LeaseRecord, LeaseState, LeaseStore, LeaseTxn, Result, StoreError};
use concord_core::{
    ChangeKind, GraphView, Intent, LeaseRow, LeaseTable, Mode, Policy, SymbolKey, Verdict,
    WriteDecl, decide, modes_conflict, plan,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Result of `declare`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeclareOutcome {
    #[serde(flatten)]
    pub verdict: Verdict,
    /// Set when a lease was granted or queued.
    pub lease_id: Option<String>,
    /// Set when a lease was granted.
    pub fencing_token: Option<u64>,
    pub expires_at: Option<i64>,
    /// `active`, `queued`, or absent when the intent was rejected.
    pub state: Option<LeaseState>,
}

/// Result of `extend`: the verdict for the added symbols only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtendOutcome {
    #[serde(flatten)]
    pub verdict: Verdict,
    pub lease_id: String,
    /// Unchanged by an extension.
    pub fencing_token: u64,
    pub expires_at: i64,
}

/// A queued intent that was granted because a blocking lease went away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Woken {
    pub lease_id: String,
    pub agent: String,
    pub fencing_token: u64,
    pub expires_at: i64,
}

/// The lease operations, over any [`LeaseStore`].
///
/// Planning (graph access) always happens before the transaction opens; the
/// transaction only expires stale leases, loads the rows for the resolved
/// keys, decides and writes. Time is always passed in.
pub struct Coordinator<S> {
    store: S,
}

fn expiry(now: i64, ttl_seconds: u64) -> i64 {
    now.saturating_add(i64::try_from(ttl_seconds).unwrap_or(i64::MAX))
}

fn table(
    txn: &dyn LeaseTxn,
    keys: &BTreeSet<SymbolKey>,
    exclude: Option<&str>,
) -> Result<LeaseTable> {
    Ok(LeaseTable::from_rows(txn.rows_for(keys, exclude)?))
}

/// Grants a lease: new fencing token, fresh expiry, symbol rows written.
fn grant(txn: &mut dyn LeaseTxn, rec: &mut LeaseRecord, now: i64) -> Result<()> {
    rec.fencing_token = txn.next_token()?;
    rec.expires_at = expiry(now, rec.intent.ttl_seconds);
    rec.state = LeaseState::Active;
    txn.put(rec)?;
    txn.set_rows(
        &rec.lease_id,
        &rec.resolved
            .lease_rows(&rec.lease_id, rec.fencing_token, rec.expires_at),
    )
}

/// Re-checks queued intents in queue order, from their stored resolution and
/// the policy current now, and grants the ones that are clear.
fn wake(txn: &mut dyn LeaseTxn, policy: &Policy, now: i64) -> Result<Vec<Woken>> {
    let mut woken = Vec::new();
    for mut rec in txn.list(&[LeaseState::Queued])? {
        let leases = table(txn, &rec.resolved.keys(), None)?;
        if decide(&rec.resolved, &leases, policy, now).is_block() {
            continue;
        }
        grant(txn, &mut rec, now)?;
        woken.push(Woken {
            lease_id: rec.lease_id,
            agent: rec.agent,
            fencing_token: rec.fencing_token,
            expires_at: rec.expires_at,
        });
    }
    Ok(woken)
}

/// Expires stale leases, then lets the queue advance.
fn housekeeping(txn: &mut dyn LeaseTxn, policy: &Policy, now: i64) -> Result<Vec<Woken>> {
    txn.expire_stale(now)?;
    wake(txn, policy, now)
}

fn active(txn: &dyn LeaseTxn, lease_id: &str) -> Result<LeaseRecord> {
    let rec = txn
        .get(lease_id)?
        .ok_or_else(|| StoreError::NotFound(lease_id.to_string()))?;
    if rec.state != LeaseState::Active {
        return Err(StoreError::NotActive {
            lease: lease_id.to_string(),
            state: rec.state.as_str(),
        });
    }
    Ok(rec)
}

impl<S: LeaseStore> Coordinator<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }

    /// Submits an intent. `tree` is the git tree of the intent's base commit
    /// and `graph` the snapshot of that tree.
    ///
    /// On admit (with or without warning) the lease is written in the same
    /// transaction as the check. A blocked intent with `queue = true` is
    /// stored as queued; otherwise nothing is stored.
    pub fn declare(
        &mut self,
        intent: &Intent,
        tree: &str,
        graph: &dyn GraphView,
        policy: &Policy,
        now: i64,
    ) -> Result<DeclareOutcome> {
        let resolved = plan(intent, graph, policy)?;
        let mut rec = LeaseRecord {
            lease_id: uuid::Uuid::new_v4().to_string(),
            intent: intent.clone(),
            resolved,
            agent: intent.agent.clone(),
            tree: tree.to_string(),
            fencing_token: 0,
            enqueue_seq: 0,
            expires_at: expiry(now, intent.ttl_seconds),
            state: LeaseState::Queued,
        };
        self.store.transact(|txn| {
            housekeeping(txn, policy, now)?;
            let verdict = decide(
                &rec.resolved,
                &table(txn, &rec.resolved.keys(), None)?,
                policy,
                now,
            );
            if !verdict.is_block() {
                grant(txn, &mut rec, now)?;
                return Ok(DeclareOutcome {
                    verdict,
                    lease_id: Some(rec.lease_id.clone()),
                    fencing_token: Some(rec.fencing_token),
                    expires_at: Some(rec.expires_at),
                    state: Some(LeaseState::Active),
                });
            }
            if !intent.queue {
                return Ok(DeclareOutcome {
                    verdict,
                    lease_id: None,
                    fencing_token: None,
                    expires_at: None,
                    state: None,
                });
            }
            rec.enqueue_seq = txn.next_seq()?;
            txn.put(&rec)?;
            Ok(DeclareOutcome {
                verdict,
                lease_id: Some(rec.lease_id.clone()),
                fencing_token: None,
                expires_at: Some(rec.expires_at),
                state: Some(LeaseState::Queued),
            })
        })
    }

    /// Adds symbols to an active lease. Only the delta is checked, against
    /// every other lease. On admit the lease keeps its fencing token.
    pub fn extend(
        &mut self,
        lease_id: &str,
        writes: &[WriteDecl],
        reads: &[String],
        graph: &dyn GraphView,
        policy: &Policy,
        now: i64,
    ) -> Result<ExtendOutcome> {
        let current = self.store.transact(|txn| {
            txn.expire_stale(now)?;
            active(txn, lease_id)
        })?;
        let delta_intent = Intent {
            writes: writes.to_vec(),
            reads: reads.to_vec(),
            ..current.intent.clone()
        };
        let delta = plan(&delta_intent, graph, policy)?;
        self.store.transact(|txn| {
            housekeeping(txn, policy, now)?;
            let mut rec = active(txn, lease_id)?;
            let verdict = decide(
                &delta,
                &table(txn, &delta.keys(), Some(lease_id))?,
                policy,
                now,
            );
            if !verdict.is_block() {
                rec.resolved.merge(delta);
                rec.intent.writes.extend(writes.iter().cloned());
                rec.intent.reads.extend(reads.iter().cloned());
                txn.put(&rec)?;
                txn.set_rows(
                    lease_id,
                    &rec.resolved
                        .lease_rows(lease_id, rec.fencing_token, rec.expires_at),
                )?;
            }
            Ok(ExtendOutcome {
                verdict,
                lease_id: rec.lease_id,
                fencing_token: rec.fencing_token,
                expires_at: rec.expires_at,
            })
        })
    }

    /// Renews an active or queued lease and returns the new expiry. A lease
    /// that expired or was released is never brought back.
    pub fn heartbeat(
        &mut self,
        lease_id: &str,
        ttl_seconds: Option<u64>,
        policy: &Policy,
        now: i64,
    ) -> Result<i64> {
        self.store.transact(|txn| {
            housekeeping(txn, policy, now)?;
            let mut rec = txn
                .get(lease_id)?
                .ok_or_else(|| StoreError::NotFound(lease_id.to_string()))?;
            if !matches!(rec.state, LeaseState::Active | LeaseState::Queued) {
                return Err(StoreError::NotActive {
                    lease: lease_id.to_string(),
                    state: rec.state.as_str(),
                });
            }
            rec.expires_at = expiry(now, ttl_seconds.unwrap_or(rec.intent.ttl_seconds));
            txn.put(&rec)?;
            Ok(rec.expires_at)
        })
    }

    /// Ends an intent (merged or abandoned) and returns the queued intents
    /// that were granted as a result. Releasing twice is harmless.
    pub fn release(&mut self, lease_id: &str, policy: &Policy, now: i64) -> Result<Vec<Woken>> {
        self.store.transact(|txn| {
            txn.expire_stale(now)?;
            let mut rec = txn
                .get(lease_id)?
                .ok_or_else(|| StoreError::NotFound(lease_id.to_string()))?;
            if matches!(rec.state, LeaseState::Active | LeaseState::Queued) {
                rec.state = LeaseState::Released;
                txn.put(&rec)?;
                txn.set_rows(lease_id, &[])?;
            }
            wake(txn, policy, now)
        })
    }

    /// Active leases and the queue, after expiring stale leases.
    pub fn status(&mut self, policy: &Policy, now: i64) -> Result<Vec<LeaseRecord>> {
        self.store.transact(|txn| {
            housekeeping(txn, policy, now)?;
            txn.list(&[LeaseState::Active, LeaseState::Queued])
        })
    }

    /// One lease in any state.
    pub fn lease(&mut self, lease_id: &str, now: i64) -> Result<LeaseRecord> {
        self.store.transact(|txn| {
            txn.expire_stale(now)?;
            txn.get(lease_id)?
                .ok_or_else(|| StoreError::NotFound(lease_id.to_string()))
        })
    }

    /// Who holds the given symbols, and in which mode.
    pub fn holders(&mut self, symbols: &BTreeSet<SymbolKey>, now: i64) -> Result<Vec<LeaseRow>> {
        self.store.transact(|txn| {
            txn.expire_stale(now)?;
            txn.rows_for(symbols, None)
        })
    }

    /// Fencing check, for commit hooks and `verify`.
    ///
    /// Accepts only when the lease exists, is active, has not expired at
    /// `now`, and the presented token equals the stored one. It then rejects
    /// when a later lease (one whose token is greater than the presented
    /// one; tokens are strictly increasing, so never equal) holds one of
    /// `symbols` in a way that conflicts under the blocking rules. A later
    /// lease that is merely compatible (a reader next to a body writer, or
    /// two writers of members of one class) does not cause rejection.
    pub fn check_fencing(
        &mut self,
        lease_id: &str,
        token: u64,
        symbols: &BTreeSet<SymbolKey>,
        now: i64,
    ) -> Result<()> {
        self.store.transact(|txn| {
            txn.expire_stale(now)?;
            let rec = txn
                .get(lease_id)?
                .ok_or_else(|| StoreError::Fencing(format!("unknown lease {lease_id}")))?;
            if rec.state != LeaseState::Active || rec.expires_at <= now {
                return Err(StoreError::Fencing(format!(
                    "lease {lease_id} is {}",
                    rec.state.as_str()
                )));
            }
            if rec.fencing_token != token {
                return Err(StoreError::Fencing(format!(
                    "token {token} does not match lease {lease_id}"
                )));
            }
            let mine = rec.resolved.lease_rows(lease_id, token, rec.expires_at);
            for other in txn.rows_for(symbols, Some(lease_id))? {
                if other.fencing_token <= token {
                    continue;
                }
                // A symbol written without being declared counts as a body
                // write. A file or class this lease does not hold changes
                // whenever something inside it does, and `symbols` names
                // that member too, so it is checked there: meeting another
                // lease's inside hold on the container is no conflict.
                let mut holds: Vec<(Mode, Option<ChangeKind>)> = mine
                    .iter()
                    .filter(|r| r.symbol == other.symbol)
                    .map(|r| (r.mode, r.change))
                    .collect();
                if holds.is_empty() {
                    if other.mode == Mode::Inside {
                        continue;
                    }
                    holds.push((Mode::WriteBody, Some(ChangeKind::Body)));
                }
                if holds
                    .iter()
                    .any(|h| modes_conflict(*h, (other.mode, other.change)))
                {
                    return Err(StoreError::Fencing(format!(
                        "{} is held by newer lease {} (token {}, agent {})",
                        other.symbol, other.lease_id, other.fencing_token, other.agent
                    )));
                }
            }
            Ok(())
        })
    }

    /// Git trees referenced by active or queued leases; snapshots to keep.
    pub fn referenced_trees(&mut self) -> Result<Vec<String>> {
        self.store.transact(|txn| {
            let trees: BTreeSet<String> = txn
                .list(&[LeaseState::Active, LeaseState::Queued])?
                .into_iter()
                .map(|l| l.tree)
                .collect();
            Ok(trees.into_iter().collect())
        })
    }
}
