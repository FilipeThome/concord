use concord_core::{
    ChangeKind, EdgeKind, GraphView, Intent, Policy, Rule, SymbolKey, Verdict, WriteDecl,
};
use concord_store::{
    Coordinator, GraphStore, LeaseState, SqliteGraphStore, SqliteLeaseStore, StoreError,
};
use std::collections::BTreeSet;

const CHARGE: &str = "kotlin:shop.OrderService#charge(Money)";
const REFUND: &str = "kotlin:shop.OrderService#refund(Money)";
const PAY: &str = "kotlin:web.CheckoutController#pay()";

/// CHARGE, REFUND and PAY exist; PAY calls CHARGE.
struct Shop;

impl GraphView for Shop {
    fn resolve(&self, pattern: &str) -> Vec<SymbolKey> {
        [CHARGE, REFUND, PAY]
            .iter()
            .filter(|s| **s == pattern)
            .map(|s| s.to_string())
            .collect()
    }
    fn contained(&self, _: &str) -> Vec<SymbolKey> {
        Vec::new()
    }
    fn dependents(&self, symbol: &str) -> Vec<(SymbolKey, EdgeKind, f64)> {
        if symbol == CHARGE {
            vec![(PAY.into(), EdgeKind::Calls, 0.95)]
        } else {
            Vec::new()
        }
    }
    fn containers(&self, _: &str) -> Vec<SymbolKey> {
        Vec::new()
    }
}

const SERVICE: &str = "kotlin:shop.OrderService";
const VOID: &str = "kotlin:shop.OrderService#void()";
const AUDIT: &str = "kotlin:shop.OrderService#audit()";

/// Shop with CHARGE and REFUND inside the class SERVICE. Members SERVICE
/// does not have yet (VOID, AUDIT) sit in it too.
struct Nested;

impl GraphView for Nested {
    fn resolve(&self, pattern: &str) -> Vec<SymbolKey> {
        if pattern == SERVICE {
            vec![SERVICE.into()]
        } else {
            Shop.resolve(pattern)
        }
    }
    fn contained(&self, symbol: &str) -> Vec<SymbolKey> {
        if symbol == SERVICE {
            vec![CHARGE.into(), REFUND.into()]
        } else {
            Vec::new()
        }
    }
    fn dependents(&self, symbol: &str) -> Vec<(SymbolKey, EdgeKind, f64)> {
        Shop.dependents(symbol)
    }
    fn containers(&self, key: &str) -> Vec<SymbolKey> {
        if key.starts_with("kotlin:shop.OrderService#") {
            vec![SERVICE.into()]
        } else {
            Vec::new()
        }
    }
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
        ttl_seconds: 100,
        queue: false,
    }
}

fn queued(mut i: Intent) -> Intent {
    i.queue = true;
    i
}

fn coordinator() -> Coordinator<SqliteLeaseStore> {
    Coordinator::new(SqliteLeaseStore::in_memory().unwrap())
}

fn keys(symbols: &[&str]) -> BTreeSet<SymbolKey> {
    symbols.iter().map(|s| s.to_string()).collect()
}

const P: fn() -> Policy = Policy::default;

#[test]
fn declare_grants_increasing_tokens_and_blocks_conflicts() {
    let mut c = coordinator();
    let a = c
        .declare(
            &intent("A", &[(CHARGE, ChangeKind::Contract)], &[]),
            "t",
            &Shop,
            &P(),
            0,
        )
        .unwrap();
    assert_eq!(a.verdict, Verdict::Admit);
    assert_eq!(
        (a.fencing_token, a.expires_at, a.state),
        (Some(1), Some(100), Some(LeaseState::Active))
    );

    // B writes a caller of the symbol whose contract A changes.
    let b = c
        .declare(
            &intent("B", &[(PAY, ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &P(),
            1,
        )
        .unwrap();
    let Verdict::Block {
        conflicts,
        estimated_release,
        ..
    } = &b.verdict
    else {
        panic!("{b:?}")
    };
    assert_eq!(conflicts[0].rule, Rule::ContractClosure);
    assert_eq!(conflicts[0].lease_id, a.lease_id.clone().unwrap());
    assert_eq!(
        conflicts[0].explanation,
        format!("B.writes({PAY}) -> calls -> {CHARGE} <- A.contract")
    );
    assert_eq!(*estimated_release, 100);
    assert_eq!((b.lease_id, b.state), (None, None));

    // An unrelated body edit in the same class runs in parallel.
    let d = c
        .declare(
            &intent("D", &[(REFUND, ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &P(),
            2,
        )
        .unwrap();
    assert_eq!((d.verdict, d.fencing_token), (Verdict::Admit, Some(2)));

    let status = c.status(&P(), 3).unwrap();
    assert_eq!(
        status.iter().map(|l| l.agent.as_str()).collect::<Vec<_>>(),
        ["A", "D"]
    );
    assert_eq!(c.referenced_trees().unwrap(), ["t"]);

    let holders = c.holders(&keys(&[PAY]), 3).unwrap();
    assert_eq!(holders.len(), 1);
    assert_eq!(
        (holders[0].agent.as_str(), holders[0].origin.as_deref()),
        ("A", Some(CHARGE))
    );
    assert!((holders[0].confidence - 0.95).abs() < 1e-9);
}

#[test]
fn unresolved_pattern_is_an_error_and_stores_nothing() {
    let mut c = coordinator();
    let err = c
        .declare(
            &intent("A", &[("kotlin:Nope", ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &P(),
            0,
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::Plan(_)), "{err}");
    assert!(c.status(&P(), 0).unwrap().is_empty());
}

#[test]
fn queue_is_fifo_and_tokens_are_assigned_at_grant() {
    let mut c = coordinator();
    let a = c
        .declare(
            &intent("A", &[(CHARGE, ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &P(),
            0,
        )
        .unwrap();
    let b = c
        .declare(
            &queued(intent("B", &[(CHARGE, ChangeKind::Body)], &[])),
            "t",
            &Shop,
            &P(),
            1,
        )
        .unwrap();
    let d = c
        .declare(
            &queued(intent("D", &[(CHARGE, ChangeKind::Body)], &[])),
            "t",
            &Shop,
            &P(),
            2,
        )
        .unwrap();
    assert_eq!((b.state, b.fencing_token), (Some(LeaseState::Queued), None));
    assert!(b.verdict.is_block());
    // Queued intents hold nothing: an unrelated intent is admitted and takes token 2.
    let e = c
        .declare(
            &intent("E", &[(REFUND, ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &P(),
            3,
        )
        .unwrap();
    assert_eq!(e.fencing_token, Some(2));

    let woken = c.release(a.lease_id.as_deref().unwrap(), &P(), 10).unwrap();
    assert_eq!(woken.len(), 1, "only the head of the queue fits");
    assert_eq!(
        (
            woken[0].agent.as_str(),
            woken[0].fencing_token,
            woken[0].expires_at
        ),
        ("B", 3, 110)
    );
    assert_eq!(woken[0].lease_id, b.lease_id.clone().unwrap());

    // Releasing again wakes nobody; releasing B wakes D.
    assert!(
        c.release(a.lease_id.as_deref().unwrap(), &P(), 11)
            .unwrap()
            .is_empty()
    );
    let woken = c.release(b.lease_id.as_deref().unwrap(), &P(), 12).unwrap();
    assert_eq!((woken[0].agent.as_str(), woken[0].fencing_token), ("D", 4));
    assert_eq!(woken[0].lease_id, d.lease_id.unwrap());
    assert!(matches!(
        c.release("no-such-lease", &P(), 13),
        Err(StoreError::NotFound(_))
    ));
}

#[test]
fn expiry_frees_symbols_wakes_the_queue_and_is_final() {
    let mut c = coordinator();
    let a = c
        .declare(
            &intent("A", &[(CHARGE, ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &P(),
            0,
        )
        .unwrap();
    let a_id = a.lease_id.unwrap();
    let mut waiting = queued(intent("B", &[(CHARGE, ChangeKind::Body)], &[]));
    waiting.ttl_seconds = 500;
    let b = c.declare(&waiting, "t", &Shop, &P(), 1).unwrap();
    let mut short = queued(intent("D", &[(CHARGE, ChangeKind::Body)], &[]));
    short.ttl_seconds = 10;
    let d = c.declare(&short, "t", &Shop, &P(), 2).unwrap();

    // Heartbeat extends an active lease.
    assert_eq!(c.heartbeat(&a_id, None, &P(), 50).unwrap(), 150);
    assert_eq!(c.heartbeat(&a_id, Some(20), &P(), 60).unwrap(), 80);

    // At 80 A has expired: B is granted by whichever operation runs next.
    let status = c.status(&P(), 80).unwrap();
    assert_eq!(
        status
            .iter()
            .map(|l| (l.agent.as_str(), l.state))
            .collect::<Vec<_>>(),
        [("B", LeaseState::Active)]
    );
    assert_eq!(status[0].lease_id, b.lease_id.unwrap());
    assert_eq!(status[0].fencing_token, 2);

    // A expired lease is never resurrected; the queued D expired while waiting.
    let err = c.heartbeat(&a_id, None, &P(), 81).unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::NotActive {
                state: "expired",
                ..
            }
        ),
        "{err}"
    );
    let err = c
        .heartbeat(&d.lease_id.unwrap(), None, &P(), 81)
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::NotActive {
                state: "expired",
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(c.lease(&a_id, 81).unwrap().state, LeaseState::Expired);
    assert!(matches!(
        c.heartbeat("no-such-lease", None, &P(), 81),
        Err(StoreError::NotFound(_))
    ));
}

/// Upgrading a write that is already held from `body` to `contract` brings
/// its impact closure into the check: the caller another agent is editing.
#[test]
fn upgrading_a_held_write_checks_its_closure() {
    let mut c = coordinator();
    let declare = |c: &mut Coordinator<SqliteLeaseStore>, i: Intent| {
        c.declare(&i, "t", &Shop, &P(), 0)
            .unwrap()
            .lease_id
            .unwrap()
    };
    let a = declare(&mut c, intent("A", &[(CHARGE, ChangeKind::Body)], &[]));
    declare(&mut c, intent("B", &[(PAY, ChangeKind::Body)], &[]));
    let upgrade = [WriteDecl {
        symbol: CHARGE.into(),
        change: ChangeKind::Contract,
    }];
    let out = c.extend(&a, &upgrade, &[], &Shop, &P(), 1).unwrap();
    let Verdict::Block { conflicts, .. } = out.verdict else {
        panic!("expected a block");
    };
    assert_eq!(conflicts[0].rule, Rule::ContractClosure);
    assert_eq!(
        (conflicts[0].symbol.as_str(), conflicts[0].agent.as_str()),
        (PAY, "B")
    );
    // Blocked: the lease still holds the body write only.
    assert_eq!(
        c.lease(&a, 1).unwrap().resolved.writes[CHARGE],
        ChangeKind::Body
    );
}

#[test]
fn extend_checks_only_the_delta_and_keeps_the_token() {
    let mut c = coordinator();
    let a = c
        .declare(
            &intent("A", &[(REFUND, ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &P(),
            0,
        )
        .unwrap();
    let b = c
        .declare(
            &intent("B", &[(PAY, ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &P(),
            0,
        )
        .unwrap();
    let (a_id, b_id) = (a.lease_id.unwrap(), b.lease_id.unwrap());

    // Extending A with a contract change of CHARGE collides with B's caller.
    let delta = [WriteDecl {
        symbol: CHARGE.into(),
        change: ChangeKind::Contract,
    }];
    let out = c.extend(&a_id, &delta, &[], &Shop, &P(), 1).unwrap();
    assert!(out.verdict.is_block());
    assert_eq!(
        c.lease(&a_id, 1).unwrap().resolved.writes.len(),
        1,
        "a blocked extension changes nothing"
    );

    // A read is compatible; A's own symbols never conflict with the delta.
    let out = c
        .extend(&a_id, &[], &[CHARGE.into(), REFUND.into()], &Shop, &P(), 2)
        .unwrap();
    assert_eq!((out.verdict, out.fencing_token), (Verdict::Admit, 1));
    let rec = c.lease(&a_id, 2).unwrap();
    assert_eq!(rec.fencing_token, 1);
    assert!(rec.resolved.reads.contains(CHARGE));
    assert_eq!(rec.intent.reads, [CHARGE, REFUND]);

    // The extension is visible to others: B may not now change CHARGE's contract.
    let out = c.extend(&b_id, &delta, &[], &Shop, &P(), 3).unwrap();
    let Verdict::Block { conflicts, .. } = out.verdict else {
        panic!()
    };
    assert_eq!(conflicts[0].rule, Rule::ContractRead);

    c.release(&a_id, &P(), 4).unwrap();
    let err = c
        .extend(&a_id, &[], &[PAY.into()], &Shop, &P(), 5)
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::NotActive {
                state: "released",
                ..
            }
        ),
        "{err}"
    );
}

#[test]
fn fencing_accepts_compatible_overlap_and_rejects_stale_holders() {
    let mut c = coordinator();
    // Body writer (token 1) and reader (token 2) of the same symbol.
    let w = c
        .declare(
            &intent("W", &[(CHARGE, ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &P(),
            0,
        )
        .unwrap();
    let r = c
        .declare(
            &intent("R", &[(REFUND, ChangeKind::Body)], &[CHARGE]),
            "t",
            &Shop,
            &P(),
            0,
        )
        .unwrap();
    let (w_id, r_id) = (w.lease_id.unwrap(), r.lease_id.unwrap());
    assert_eq!((w.fencing_token, r.fencing_token), (Some(1), Some(2)));
    let symbols = keys(&[CHARGE, REFUND]);
    // W commits only what it declared; R's own write of REFUND is R's.
    c.check_fencing(&w_id, 1, &keys(&[CHARGE]), 10).unwrap();
    c.check_fencing(&r_id, 2, &symbols, 10).unwrap();

    let fencing = |r: Result<(), StoreError>| match r {
        Err(StoreError::Fencing(m)) => m,
        other => panic!("expected a fencing error, got {other:?}"),
    };
    assert!(fencing(c.check_fencing(&w_id, 2, &symbols, 10)).contains("does not match"));
    assert!(fencing(c.check_fencing("ghost", 1, &symbols, 10)).contains("unknown lease"));

    // W pauses past its expiry; a new writer takes the symbol. W's old token
    // is refused even though W presents the right number.
    let n = c
        .declare(
            &intent("N", &[(CHARGE, ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &P(),
            100,
        )
        .unwrap();
    assert_eq!(n.fencing_token, Some(3));
    assert!(fencing(c.check_fencing(&w_id, 1, &symbols, 101)).contains("expired"));
    c.check_fencing(n.lease_id.as_deref().unwrap(), 3, &symbols, 101)
        .unwrap();

    // A released lease is refused too.
    c.release(n.lease_id.as_deref().unwrap(), &P(), 102)
        .unwrap();
    assert!(
        fencing(c.check_fencing(n.lease_id.as_deref().unwrap(), 3, &symbols, 103))
            .contains("released")
    );
}

#[test]
fn fencing_rejects_an_older_token_under_a_newer_conflicting_lease() {
    // A warn-level overlap lets two conflicting leases coexist; the older
    // token must then lose on the shared symbol.
    let lenient = Policy {
        block_threshold: 1.0,
        warn_threshold: 0.1,
        ..Policy::default()
    };
    let mut c = coordinator();
    let a = c
        .declare(
            &intent("A", &[(PAY, ChangeKind::Body)], &[]),
            "t",
            &Shop,
            &lenient,
            0,
        )
        .unwrap();
    let b = c
        .declare(
            &intent("B", &[(CHARGE, ChangeKind::Contract)], &[]),
            "t",
            &Shop,
            &lenient,
            0,
        )
        .unwrap();
    assert!(matches!(b.verdict, Verdict::AdmitWithWarning { .. }));
    let err = c
        .check_fencing(a.lease_id.as_deref().unwrap(), 1, &keys(&[PAY]), 1)
        .unwrap_err();
    assert!(err.to_string().contains("held by newer lease"), "{err}");
    c.check_fencing(b.lease_id.as_deref().unwrap(), 2, &keys(&[CHARGE, PAY]), 1)
        .unwrap();
}

/// A queued write of a whole class waits for a member added inside it, and
/// a queued `add` inside a class waits for the writer of that class.
#[test]
fn the_queue_wakes_across_a_class_and_the_members_added_inside_it() {
    let mut c = coordinator();
    let declare = |c: &mut Coordinator<SqliteLeaseStore>, i: Intent, now: i64| {
        c.declare(&i, "t", &Nested, &P(), now).unwrap()
    };
    let a = declare(&mut c, intent("A", &[(SERVICE, ChangeKind::Body)], &[]), 0);
    let b = declare(
        &mut c,
        queued(intent("B", &[(VOID, ChangeKind::Add)], &[])),
        1,
    );
    let Verdict::Block { conflicts, .. } = &b.verdict else {
        panic!("expected a block");
    };
    assert_eq!(
        (conflicts[0].rule, conflicts[0].symbol.as_str()),
        (Rule::WriteWrite, SERVICE)
    );
    // A sibling member of B's runs beside B once A is gone.
    let woken = c.release(a.lease_id.as_deref().unwrap(), &P(), 2).unwrap();
    assert_eq!(woken.len(), 1);
    assert_eq!(woken[0].lease_id, b.lease_id.clone().unwrap());
    let sibling = declare(&mut c, intent("S", &[(CHARGE, ChangeKind::Body)], &[]), 3);
    assert_eq!(sibling.verdict, Verdict::Admit);
    c.release(sibling.lease_id.as_deref().unwrap(), &P(), 4)
        .unwrap();

    let d = declare(
        &mut c,
        queued(intent("D", &[(SERVICE, ChangeKind::Body)], &[])),
        5,
    );
    assert_eq!(d.state, Some(LeaseState::Queued));
    let woken = c.release(b.lease_id.as_deref().unwrap(), &P(), 6).unwrap();
    assert_eq!(woken.len(), 1);
    assert_eq!(woken[0].lease_id, d.lease_id.unwrap());
}

/// Holds inside a class meet a write of the class at the commit gate in
/// both orders; writers of two members, and a commit that changes a class
/// it does not hold, do not.
#[test]
fn fencing_checks_inside_holds_against_writes_of_their_container() {
    // Write-write only warns, so the conflicting leases can coexist.
    let mut lenient = Policy::default();
    lenient.weights.write_write = 0.5;
    let mut c = coordinator();
    let declare = |c: &mut Coordinator<SqliteLeaseStore>, i: Intent| {
        let out = c.declare(&i, "t", &Nested, &lenient, 0).unwrap();
        (out.lease_id.unwrap(), out.fencing_token.unwrap())
    };
    let fencing = |c: &mut Coordinator<SqliteLeaseStore>, lease: &(String, u64), s: &[&str]| {
        c.check_fencing(&lease.0, lease.1, &keys(s), 1)
    };
    let other = declare(&mut c, intent("X", &[(PAY, ChangeKind::Body)], &[]));
    let charge = declare(&mut c, intent("A", &[(CHARGE, ChangeKind::Body)], &[]));
    let added = declare(&mut c, intent("B", &[(VOID, ChangeKind::Add)], &[]));
    // X changes SERVICE without holding it; its members are checked instead.
    fencing(&mut c, &other, &[PAY, SERVICE]).unwrap();
    // Two members of one class.
    fencing(&mut c, &charge, &[CHARGE, SERVICE]).unwrap();

    let class = declare(&mut c, intent("C", &[(SERVICE, ChangeKind::Body)], &[]));
    let later = declare(&mut c, intent("D", &[(AUDIT, ChangeKind::Add)], &[]));
    assert_eq!((added.1, class.1, later.1), (3, 4, 5));
    // B's add inside SERVICE, under the newer writer of SERVICE.
    let err = fencing(&mut c, &added, &[VOID, SERVICE]).unwrap_err();
    assert!(err.to_string().contains(&class.0), "{err}");
    // C's write of SERVICE, under the newer add inside it.
    let err = fencing(&mut c, &class, &[SERVICE]).unwrap_err();
    assert!(err.to_string().contains(&later.0), "{err}");
    // D is the newest lease: nothing newer can reject it.
    fencing(&mut c, &later, &[AUDIT, SERVICE]).unwrap();
}

#[test]
fn check_and_grant_are_atomic_across_connections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".concord").join("leases.db");
    SqliteLeaseStore::open(&path).unwrap();
    let handles: Vec<_> = (0..8)
        .map(|n| {
            let path = path.clone();
            std::thread::spawn(move || {
                let mut c = Coordinator::new(SqliteLeaseStore::open(&path).unwrap());
                let i = intent(&format!("agent-{n}"), &[(CHARGE, ChangeKind::Body)], &[]);
                c.declare(&i, "t", &Shop, &Policy::default(), 0).unwrap()
            })
        })
        .collect();
    let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(
        outcomes.iter().filter(|o| !o.verdict.is_block()).count(),
        1,
        "exactly one writer wins"
    );
    assert_eq!(
        outcomes
            .iter()
            .filter_map(|o| o.fencing_token)
            .collect::<Vec<_>>(),
        [1]
    );

    // The table survives reopening.
    let mut c = Coordinator::new(SqliteLeaseStore::open(&path).unwrap());
    assert_eq!(c.status(&Policy::default(), 1).unwrap().len(), 1);
}

#[test]
fn graph_store_is_a_plain_byte_cache() {
    let mut s = SqliteGraphStore::in_memory().unwrap();
    assert_eq!(s.get("snap/1/a").unwrap(), None);
    s.put("snap/1/a", b"one").unwrap();
    s.put("snap/1/b", &[0, 255, 7]).unwrap();
    s.put("snap%", b"x").unwrap();
    s.put("facts/k/1/a", b"f").unwrap();
    s.put("snap/1/a", b"two").unwrap();
    assert_eq!(s.get("snap/1/a").unwrap().as_deref(), Some(&b"two"[..]));
    assert_eq!(
        s.get("snap/1/b").unwrap().as_deref(),
        Some(&[0u8, 255, 7][..])
    );
    assert_eq!(s.keys("snap/").unwrap(), ["snap/1/a", "snap/1/b"]);
    s.delete("snap/1/a").unwrap();
    assert_eq!(s.keys("snap").unwrap(), ["snap%", "snap/1/b"]);
}
