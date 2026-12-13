use crate::closure::impact_closure;
use crate::model::{
    ChangeKind, GraphView, Intent, LeaseRow, LeaseTable, Mode, Path, ResolvedIntent, SymbolKey,
};
use crate::policy::Policy;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// The conflict rules: the four of the design, which block, and one advisory
/// rule for readers inside an impact closure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    /// Both intents write the same symbol.
    WriteWrite,
    /// One changes the contract of a symbol the other reads.
    ContractRead,
    /// One changes a contract, the other writes a symbol in its impact closure.
    ContractClosure,
    /// One deletes or renames a symbol the other references.
    DeleteRenameReference,
    /// One changes a contract, the other reads a symbol in its impact
    /// closure. The symbol read keeps its own contract unless its owner has to
    /// change it to adapt, so this warns by default and does not block.
    ClosureRead,
}

/// One conflict between the new intent and an active lease.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hit {
    pub rule: Rule,
    /// The symbol both sides meet on.
    pub symbol: SymbolKey,
    /// The active lease on the other side.
    pub lease_id: String,
    pub agent: String,
    pub fencing_token: u64,
    /// Expiry of that lease, unix seconds.
    pub expires_at: i64,
    /// `rule weight x confidence`.
    pub severity: f64,
    pub confidence: f64,
    /// Dependency path, for contract-closure and closure-read hits.
    pub path: Option<Path>,
    /// True when the symbol is listed under `hot_symbols`.
    pub hot: bool,
    pub explanation: String,
}

/// Admission decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Admit,
    AdmitWithWarning {
        reasons: Vec<Hit>,
    },
    Block {
        /// Hits at or above the block threshold, most severe first.
        conflicts: Vec<Hit>,
        /// Lower-severity hits, for information.
        warnings: Vec<Hit>,
        /// Latest expiry among the blocking leases, unix seconds.
        estimated_release: i64,
    },
}

impl Verdict {
    /// True for [`Verdict::Block`].
    pub fn is_block(&self) -> bool {
        matches!(self, Verdict::Block { .. })
    }
}

/// An intent that cannot be normalized.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error(
        "{role} pattern `{pattern}` matches no symbol at the base commit (only `add` writes may name new symbols)"
    )]
    Unresolved { role: &'static str, pattern: String },
    #[error("intent declares no writes and no reads")]
    Empty,
}

/// Normalize and expand: resolves the declared patterns against the graph and
/// computes the impact closure of every contract, delete or rename write.
///
/// * An `add` write that matches nothing is kept as a literal key.
/// * Any other pattern that matches nothing is an error.
/// * A file or class expands to the symbols it contains and keeps its own key.
/// * Every write also holds its containers (in `inside`), so that another
///   agent writing the whole file or class meets it even when the symbol is
///   new or became visible after that agent planned.
pub fn plan(
    intent: &Intent,
    g: &dyn GraphView,
    policy: &Policy,
) -> Result<ResolvedIntent, PlanError> {
    if intent.writes.is_empty() && intent.reads.is_empty() {
        return Err(PlanError::Empty);
    }
    let mut r = ResolvedIntent {
        agent: intent.agent.clone(),
        ..Default::default()
    };
    let put = |r: &mut ResolvedIntent, key: SymbolKey, change: ChangeKind| {
        let cur = r.writes.entry(key).or_insert(change);
        if change.rank() > cur.rank() {
            *cur = change;
        }
    };
    for w in &intent.writes {
        let keys = g.resolve(&w.symbol);
        if keys.is_empty() {
            if w.change != ChangeKind::Add {
                return Err(PlanError::Unresolved {
                    role: "write",
                    pattern: w.symbol.clone(),
                });
            }
            put(&mut r, w.symbol.clone(), ChangeKind::Add);
            continue;
        }
        for k in keys {
            for c in g.contained(&k) {
                put(&mut r, c, w.change);
            }
            put(&mut r, k, w.change);
        }
    }
    r.inside = r
        .writes
        .keys()
        .flat_map(|k| g.containers(k))
        .filter(|c| !r.writes.contains_key(c))
        .collect();
    for pattern in &intent.reads {
        let keys = g.resolve(pattern);
        if keys.is_empty() {
            // Reading a symbol this same intent adds is fine.
            if r.writes.get(pattern) == Some(&ChangeKind::Add) {
                continue;
            }
            return Err(PlanError::Unresolved {
                role: "read",
                pattern: pattern.clone(),
            });
        }
        for k in keys {
            r.reads.extend(g.contained(&k));
            r.reads.insert(k);
        }
    }
    let origins: Vec<SymbolKey> = r
        .writes
        .iter()
        .filter(|(_, c)| c.changes_contract())
        .map(|(k, _)| k.clone())
        .collect();
    r.closure = impact_closure(g, &origins, policy.max_hops, policy.min_confidence);
    Ok(r)
}

/// True when two holds on the same symbol conflict under the four blocking
/// rules. The advisory `closure_read` rule is not one of them. Closure and
/// inside rows carry no change kind. A write of a container meets every
/// write inside it, so an inside hold conflicts with a write and with
/// nothing else: writers of two members of one class run in parallel.
pub fn modes_conflict(a: (Mode, Option<ChangeKind>), b: (Mode, Option<ChangeKind>)) -> bool {
    let write = |m: Mode| matches!(m, Mode::WriteBody | Mode::WriteContract);
    let contract = |(m, c): (Mode, Option<ChangeKind>)| {
        m == Mode::WriteContract || c.is_some_and(ChangeKind::changes_contract)
    };
    match (a.0, b.0) {
        (x, y) if write(x) && write(y) => true,
        (x, Mode::Read) if write(x) => contract(a),
        (Mode::Read, y) if write(y) => contract(b),
        (x, Mode::Closure) | (Mode::Closure, x) if write(x) => true,
        (x, Mode::Inside) | (Mode::Inside, x) if write(x) => true,
        _ => false,
    }
}

/// `<holder>.<verb>(<symbol>) -> <edge> -> ... <- <changer>.<change>`.
fn chain(holder: &str, verb: &str, path: &Path, changer: &str, change: &str) -> String {
    let mut s = format!("{holder}.{verb}({})", path.symbols[0]);
    for (i, sym) in path.symbols.iter().enumerate().skip(1) {
        s.push_str(&format!(" -> {} -> {sym}", path.edges[i - 1].as_str()));
    }
    s.push_str(&format!(" <- {changer}.{change}"));
    s
}

/// Check and score: compares a resolved intent with the active leases and
/// applies the policy. Rows that expired at or before `now` are ignored.
///
/// A body-only write never conflicts with a read.
pub fn decide(r: &ResolvedIntent, leases: &LeaseTable, policy: &Policy, now: i64) -> Verdict {
    let me = r.agent.as_str();
    let w = &policy.weights;
    let mut hits: Vec<Hit> = Vec::new();
    let mut hit = |row: &LeaseRow,
                   rule: Rule,
                   weight: f64,
                   conf: f64,
                   path: Option<Path>,
                   explanation: String| {
        hits.push(Hit {
            rule,
            symbol: row.symbol.clone(),
            lease_id: row.lease_id.clone(),
            agent: row.agent.clone(),
            fencing_token: row.fencing_token,
            expires_at: row.expires_at,
            severity: weight * conf,
            confidence: conf,
            path,
            hot: policy.is_hot(&row.symbol),
            explanation,
        });
    };
    let live = |row: &&LeaseRow| row.expires_at > now;

    for (s, ck) in &r.writes {
        for row in leases.rows_for(s).iter().filter(live) {
            let other = row.agent.as_str();
            match row.mode {
                Mode::WriteBody | Mode::WriteContract => hit(
                    row,
                    Rule::WriteWrite,
                    w.write_write,
                    1.0,
                    None,
                    format!("{me}.writes({s}) <-> {other}.writes({s})"),
                ),
                Mode::Read if ck.removes() => hit(
                    row,
                    Rule::DeleteRenameReference,
                    w.delete_rename_reference,
                    1.0,
                    None,
                    format!("{other}.reads({s}) <- {me}.{}", ck.as_str()),
                ),
                Mode::Read if ck.changes_contract() => hit(
                    row,
                    Rule::ContractRead,
                    w.contract_read,
                    1.0,
                    None,
                    format!("{other}.reads({s}) <- {me}.contract"),
                ),
                Mode::Read => {}
                Mode::Inside => hit(
                    row,
                    Rule::WriteWrite,
                    w.write_write,
                    1.0,
                    None,
                    format!("{me}.writes({s}) <-> {other}.writes(inside {s})"),
                ),
                Mode::Closure => {
                    let path = row.path.clone().unwrap_or(Path {
                        symbols: vec![s.clone()],
                        edges: vec![],
                    });
                    let text = chain(me, "writes", &path, other, "contract");
                    hit(
                        row,
                        Rule::ContractClosure,
                        w.contract_closure,
                        row.confidence,
                        Some(path),
                        text,
                    );
                }
            }
        }
    }
    // A write inside a container another lease writes: the reverse of the
    // `Mode::Inside` arm above.
    for s in &r.inside {
        for row in leases.rows_for(s).iter().filter(live) {
            if row.is_write() {
                let other = row.agent.as_str();
                hit(
                    row,
                    Rule::WriteWrite,
                    w.write_write,
                    1.0,
                    None,
                    format!("{me}.writes(inside {s}) <-> {other}.writes({s})"),
                );
            }
        }
    }
    for s in &r.reads {
        for row in leases.rows_for(s).iter().filter(live) {
            let (other, change) = (
                row.agent.as_str(),
                row.change.unwrap_or(ChangeKind::Contract),
            );
            if row.mode == Mode::Closure {
                let path = row.path.clone().unwrap_or(Path {
                    symbols: vec![s.clone()],
                    edges: vec![],
                });
                let text = chain(me, "reads", &path, other, "contract");
                hit(
                    row,
                    Rule::ClosureRead,
                    w.closure_read,
                    row.confidence,
                    Some(path),
                    text,
                );
                continue;
            }
            if row.mode != Mode::WriteContract {
                continue;
            }
            if change.removes() {
                hit(
                    row,
                    Rule::DeleteRenameReference,
                    w.delete_rename_reference,
                    1.0,
                    None,
                    format!("{me}.reads({s}) <- {other}.{}", change.as_str()),
                );
            } else {
                hit(
                    row,
                    Rule::ContractRead,
                    w.contract_read,
                    1.0,
                    None,
                    format!("{me}.reads({s}) <- {other}.contract"),
                );
            }
        }
    }
    for (s, entry) in &r.closure {
        for row in leases.rows_for(s).iter().filter(live) {
            if row.mode == Mode::Read {
                let text = chain(&row.agent, "reads", &entry.path, me, "contract");
                hit(
                    row,
                    Rule::ClosureRead,
                    w.closure_read,
                    entry.confidence,
                    Some(entry.path.clone()),
                    text,
                );
                continue;
            }
            if !row.is_write() {
                continue;
            }
            let change = r
                .writes
                .get(&entry.origin)
                .map_or("contract", |c| c.as_str());
            let text = chain(&row.agent, "writes", &entry.path, me, change);
            hit(
                row,
                Rule::ContractClosure,
                w.contract_closure,
                entry.confidence,
                Some(entry.path.clone()),
                text,
            );
        }
    }

    hits.sort_by(|a, b| {
        b.severity
            .partial_cmp(&a.severity)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.symbol.cmp(&b.symbol))
            .then_with(|| a.fencing_token.cmp(&b.fencing_token))
            .then_with(|| a.rule.cmp(&b.rule))
    });

    // The advisory rule never blocks, whatever the thresholds and even on a
    // hot symbol, and a weight of zero turns it off. One warning per lease
    // and changed contract is enough: a read of a class expands to its
    // members, and each of them may sit in the same closure.
    let mut advised = std::collections::BTreeSet::new();
    hits.retain(|h| {
        h.rule != Rule::ClosureRead
            || (h.severity > 0.0
                && advised.insert((
                    h.lease_id.clone(),
                    h.path.as_ref().and_then(|p| p.symbols.last().cloned()),
                )))
    });
    let (conflicts, rest): (Vec<Hit>, Vec<Hit>) = hits.into_iter().partition(|h| {
        h.rule != Rule::ClosureRead && (h.hot || h.severity >= policy.block_threshold)
    });
    let warnings: Vec<Hit> = rest
        .into_iter()
        .filter(|h| h.severity >= policy.warn_threshold)
        .collect();
    if !conflicts.is_empty() {
        let estimated_release = conflicts.iter().map(|h| h.expires_at).max().unwrap_or(now);
        Verdict::Block {
            conflicts,
            warnings,
            estimated_release,
        }
    } else if !warnings.is_empty() {
        Verdict::AdmitWithWarning { reasons: warnings }
    } else {
        Verdict::Admit
    }
}

/// `plan` followed by `decide`, for embedders that hold the lease table in
/// memory.
pub fn admit(
    intent: &Intent,
    g: &dyn GraphView,
    leases: &LeaseTable,
    policy: &Policy,
    now: i64,
) -> Result<Verdict, PlanError> {
    Ok(decide(&plan(intent, g, policy)?, leases, policy, now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EdgeKind, WriteDecl};
    use std::collections::BTreeMap;

    const CHARGE: &str = "kotlin:shop.OrderService#charge(Money)";
    const REFUND: &str = "kotlin:shop.OrderService#refund(Money)";
    const PAY: &str = "kotlin:shop.CheckoutController#pay()";
    const ROUTE: &str = "kotlin:shop.Router#route()";
    const MAIN: &str = "kotlin:shop.App#main()";

    /// Test graph: symbols, reverse edges in insertion order, containment.
    #[derive(Default)]
    struct G {
        symbols: Vec<String>,
        rev: BTreeMap<String, Vec<(String, EdgeKind, f64)>>,
        inside: BTreeMap<String, Vec<String>>,
    }

    impl G {
        fn sym(mut self, s: &str) -> Self {
            self.symbols.push(s.into());
            self
        }
        fn edge(mut self, from: &str, to: &str, c: f64) -> Self {
            self.rev
                .entry(to.into())
                .or_default()
                .push((from.into(), EdgeKind::Calls, c));
            self
        }
        fn inside(mut self, container: &str, child: &str) -> Self {
            self.inside
                .entry(container.into())
                .or_default()
                .push(child.into());
            self
        }
    }

    impl GraphView for G {
        fn resolve(&self, pattern: &str) -> Vec<SymbolKey> {
            self.symbols
                .iter()
                .filter(|s| *s == pattern)
                .cloned()
                .collect()
        }
        fn contained(&self, symbol: &str) -> Vec<SymbolKey> {
            self.inside.get(symbol).cloned().unwrap_or_default()
        }
        fn dependents(&self, symbol: &str) -> Vec<(SymbolKey, EdgeKind, f64)> {
            self.rev.get(symbol).cloned().unwrap_or_default()
        }
        /// Ancestors through `inside`; an unknown `owner#member` starts at
        /// its owner.
        fn containers(&self, key: &str) -> Vec<SymbolKey> {
            let known = |k: &str| self.symbols.iter().any(|s| s == k);
            let mut out = std::collections::BTreeSet::new();
            let mut todo: Vec<String> = Vec::new();
            if known(key) {
                todo.push(key.into());
            } else if let Some((owner, _)) = key.split('(').next().and_then(|h| h.rsplit_once('#'))
                && known(owner)
            {
                out.insert(owner.to_string());
                todo.push(owner.into());
            }
            while let Some(k) = todo.pop() {
                for (container, kids) in &self.inside {
                    if kids.contains(&k) && out.insert(container.clone()) {
                        todo.push(container.clone());
                    }
                }
            }
            out.into_iter().collect()
        }
    }

    fn shop() -> G {
        G::default()
            .sym(CHARGE)
            .sym(REFUND)
            .sym(PAY)
            .sym(ROUTE)
            .sym(MAIN)
            .edge(PAY, CHARGE, 0.95)
            .edge(ROUTE, PAY, 0.95)
            .edge(MAIN, ROUTE, 0.95)
    }

    fn intent(agent: &str, writes: &[(&str, ChangeKind)], reads: &[&str]) -> Intent {
        Intent {
            agent: agent.into(),
            base: "abc".into(),
            description: String::new(),
            writes: writes
                .iter()
                .map(|(s, c)| WriteDecl {
                    symbol: s.to_string(),
                    change: *c,
                })
                .collect(),
            reads: reads.iter().map(|s| s.to_string()).collect(),
            ttl_seconds: 60,
            queue: false,
        }
    }

    #[test]
    fn an_extension_upgrades_a_write_and_never_downgrades_it() {
        let g = shop();
        let p = Policy::default();
        let resolved = |kind| plan(&intent("A", &[(CHARGE, kind)], &[]), &g, &p).unwrap();
        let mut held = resolved(ChangeKind::Contract);
        held.merge(resolved(ChangeKind::Delete));
        assert_eq!(held.writes[CHARGE], ChangeKind::Delete);
        held.merge(resolved(ChangeKind::Body));
        assert_eq!(held.writes[CHARGE], ChangeKind::Delete);
        let mut body = resolved(ChangeKind::Body);
        body.merge(resolved(ChangeKind::Rename));
        assert_eq!(body.writes[CHARGE], ChangeKind::Rename);
    }

    /// Leases as if `i` had been granted with the given token.
    fn granted(g: &G, i: &Intent, token: u64) -> LeaseTable {
        let r = plan(i, g, &Policy::default()).unwrap();
        LeaseTable::from_rows(r.lease_rows(&format!("lease-{token}"), token, 1000))
    }

    fn verdict(g: &G, held: &Intent, new: &Intent) -> Verdict {
        admit(new, g, &granted(g, held, 1), &Policy::default(), 0).unwrap()
    }

    fn blocking_rule(v: &Verdict) -> Rule {
        match v {
            Verdict::Block { conflicts, .. } => conflicts[0].rule,
            other => panic!("expected block, got {other:?}"),
        }
    }

    /// Asserts `rule` blocks whichever intent is declared second.
    fn blocks_both_ways(a: &Intent, b: &Intent, rule: Rule) {
        let g = shop();
        assert_eq!(blocking_rule(&verdict(&g, a, b)), rule);
        assert_eq!(blocking_rule(&verdict(&g, b, a)), rule);
    }

    #[test]
    fn rule1_write_write() {
        blocks_both_ways(
            &intent("A", &[(CHARGE, ChangeKind::Body)], &[]),
            &intent("B", &[(CHARGE, ChangeKind::Body)], &[]),
            Rule::WriteWrite,
        );
    }

    #[test]
    fn rule2_contract_read() {
        blocks_both_ways(
            &intent("A", &[(CHARGE, ChangeKind::Contract)], &[]),
            &intent("B", &[("kotlin:shop.New", ChangeKind::Add)], &[CHARGE]),
            Rule::ContractRead,
        );
    }

    #[test]
    fn rule3_contract_closure() {
        let a = intent("A", &[(CHARGE, ChangeKind::Contract)], &[]);
        let b = intent("B", &[(PAY, ChangeKind::Body)], &[]);
        blocks_both_ways(&a, &b, Rule::ContractClosure);
        let g = shop();
        let Verdict::Block {
            conflicts,
            estimated_release,
            ..
        } = verdict(&g, &a, &b)
        else {
            panic!()
        };
        assert_eq!(
            conflicts[0].explanation,
            format!("B.writes({PAY}) -> calls -> {CHARGE} <- A.contract")
        );
        assert_eq!(conflicts[0].lease_id, "lease-1");
        assert_eq!(estimated_release, 1000);
        let Verdict::Block { conflicts, .. } = verdict(&g, &b, &a) else {
            panic!()
        };
        assert_eq!(
            conflicts[0].explanation,
            format!("B.writes({PAY}) -> calls -> {CHARGE} <- A.contract")
        );
    }

    #[test]
    fn rule4_delete_rename_reference() {
        for change in [ChangeKind::Delete, ChangeKind::Rename] {
            blocks_both_ways(
                &intent("A", &[(CHARGE, change)], &[]),
                &intent("B", &[("kotlin:shop.New", ChangeKind::Add)], &[CHARGE]),
                Rule::DeleteRenameReference,
            );
        }
    }

    #[test]
    fn body_write_never_conflicts_with_read() {
        let g = shop();
        let a = intent("A", &[(CHARGE, ChangeKind::Body)], &[]);
        let b = intent("B", &[(REFUND, ChangeKind::Body)], &[CHARGE]);
        assert_eq!(verdict(&g, &a, &b), Verdict::Admit);
        assert_eq!(verdict(&g, &b, &a), Verdict::Admit);
    }

    #[test]
    fn different_functions_run_in_parallel() {
        let g = shop();
        let a = intent("A", &[(CHARGE, ChangeKind::Body)], &[]);
        let b = intent("B", &[(REFUND, ChangeKind::Contract)], &[]);
        assert_eq!(verdict(&g, &a, &b), Verdict::Admit);
    }

    #[test]
    fn expired_leases_are_ignored() {
        let g = shop();
        let a = intent("A", &[(CHARGE, ChangeKind::Body)], &[]);
        let leases = granted(&g, &a, 1);
        assert!(
            admit(&a, &g, &leases, &Policy::default(), 999)
                .unwrap()
                .is_block()
        );
        assert_eq!(
            admit(&a, &g, &leases, &Policy::default(), 1000).unwrap(),
            Verdict::Admit
        );
    }

    #[test]
    fn closure_respects_hops_and_threshold() {
        let g = shop();
        let c = impact_closure(&g, &[CHARGE.into()], 2, 0.25);
        assert_eq!(c.keys().collect::<Vec<_>>(), [PAY, ROUTE]);
        assert!((c[ROUTE].confidence - 0.9025).abs() < 1e-9);
        assert_eq!(c[ROUTE].path.symbols, [ROUTE, PAY, CHARGE]);
        assert_eq!(impact_closure(&g, &[CHARGE.into()], 3, 0.25).len(), 3);
        assert_eq!(
            impact_closure(&g, &[CHARGE.into()], 3, 0.93)
                .keys()
                .collect::<Vec<_>>(),
            [PAY]
        );
        assert!(impact_closure(&g, &[CHARGE.into()], 0, 0.0).is_empty());
    }

    #[test]
    fn closure_takes_the_strongest_path_even_when_a_weak_one_comes_first() {
        // ROUTE reaches CHARGE directly with 0.3 and through PAY with 0.9 * 0.9.
        let g = G::default()
            .sym(CHARGE)
            .edge(ROUTE, CHARGE, 0.3)
            .edge(PAY, CHARGE, 0.9)
            .edge(ROUTE, PAY, 0.9);
        let c = impact_closure(&g, &[CHARGE.into()], 2, 0.25);
        assert!((c[ROUTE].confidence - 0.81).abs() < 1e-9);
        assert_eq!(c[ROUTE].path.symbols, [ROUTE, PAY, CHARGE]);
        // With one hop only the weak direct edge is available.
        assert!(
            (impact_closure(&g, &[CHARGE.into()], 1, 0.25)[ROUTE].confidence - 0.3).abs() < 1e-9
        );
    }

    /// Two origins reach one symbol with the same confidence: the smaller
    /// origin key wins, whatever order the origins or the edges come in.
    #[test]
    fn equal_confidence_ties_are_decided_by_origin_and_path() {
        let build = |edges: &[(&str, &str, f64)]| {
            edges
                .iter()
                .fold(G::default(), |g, (from, to, c)| g.edge(from, to, *c))
        };
        let edges = [(PAY, CHARGE, 0.5), (PAY, REFUND, 0.5), (MAIN, PAY, 1.0)];
        let reversed: Vec<_> = edges.iter().rev().copied().collect();
        let mut results = Vec::new();
        for g in [build(&edges), build(&reversed)] {
            for origins in [[CHARGE, REFUND], [REFUND, CHARGE]] {
                let origins: Vec<SymbolKey> = origins.iter().map(|s| s.to_string()).collect();
                results.push(impact_closure(&g, &origins, 3, 0.0));
            }
        }
        assert!(results.windows(2).all(|w| w[0] == w[1]));
        let smaller = CHARGE.min(REFUND);
        assert_eq!(results[0][PAY].origin, smaller);
        assert_eq!(results[0][MAIN].origin, smaller);
        assert_eq!(results[0][PAY].confidence, 0.5);
    }

    /// A reader of a symbol inside another intent's impact closure is told,
    /// in both orders, and is not blocked.
    #[test]
    fn a_read_inside_a_closure_warns_and_does_not_block() {
        let g = shop();
        let changer = intent("A", &[(CHARGE, ChangeKind::Contract)], &[]);
        let reader = intent("B", &[(REFUND, ChangeKind::Body)], &[PAY]);
        for (held, new) in [(&changer, &reader), (&reader, &changer)] {
            let Verdict::AdmitWithWarning { reasons } = verdict(&g, held, new) else {
                panic!("expected a warning");
            };
            assert_eq!(reasons.len(), 1);
            assert_eq!(reasons[0].rule, Rule::ClosureRead);
            assert_eq!(reasons[0].symbol, PAY);
            assert!((reasons[0].severity - 0.4 * 0.95).abs() < 1e-9);
            assert_eq!(
                reasons[0].explanation,
                format!("B.reads({PAY}) -> calls -> {CHARGE} <- A.contract")
            );
        }
        // The rule is advisory: it is not a conflict between holds.
        assert!(!modes_conflict((Mode::Read, None), (Mode::Closure, None)));
        // It never blocks: not on a hot symbol, and not when the thresholds
        // are lower than its severity.
        let mut hot = Policy {
            hot_symbols: vec![PAY.into()],
            block_threshold: 0.1,
            warn_threshold: 0.1,
            ..Policy::default()
        };
        for (held, new) in [(&changer, &reader), (&reader, &changer)] {
            let table = granted(&g, held, 1);
            let Verdict::AdmitWithWarning { reasons } = admit(new, &g, &table, &hot, 0).unwrap()
            else {
                panic!("expected a warning on a hot symbol");
            };
            assert!(reasons[0].hot && reasons[0].rule == Rule::ClosureRead);
        }
        hot.weights.closure_read = 0.0;
        let table = granted(&g, &changer, 1);
        assert_eq!(admit(&reader, &g, &table, &hot, 0).unwrap(), Verdict::Admit);
        // Several symbols read in one closure give one warning.
        let wide = intent("B", &[(REFUND, ChangeKind::Body)], &[PAY, MAIN]);
        let Verdict::AdmitWithWarning { reasons } = verdict(&g, &changer, &wide) else {
            panic!("expected a warning");
        };
        assert_eq!(reasons.len(), 1);
        // A weight of zero turns it off; a body change never triggers it.
        let mut quiet = Policy::default();
        quiet.weights.closure_read = 0.0;
        let table = granted(&g, &changer, 1);
        assert_eq!(
            admit(&reader, &g, &table, &quiet, 0).unwrap(),
            Verdict::Admit
        );
        let body = intent("A", &[(CHARGE, ChangeKind::Body)], &[]);
        assert_eq!(verdict(&g, &body, &reader), Verdict::Admit);
    }

    #[test]
    fn closure_survives_cycles() {
        let g = G::default()
            .sym(CHARGE)
            .edge(PAY, CHARGE, 1.0)
            .edge(CHARGE, PAY, 1.0);
        assert_eq!(
            impact_closure(&g, &[CHARGE.into()], 5, 0.0)
                .keys()
                .collect::<Vec<_>>(),
            [PAY]
        );
    }

    #[test]
    fn edge_insertion_order_does_not_change_closure_or_verdict() {
        let edges = [
            (PAY, CHARGE, 0.9),
            (ROUTE, CHARGE, 0.3),
            (ROUTE, PAY, 0.9),
            (MAIN, ROUTE, 0.5),
            (MAIN, PAY, 0.5),
            (REFUND, CHARGE, 0.9),
            (MAIN, REFUND, 0.5),
        ];
        let build = |order: &[usize]| {
            let mut g = G::default().sym(CHARGE).sym(MAIN);
            for &i in order {
                let (f, t, c) = edges[i];
                g = g.edge(f, t, c);
            }
            g
        };
        let a = intent("A", &[(CHARGE, ChangeKind::Contract)], &[]);
        let b = intent("B", &[(MAIN, ChangeKind::Body)], &[]);
        let reference = build(&[0, 1, 2, 3, 4, 5, 6]);
        let want_closure = impact_closure(&reference, &[CHARGE.into()], 2, 0.25);
        let want_verdict = verdict(&reference, &a, &b);
        // MAIN is reached with 0.45 through PAY and through REFUND; the tie
        // must always resolve to the same path.
        assert_eq!(want_closure[MAIN].path.symbols, [MAIN, PAY, CHARGE]);
        for order in [
            [6, 5, 4, 3, 2, 1, 0],
            [3, 6, 0, 5, 1, 4, 2],
            [5, 6, 1, 0, 2, 4, 3],
        ] {
            let g = build(&order);
            assert_eq!(impact_closure(&g, &[CHARGE.into()], 2, 0.25), want_closure);
            assert_eq!(verdict(&g, &a, &b), want_verdict);
        }
    }

    #[test]
    fn low_confidence_paths_warn_instead_of_block() {
        let g = G::default().sym(CHARGE).sym(PAY).edge(PAY, CHARGE, 0.5);
        let a = intent("A", &[(CHARGE, ChangeKind::Contract)], &[]);
        let b = intent("B", &[(PAY, ChangeKind::Body)], &[]);
        let Verdict::AdmitWithWarning { reasons } = verdict(&g, &a, &b) else {
            panic!()
        };
        assert_eq!(reasons[0].rule, Rule::ContractClosure);
        assert!((reasons[0].severity - 0.45).abs() < 1e-9);
    }

    #[test]
    fn hot_symbols_block_at_any_severity() {
        let g = G::default().sym(CHARGE).sym(PAY).edge(PAY, CHARGE, 0.5);
        let a = intent("A", &[(CHARGE, ChangeKind::Contract)], &[]);
        let b = intent("B", &[(PAY, ChangeKind::Body)], &[]);
        let policy = Policy {
            hot_symbols: vec!["*CheckoutController*".into()],
            ..Default::default()
        };
        assert!(
            admit(&b, &g, &granted(&g, &a, 1), &policy, 0)
                .unwrap()
                .is_block()
        );
    }

    #[test]
    fn hits_are_sorted_by_severity_then_symbol_then_token() {
        let g = shop();
        let mut leases = granted(&g, &intent("A", &[(CHARGE, ChangeKind::Contract)], &[]), 7);
        for row in granted(&g, &intent("C", &[(PAY, ChangeKind::Body)], &[]), 3).iter() {
            leases.insert(row.clone());
        }
        for row in granted(&g, &intent("D", &[(PAY, ChangeKind::Body)], &[]), 2).iter() {
            leases.insert(row.clone());
        }
        let b = intent(
            "B",
            &[(PAY, ChangeKind::Body), (CHARGE, ChangeKind::Body)],
            &[],
        );
        let Verdict::Block { conflicts, .. } =
            admit(&b, &g, &leases, &Policy::default(), 0).unwrap()
        else {
            panic!()
        };
        let order: Vec<(&str, u64, Rule)> = conflicts
            .iter()
            .map(|h| (h.symbol.as_str(), h.fencing_token, h.rule))
            .collect();
        assert_eq!(
            order,
            [
                (PAY, 2, Rule::WriteWrite),
                (PAY, 3, Rule::WriteWrite),
                (CHARGE, 7, Rule::WriteWrite),
                (PAY, 7, Rule::ContractClosure),
            ]
        );
    }

    #[test]
    fn unresolved_patterns() {
        let g = shop();
        let p = Policy::default();
        let missing = "kotlin:shop.Missing";
        let err = plan(&intent("A", &[(missing, ChangeKind::Body)], &[]), &g, &p).unwrap_err();
        assert_eq!(
            err,
            PlanError::Unresolved {
                role: "write",
                pattern: missing.into()
            }
        );
        let err = plan(&intent("A", &[], &[missing]), &g, &p).unwrap_err();
        assert_eq!(
            err,
            PlanError::Unresolved {
                role: "read",
                pattern: missing.into()
            }
        );
        assert_eq!(plan(&intent("A", &[], &[]), &g, &p), Err(PlanError::Empty));

        // `add` keeps the literal key, and the intent may read what it adds.
        let r = plan(
            &intent("A", &[("flyway:12", ChangeKind::Add)], &["flyway:12"]),
            &g,
            &p,
        )
        .unwrap();
        assert_eq!(r.writes.get("flyway:12"), Some(&ChangeKind::Add));
        assert!(r.reads.is_empty());
        let again = intent("B", &[("flyway:12", ChangeKind::Add)], &[]);
        let held = LeaseTable::from_rows(r.lease_rows("l", 1, 1000));
        assert_eq!(
            blocking_rule(&admit(&again, &g, &held, &p, 0).unwrap()),
            Rule::WriteWrite
        );
    }

    #[test]
    fn containers_expand_and_keep_their_key() {
        let file = "file:src/OrderService.kt";
        let g = shop().sym(file).inside(file, CHARGE).inside(file, REFUND);
        let r = plan(
            &intent("A", &[(file, ChangeKind::Body)], &[]),
            &g,
            &Policy::default(),
        )
        .unwrap();
        assert_eq!(r.writes.keys().collect::<Vec<_>>(), [file, CHARGE, REFUND]);
        // The stronger change kind wins when a symbol is declared twice.
        let r = plan(
            &intent(
                "A",
                &[(file, ChangeKind::Body), (CHARGE, ChangeKind::Contract)],
                &[],
            ),
            &g,
            &Policy::default(),
        )
        .unwrap();
        assert_eq!(r.writes[CHARGE], ChangeKind::Contract);
        assert_eq!(r.writes[REFUND], ChangeKind::Body);
        assert!(r.closure.contains_key(PAY));
    }

    #[test]
    fn modes_conflict_matrix() {
        let wb = (Mode::WriteBody, Some(ChangeKind::Body));
        let wc = (Mode::WriteContract, Some(ChangeKind::Contract));
        let rd = (Mode::Read, None);
        let cl = (Mode::Closure, None);
        let ins = (Mode::Inside, None);
        assert!(modes_conflict(wb, wb) && modes_conflict(wb, wc) && modes_conflict(wc, wc));
        assert!(!modes_conflict(wb, rd) && !modes_conflict(rd, wb));
        assert!(modes_conflict(wc, rd) && modes_conflict(rd, wc));
        assert!(modes_conflict(wb, cl) && modes_conflict(cl, wc));
        assert!(!modes_conflict(rd, rd) && !modes_conflict(rd, cl) && !modes_conflict(cl, cl));
        assert!(modes_conflict(ins, wb) && modes_conflict(wb, ins));
        assert!(modes_conflict(ins, wc) && modes_conflict(wc, ins));
        for other in [ins, rd, cl] {
            assert!(!modes_conflict(ins, other) && !modes_conflict(other, ins));
        }
        assert_eq!(Mode::parse(Mode::Inside.as_str()), Some(Mode::Inside));
    }

    const SERVICE: &str = "kotlin:shop.OrderService";
    const SERVICE_KT: &str = "file:src/OrderService.kt";

    /// The shop with CHARGE and REFUND inside the class, inside its file.
    fn nested() -> G {
        shop()
            .sym(SERVICE_KT)
            .sym(SERVICE)
            .inside(SERVICE_KT, SERVICE)
            .inside(SERVICE, CHARGE)
            .inside(SERVICE, REFUND)
    }

    /// A member added to a class another lease writes as a whole, or to the
    /// file of that class, is not in the other lease's expansion; the
    /// containers it is added to are. Blocks whichever comes second, for
    /// every write kind of the container.
    #[test]
    fn adding_a_member_inside_a_held_file_or_class_blocks_both_ways() {
        let g = nested();
        let new = "kotlin:shop.OrderService#void(Money)";
        let add = intent("B", &[(new, ChangeKind::Add)], &[]);
        let planned = plan(&add, &g, &Policy::default()).unwrap();
        assert_eq!(
            planned.inside.iter().collect::<Vec<_>>(),
            [SERVICE_KT, SERVICE]
        );
        for container in [SERVICE_KT, SERVICE] {
            for change in [ChangeKind::Body, ChangeKind::Contract, ChangeKind::Delete] {
                let held = intent("A", &[(container, change)], &[]);
                for (first, second) in [(&held, &add), (&add, &held)] {
                    let Verdict::Block { conflicts, .. } = verdict(&g, first, second) else {
                        panic!("{container} {change:?}: expected a block");
                    };
                    let hit = &conflicts[0];
                    assert_eq!(hit.rule, Rule::WriteWrite);
                    assert!(hit.symbol == SERVICE_KT || hit.symbol == SERVICE);
                    assert_eq!((hit.confidence, hit.severity), (1.0, 1.0));
                }
            }
        }
        let Verdict::Block { conflicts, .. } =
            verdict(&g, &intent("A", &[(SERVICE, ChangeKind::Body)], &[]), &add)
        else {
            panic!()
        };
        assert_eq!(
            conflicts[0].explanation,
            format!("B.writes(inside {SERVICE}) <-> A.writes({SERVICE})")
        );
    }

    /// The same for a member that exists in the graph but not in the
    /// held lease: it became visible after that lease was planned.
    #[test]
    fn a_member_unknown_when_the_class_was_held_is_still_covered() {
        let before = shop().sym(SERVICE).inside(SERVICE, CHARGE);
        let after = nested();
        let held = plan(
            &intent("A", &[(SERVICE, ChangeKind::Body)], &[]),
            &before,
            &Policy::default(),
        )
        .unwrap();
        assert!(!held.writes.contains_key(REFUND));
        let table = LeaseTable::from_rows(held.lease_rows("lease-1", 1, 1000));
        let b = intent("B", &[(REFUND, ChangeKind::Body)], &[]);
        let v = admit(&b, &after, &table, &Policy::default(), 0).unwrap();
        assert_eq!(blocking_rule(&v), Rule::WriteWrite);
    }

    /// Two writers of members of one class (or one file) hold the same
    /// containers and still run in parallel; so does a reader of the class.
    #[test]
    fn writes_to_sibling_members_run_in_parallel() {
        let g = nested();
        let a = intent("A", &[(CHARGE, ChangeKind::Contract)], &[]);
        let b = intent("B", &[(REFUND, ChangeKind::Body)], &[]);
        let c = intent(
            "C",
            &[("kotlin:shop.OrderService#void(Money)", ChangeKind::Add)],
            &[],
        );
        for (x, y) in [(&a, &b), (&b, &a), (&a, &c), (&c, &b)] {
            assert_eq!(verdict(&g, x, y), Verdict::Admit);
        }
        let reader = intent("R", &[(PAY, ChangeKind::Body)], &[SERVICE]);
        assert_eq!(verdict(&g, &b, &reader), Verdict::Admit);
        assert_eq!(verdict(&g, &reader, &b), Verdict::Admit);
        // A container the intent writes itself is not also held inside.
        let r = plan(
            &intent("A", &[(SERVICE, ChangeKind::Body)], &[]),
            &g,
            &Policy::default(),
        )
        .unwrap();
        assert_eq!(r.inside.iter().collect::<Vec<_>>(), [SERVICE_KT]);
    }

    #[test]
    fn intent_matches_the_documented_payload() {
        let json = r#"{
          "agent": "claude-code#impl-2", "base": "a1b2c3d",
          "description": "Add idempotency key to charge flow",
          "writes": [
            {"symbol": "kotlin:com.shop.OrderService#charge", "change": "contract"},
            {"symbol": "kotlin:com.shop.IdempotencyStore", "change": "add"}
          ],
          "reads": ["kotlin:com.shop.PaymentGateway#authorize"],
          "ttl_seconds": 1800
        }"#;
        let i: Intent = serde_json::from_str(json).unwrap();
        assert_eq!(i.writes[0].change, ChangeKind::Contract);
        assert_eq!(i.writes[1].change, ChangeKind::Add);
        assert!(!i.queue);
        let v = serde_json::to_value(Verdict::Admit).unwrap();
        assert_eq!(v["verdict"], "admit");
        let r = ResolvedIntent {
            agent: "a".into(),
            ..Default::default()
        };
        let back: ResolvedIntent =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back, r);
    }
}
