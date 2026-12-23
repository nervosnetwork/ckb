//! Reconstruct projections from fixture facts after complete owner transitions.
//! The matrix exercises Store directly; planner sequences exercise its producers.
use crate::{
    core::{
        entry::{
            Accepted, AcceptedResolution, Aggregate, Amount, Entry, Error, Phase, Premises,
            RecoveryTriggers, RemoteOrigin, Source, Status, VerifiedScripts, hash_key,
        },
        limits::OwnerUsage,
        ranks::EvictionKey,
        state::OwnerEdit,
        store::Store,
    },
    tests::common::{
        policy::{Admission, commit_admission, commit_verified},
        store::{
            commit_pairs, delete, entry, insert, store, store_with_pipeline_limit,
            verification_fixture,
        },
        txs::{config, op_keys, output_tx, spend},
    },
};
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{
        Capacity, TransactionView,
        cell::{CellMeta, ResolvedTransaction},
    },
    packed::{Byte32, OutPoint, ProposalShortId},
    prelude::*,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

#[path = "state_sequences.rs"]
mod sequences;

impl crate::core::state::ReaderSet {
    fn is_empty(&self) -> bool {
        match self {
            Self::One(_) => false,
            Self::Many(set) => set.is_empty(),
        }
    }
}

#[test]
fn invalid_entry_metric_sample_preserves_the_previous_export_and_service_liveness() {
    use crate::tests::entry_metrics::exported_entries;

    ckb_metrics::METRICS_SERVICE_ENABLED.set(true).unwrap();
    let s = store();
    let hash = s.accept_pending(output_tx(31_300));
    s.publish_metrics();
    assert_eq!(exported_entries(), [1, 0, 0]);
    for (gap, proposed) in [(2, 0), (0, 2), (1, 1)] {
        {
            let mut st = s.state_write();
            (st.gap_count, st.proposed_count) = (gap, proposed);
        }
        s.publish_metrics();
        assert_eq!(exported_entries(), [1, 0, 0]);
        assert!(!s.is_faulted() && !s.is_stopped());
    }
    {
        let mut st = s.state_write();
        (st.gap_count, st.proposed_count) = (0, 0);
    }
    delete(&s, s.must_owner(&hash)).unwrap();
    s.publish_metrics();
    assert_eq!(exported_entries(), [0, 0, 0]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Resolve,
    Verify,
    Waiting,
    HistoryAll,
    HistoryAny,
    Pending,
    Gap,
    Proposed,
}

impl Shape {
    const ALL: [Self; 8] = [
        Self::Resolve,
        Self::Verify,
        Self::Waiting,
        Self::HistoryAll,
        Self::HistoryAny,
        Self::Pending,
        Self::Gap,
        Self::Proposed,
    ];

    fn accepted(self) -> bool {
        matches!(self, Self::Pending | Self::Gap | Self::Proposed)
    }

    fn history(self) -> bool {
        matches!(self, Self::HistoryAll | Self::HistoryAny)
    }
}

#[derive(Clone, Copy, Debug)]
struct Origin {
    source: Source,
    peer: Option<PeerIndex>,
    deadline: Option<Instant>,
}

impl Origin {
    fn trusted(source: Source) -> Self {
        Self {
            source,
            peer: None,
            deadline: None,
        }
    }

    fn all() -> [Self; 7] {
        let early = Instant::now() + Duration::from_secs(60);
        let late = early + Duration::from_secs(60);
        let remote = |peer: PeerIndex, deadline| Self {
            source: Source::Remote {
                origin: RemoteOrigin { peer, deadline },
                cycles: Some(1),
            },
            peer: Some(peer),
            deadline: Some(deadline),
        };
        [
            Self::trusted(Source::Local),
            Self::trusted(Source::Recovery),
            Self::trusted(Source::Proposal { remote: None }),
            remote(1.into(), early),
            remote(1.into(), late),
            remote(2.into(), late),
            Self {
                source: Source::Proposal {
                    remote: Some(RemoteOrigin {
                        peer: 1.into(),
                        deadline: early,
                    }),
                },
                peer: Some(1.into()),
                deadline: Some(early),
            },
        ]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ExpectedRelation {
    Spender(OutPoint),
    CellDep(OutPoint),
    Child(Byte32),
    Waiter(OutPoint),
}

struct Fixture {
    parent: TransactionView,
    transaction: TransactionView,
    input: OutPoint,
    dependency: OutPoint,
    resolved: Arc<ResolvedTransaction>,
}

impl Fixture {
    fn new() -> Self {
        let parent = output_tx(30_000);
        let input = OutPoint::new(parent.hash(), 0);
        let dependency = OutPoint::new(Byte32::new([0x51; 32]), 0);
        let transaction = spend(
            30_001,
            std::slice::from_ref(&input),
            &[input.clone(), dependency.clone(), dependency.clone()],
        )
        .as_advanced_builder()
        .header_dep(Byte32::new([0x52; 32]))
        .build();
        let cell = |point| CellMeta {
            out_point: point,
            ..CellMeta::default()
        };
        let resolved = Arc::new(ResolvedTransaction {
            transaction: transaction.clone(),
            resolved_inputs: vec![cell(input.clone())],
            resolved_cell_deps: vec![
                cell(input.clone()),
                cell(dependency.clone()),
                cell(dependency.clone()),
            ],
            resolved_dep_groups: Vec::new(),
        });
        Self {
            parent,
            transaction,
            input,
            dependency,
            resolved,
        }
    }

    fn owner(
        &self,
        s: &Store,
        original: &Entry,
        shape: Shape,
        origin: Origin,
        timestamp: u64,
    ) -> Arc<Entry> {
        let phase = match shape {
            Shape::Resolve => Phase::Resolve,
            Shape::Verify => Phase::Verify(Arc::clone(
                verification_fixture(s, original, 11, 19, Status::Pending).resolved(),
            )),
            Shape::Waiting => Phase::Waiting(op_keys([self.dependency.clone()])),
            Shape::HistoryAll | Shape::HistoryAny => {
                let keys = op_keys([self.input.clone(), self.dependency.clone()]);
                Phase::Replaced(if shape == Shape::HistoryAll {
                    RecoveryTriggers::BlockedDependencies(keys)
                } else {
                    RecoveryTriggers::RetryInputs(keys)
                })
            }
            Shape::Pending | Shape::Gap | Shape::Proposed => Phase::Accepted(Accepted {
                resolution: AcceptedResolution::from_resolved(&self.resolved),
                scripts: VerifiedScripts::Fixture(19),
                fee: Capacity::shannons(11),
                size: self.transaction.data().serialized_size_in_block(),
                timestamp,
                parents: BTreeSet::from([hash_key(&self.parent.hash())]),
                context_sensitive: false,
                forced_status: Some(match shape {
                    Shape::Pending => Status::Pending,
                    Shape::Gap => Status::Gap,
                    _ => Status::Proposed,
                }),
            }),
        };
        original.with_source_and_phase(origin.source, phase)
    }

    fn relations(&self, shape: Shape) -> Vec<ExpectedRelation> {
        match shape {
            Shape::Resolve | Shape::Verify => Vec::new(),
            Shape::Waiting => vec![ExpectedRelation::Waiter(self.dependency.clone())],
            Shape::HistoryAll | Shape::HistoryAny => vec![
                ExpectedRelation::Waiter(self.input.clone()),
                ExpectedRelation::Waiter(self.dependency.clone()),
            ],
            Shape::Pending | Shape::Gap | Shape::Proposed => vec![
                ExpectedRelation::Spender(self.input.clone()),
                ExpectedRelation::CellDep(self.input.clone()),
                ExpectedRelation::CellDep(self.dependency.clone()),
                ExpectedRelation::Child(self.parent.hash()),
            ],
        }
    }
}

struct Expected {
    owner: Arc<Entry>,
    shape: Shape,
    origin: Origin,
    timestamp: u64,
    relations: Vec<ExpectedRelation>,
}

fn add(total: &mut Amount, amount: Amount) {
    total.items += amount.items;
    total.bytes += amount.bytes;
    total.edges += amount.edges;
    total.serialized += amount.serialized;
    total.cycles += amount.cycles;
}

fn assert_state(store: &Store, expected: &[Expected], wakes: &[OutPoint]) {
    let mut usage = OwnerUsage::default();
    let mut owners: BTreeMap<[u8; 32], Arc<Entry>> = BTreeMap::new();
    let mut proposals: BTreeMap<[u8; ProposalShortId::TOTAL_SIZE], [u8; 32]> = BTreeMap::new();
    let mut deadlines = BTreeSet::new();
    let mut history_by_arrival = BTreeSet::new();
    let mut accepted_times = BTreeSet::new();
    let mut waiting_owners = BTreeSet::new();
    let mut preaccepted_owners = HashSet::new();
    let mut spenders: BTreeMap<OutPoint, [u8; 32]> = BTreeMap::new();
    let mut cell_deps: BTreeMap<OutPoint, BTreeSet<[u8; 32]>> = BTreeMap::new();
    let mut children: BTreeMap<[u8; 32], BTreeSet<[u8; 32]>> = BTreeMap::new();
    let mut waiters: BTreeMap<OutPoint, BTreeSet<[u8; 32]>> = BTreeMap::new();
    let mut peers: BTreeMap<PeerIndex, BTreeSet<[u8; 32]>> = BTreeMap::new();
    let mut eviction_bounds = BTreeSet::new();
    let mut queued = [Vec::new(), Vec::new()];
    let (mut gap, mut proposed) = (0usize, 0usize);

    let snap = store.snapshot().1;
    for exp in expected {
        assert_eq!(exp.owner.source, exp.origin.source, "source identity");
        assert!(
            match (&exp.owner.phase, exp.shape) {
                (Phase::Resolve, Shape::Resolve)
                | (Phase::Verify(_), Shape::Verify)
                | (Phase::Waiting(_), Shape::Waiting)
                | (Phase::Replaced(RecoveryTriggers::BlockedDependencies(_)), Shape::HistoryAll)
                | (Phase::Replaced(RecoveryTriggers::RetryInputs(_)), Shape::HistoryAny) => true,
                (Phase::Accepted(acc), shape) => matches!(
                    (shape, acc.status(&exp.owner.transaction, &snap)),
                    (Shape::Pending, Status::Pending)
                        | (Shape::Gap, Status::Gap)
                        | (Shape::Proposed, Status::Proposed)
                ),
                _ => false,
            },
            "unexpected phase for {:?}",
            exp.owner.hash()
        );
        let hash = exp.owner.hash_bytes();
        owners.insert(hash, Arc::clone(&exp.owner));
        proposals.insert(exp.owner.proposal().as_slice().try_into().unwrap(), hash);
        let amount = exp.owner.charge();
        if exp.shape.accepted() {
            add(&mut usage.accepted, amount);
            accepted_times.insert((exp.timestamp, hash));
            eviction_bounds.insert(EvictionKey::new(
                exp.owner.accepted().unwrap(),
                exp.owner.arrival,
                hash,
            ));
        } else {
            add(&mut usage.pipeline, amount);
            if exp.shape.history() {
                history_by_arrival.insert((exp.owner.arrival, hash));
                add(&mut usage.history, amount);
            } else {
                preaccepted_owners.insert(hash);
                if let Some(peer) = exp.origin.peer {
                    add(&mut usage.remote, amount);
                    add(usage.peers.entry(peer).or_default(), amount);
                    peers.entry(peer).or_default().insert(hash);
                }
                if let Some(deadline) = exp.origin.deadline {
                    deadlines.insert((deadline, hash));
                }
            }
        }
        match exp.shape {
            Shape::Resolve => queued[0].push(&exp.owner),
            Shape::Verify => queued[1].push(&exp.owner),
            Shape::Waiting => {
                waiting_owners.insert(hash);
            }
            Shape::Gap => gap += 1,
            Shape::Proposed => proposed += 1,
            _ => {}
        }
        for rel in &exp.relations {
            match rel {
                ExpectedRelation::Spender(p) => assert!(spenders.insert(p.clone(), hash).is_none()),
                ExpectedRelation::CellDep(p) => {
                    assert!(cell_deps.entry(p.clone()).or_default().insert(hash))
                }
                ExpectedRelation::Child(p) => {
                    assert!(children.entry(hash_key(p)).or_default().insert(hash))
                }
                ExpectedRelation::Waiter(p) => {
                    assert!(waiters.entry(p.clone()).or_default().insert(hash))
                }
            }
        }
    }

    let state = store.state_read();
    assert_eq!(state.owners.len(), owners.len(), "owner population");
    for (hash, owner) in &owners {
        assert!(Arc::ptr_eq(state.owners.get(hash).unwrap(), owner));
    }
    let actual_proposals: BTreeMap<_, _> = state.proposals.iter().map(|(&k, &v)| (k, v)).collect();
    assert_eq!(actual_proposals, proposals, "proposal index");
    assert_eq!(state.deadlines, deadlines, "deadlines");
    assert_eq!(state.history_by_arrival, history_by_arrival);
    assert_eq!(state.accepted_times, accepted_times, "accepted timestamps");
    assert_eq!(state.waiting_owners, waiting_owners, "waiting owners");
    assert_eq!(
        state
            .preaccepted_owners
            .iter()
            .copied()
            .collect::<HashSet<_>>(),
        preaccepted_owners,
        "preaccepted"
    );
    assert_eq!(
        (state.gap_count, state.proposed_count),
        (gap, proposed),
        "phase counts"
    );
    let actual_spenders: BTreeMap<_, _> = state
        .spenders
        .iter()
        .map(|(k, &v)| (k.to_out_point(), v))
        .collect();
    assert_eq!(actual_spenders, spenders, "spenders");
    let actual_cell_deps: BTreeMap<_, BTreeSet<_>> = state
        .cell_deps
        .iter()
        .map(|(k, r)| {
            assert!(!r.is_empty());
            (k.to_out_point(), r.iter().copied().collect())
        })
        .collect();
    assert_eq!(actual_cell_deps, cell_deps, "cell_deps");
    assert_eq!(
        state.spent_deps_count,
        cell_deps
            .keys()
            .filter(|p| spenders.contains_key(*p))
            .count(),
        "spent_deps_count"
    );
    let actual_children: BTreeMap<_, BTreeSet<_>> = state
        .children
        .iter()
        .map(|(&k, kids)| {
            assert!(!kids.is_empty());
            (k, kids.iter().copied().collect())
        })
        .collect();
    assert_eq!(actual_children, children, "children");

    let (mut actual_waiters, mut actual_wakes) = (BTreeMap::new(), BTreeSet::new());
    for (key, row) in &state.waiters {
        assert!(
            !row.is_empty(),
            "retired wait row {key:?} remains allocated"
        );
        let point = key.to_out_point();
        if let Some(wake) = &row.wake {
            assert!(wake.pass == row.next_pass && wake.after.is_none());
            assert!(actual_wakes.insert(point.clone()));
        }
        assert!(
            actual_waiters
                .insert(point, row.waiters.keys().copied().collect())
                .is_none()
        );
    }
    assert_eq!(actual_waiters, waiters, "waiters");
    assert_eq!(actual_wakes, wakes.iter().cloned().collect(), "wakes");
    assert_eq!(
        state
            .dirty_wakes
            .iter()
            .map(|k| k.to_out_point())
            .collect::<BTreeSet<_>>(),
        actual_wakes,
        "dirty wakes"
    );

    let actual_peers: BTreeMap<_, BTreeSet<_>> = state
        .peer_members
        .iter()
        .map(|(&peer, m)| {
            assert!(!m.is_empty());
            (peer, m.iter().copied().collect())
        })
        .collect();
    assert_eq!(actual_peers, peers, "peer population");
    assert_eq!(state.eviction_bounds, eviction_bounds, "eviction bounds");
    if let Some(start) = state.pending_eviction_start {
        for key in eviction_bounds.range(..start) {
            let o = &owners[&key.hash];
            assert_ne!(
                o.accepted()
                    .unwrap()
                    .status(&o.transaction, &state.snapshot),
                Status::Pending
            );
        }
    }
    let expected_descendants: BTreeMap<_, _> = owners
        .iter()
        .filter(|(h, o)| o.accepted().is_some() && children.contains_key(*h))
        .map(|(&hash, _)| {
            let mut visited = BTreeSet::from([hash]);
            let mut stack = vec![hash];
            while let Some(cur) = stack.pop() {
                if let Some(kids) = children.get(&cur) {
                    for &kid in kids {
                        if visited.insert(kid) {
                            stack.push(kid);
                        }
                    }
                }
            }
            let (mut count, mut bytes, mut cycles, mut fee) = (0usize, 0usize, 0u64, 0u128);
            for m in visited {
                let acc = owners[&m].accepted().unwrap();
                count = count.checked_add(1).unwrap();
                bytes = bytes.checked_add(acc.size).unwrap();
                cycles = cycles.checked_add(acc.scripts.cycles()).unwrap();
                fee = fee.checked_add(u128::from(acc.fee.as_u64())).unwrap();
            }
            (
                hash,
                Aggregate {
                    count,
                    bytes,
                    cycles,
                    fee,
                },
            )
        })
        .collect();
    let actual_descendants: BTreeMap<_, _> =
        state.descendants.iter().map(|(&h, &a)| (h, a)).collect();
    assert_eq!(
        actual_descendants, expected_descendants,
        "descendant aggregates"
    );
    drop(state);

    for (hash, owner) in &owners {
        assert!(Arc::ptr_eq(&store.must_owner(&Byte32::new(*hash)), owner));
    }
    let proposal_ids: Vec<_> = proposals
        .keys()
        .map(|id| ProposalShortId::new(*id))
        .collect();
    let actual_compact: BTreeMap<_, _> = store
        .compact_lookup(&proposal_ids)
        .live
        .into_iter()
        .map(|(id, e)| (id.unpack(), e.hash_bytes()))
        .collect();
    assert_eq!(actual_compact, proposals, "proposal lookup");

    let actual_queues = store.queues_for_test().queued_owners();
    assert_eq!(
        store.queues_for_test().queued_len(),
        queued.iter().map(Vec::len).sum::<usize>(),
        "queue len"
    );
    for (actual, exp) in actual_queues.iter().zip(queued) {
        let mut a: Vec<_> = actual.iter().map(Weak::as_ptr).collect();
        let mut e: Vec<_> = exp.into_iter().map(Arc::as_ptr).collect();
        a.sort_unstable();
        e.sort_unstable();
        assert_eq!(a, e, "queue owner identities");
    }
    assert_eq!(store.owner_usage(), usage, "owner accounting");
    assert!(!store.is_faulted());
}

impl Store {
    /// Reuse the complete projection/account oracle at a quiescent service cut.
    pub(crate) fn assert_empty_for_test(&self) {
        assert_state(self, &[], &[]);
    }
}

#[test]
fn every_phase_and_source_pair_preserves_projections_and_rejects_stale_replay() {
    let store = store_with_pipeline_limit(
        crate::test_support::genesis_snapshot(),
        &config(),
        64_000_000,
    );
    let fixture = Fixture::new();
    let parent = entry(&store, fixture.parent.clone(), Source::Local).with_phase(Phase::Accepted(
        Accepted {
            resolution: AcceptedResolution::from_resolved(&ResolvedTransaction::dummy_resolve(
                fixture.parent.clone(),
            )),
            scripts: VerifiedScripts::Fixture(1),
            fee: Capacity::shannons(1),
            size: fixture.parent.data().serialized_size_in_block(),
            timestamp: 0,
            parents: BTreeSet::new(),
            context_sensitive: false,
            forced_status: Some(Status::Pending),
        },
    ));
    insert(&store, Arc::clone(&parent));
    let base = || Expected {
        owner: Arc::clone(&parent),
        shape: Shape::Pending,
        origin: Origin::trusted(Source::Local),
        timestamp: 0,
        relations: Vec::new(),
    };
    let origins = Origin::all();
    for before_shape in Shape::ALL {
        for before_origin in origins {
            for after_shape in Shape::ALL {
                if before_shape.accepted() && after_shape.accepted() {
                    continue;
                }
                for after_origin in origins {
                    let original = entry(&store, fixture.transaction.clone(), before_origin.source);
                    let before = fixture.owner(&store, &original, before_shape, before_origin, 11);
                    insert(&store, Arc::clone(&before));
                    assert_state(
                        &store,
                        &[
                            base(),
                            Expected {
                                owner: Arc::clone(&before),
                                shape: before_shape,
                                origin: before_origin,
                                timestamp: 11,
                                relations: fixture.relations(before_shape),
                            },
                        ],
                        &[],
                    );
                    let view = store.snapshot().0;
                    let mut premises = Premises::default();
                    store.get(&before.hash(), &mut premises).unwrap();
                    let rev_before = store.state_read().accepted_revision;
                    let after = fixture.owner(&store, &before, after_shape, after_origin, 29);
                    commit_pairs(
                        &store,
                        vec![(Some(Arc::clone(&before)), Some(Arc::clone(&after)))],
                    )
                    .unwrap();
                    let current = || Expected {
                        owner: Arc::clone(&after),
                        shape: after_shape,
                        origin: after_origin,
                        timestamp: 29,
                        relations: fixture.relations(after_shape),
                    };
                    let wakes = if before_shape.accepted() && after_shape == Shape::HistoryAll {
                        vec![fixture.input.clone()]
                    } else {
                        Vec::new()
                    };
                    assert_state(&store, &[base(), current()], &wakes);
                    assert!(
                        matches!(
                            commit_pairs(
                                &store,
                                vec![(Some(Arc::clone(&before)), Some(Arc::clone(&after)))]
                            ),
                            Err(Error::Stale)
                        ),
                        "{before_shape:?}/{before_origin:?} -> {after_shape:?}/{after_origin:?}"
                    );
                    assert!(matches!(
                        store.check_premises(view, &premises),
                        Err(Error::Stale)
                    ));
                    let rev_after = store.state_read().accepted_revision;
                    assert_eq!(
                        rev_after > rev_before,
                        before_shape.accepted() || after_shape.accepted()
                    );
                    assert_state(&store, &[base(), current()], &wakes);
                    delete(&store, after).unwrap();
                    assert_state(&store, &[base()], &[]);
                }
            }
        }
    }
    delete(&store, parent).unwrap();
    assert_state(&store, &[], &[]);
}

#[test]
fn parent_update_enforces_sealed_transitions_conflicts_and_batch_revisions() {
    use crate::tests::common::store::commit_edits;

    let store = store();
    let p1 = store.accept_fee(output_tx(30_100), 10, Status::Pending);
    let p2 = store.accept_fee(output_tx(30_101), 10, Status::Pending);
    let child_tx = spend(30_102, &[OutPoint::new(p1.clone(), 0)], &[]);
    let child = store.accept_fee(child_tx, 20, Status::Pending);
    let orig = store.must_owner(&child);

    // 1. Arbitrary Accepted -> Accepted replacement is rejected by sealed OwnerEdit.
    let mut mutated = orig.accepted().unwrap().clone();
    mutated.fee = Capacity::shannons(99);
    let fake_after = orig.with_phase(Phase::Accepted(mutated));
    assert!(matches!(
        OwnerEdit::replace(Arc::clone(&orig), fake_after),
        Err(Error::Fault("illegal accepted-to-accepted replacement"))
    ));

    // 2. Legal parent updates adjust parents, children, O(1) charge, and detach revision.
    let (rev0, det0) = {
        let st = store.state_read();
        (st.accepted_revision, st.accepted_detach_revision)
    };
    let added_edit = OwnerEdit::update_accepted_parents(
        Arc::clone(&orig),
        BTreeSet::from([hash_key(&p1), hash_key(&p2)]),
    )
    .unwrap();
    commit_edits(&store, vec![added_edit], Vec::new()).unwrap();
    let updated = store.must_owner(&child);
    assert_eq!(
        updated.charge().edges,
        orig.charge().edges + 1,
        "adding one parent adds exactly one edge"
    );
    {
        let st = store.state_read();
        assert_eq!(st.accepted_revision, rev0 + 1);
        assert_eq!(st.accepted_detach_revision, det0 + 1);
        assert!(st.children.contains_key(&hash_key(&p2)));
    }

    // 3. Conflicting spender + UpdateAcceptedParents must fail in BOTH edit orders.
    let rival_tx = spend(30_103, &[OutPoint::new(p1.clone(), 0)], &[]);
    let rival_res = ResolvedTransaction {
        transaction: rival_tx.clone(),
        resolved_inputs: vec![CellMeta {
            out_point: OutPoint::new(p1.clone(), 0),
            ..CellMeta::default()
        }],
        resolved_cell_deps: Vec::new(),
        resolved_dep_groups: Vec::new(),
    };
    let rival =
        entry(&store, rival_tx.clone(), Source::Local).with_phase(Phase::Accepted(Accepted {
            resolution: AcceptedResolution::from_resolved(&rival_res),
            scripts: VerifiedScripts::Fixture(1),
            fee: Capacity::shannons(50),
            size: rival_tx.data().serialized_size_in_block(),
            timestamp: 0,
            parents: BTreeSet::from([hash_key(&p1)]),
            context_sensitive: false,
            forced_status: Some(Status::Pending),
        }));
    for update_first in [true, false] {
        let parent_edit = OwnerEdit::update_accepted_parents(
            Arc::clone(&updated),
            BTreeSet::from([hash_key(&p1)]),
        )
        .unwrap();
        let conflict_edit = OwnerEdit::insert(Arc::clone(&rival));
        let batch = if update_first {
            vec![parent_edit, conflict_edit]
        } else {
            vec![conflict_edit, parent_edit]
        };
        let err =
            store
                .state_read()
                .preflight_edits(&batch, &store.budget.limits, Instant::now(), &[]);
        assert!(
            matches!(err, Err(Error::Fault("multiple accepted spenders"))),
            "update_first={update_first} must reject double spender"
        );
    }

    // 4. Multi-edit batch advances revisions once, and u64::MAX preflight covers UpdateAcceptedParents.
    let (rev1, det1) = {
        let st = store.state_read();
        (st.accepted_revision, st.accepted_detach_revision)
    };
    commit_edits(
        &store,
        vec![
            OwnerEdit::remove(store.must_owner(&p2)),
            OwnerEdit::update_accepted_parents(
                Arc::clone(&updated),
                BTreeSet::from([hash_key(&p1)]),
            )
            .unwrap(),
        ],
        Vec::new(),
    )
    .unwrap();
    {
        let st = store.state_read();
        assert_eq!(st.accepted_revision, rev1 + 1);
        assert_eq!(st.accepted_detach_revision, det1 + 1);
        assert!(!st.children.contains_key(&hash_key(&p2)));
    }
    let after_prune = store.must_owner(&child);
    store.state_write().accepted_detach_revision = u64::MAX;
    let exhausted = commit_edits(
        &store,
        vec![OwnerEdit::update_accepted_parents(after_prune, BTreeSet::new()).unwrap()],
        Vec::new(),
    );
    assert!(matches!(
        exhausted,
        Err(Error::Fault("accepted removal revision"))
    ));
}

#[test]
fn stale_admission_or_removal_and_pending_wake_keys_preserve_the_whole_population() {
    use crate::{
        core::entry::Resolution,
        policy::{ingress, membership},
    };
    use ckb_types::core::FeeRate;

    let cfg = ckb_app_config::TxPoolConfig {
        min_rbf_rate: FeeRate::from_u64(1_000),
        ..config()
    };
    let store =
        store_with_pipeline_limit(crate::test_support::genesis_snapshot(), &cfg, 64_000_000);
    let (local, recovery, remote) = (
        Origin::trusted(Source::Local),
        Origin::trusted(Source::Recovery),
        Origin::all()[3],
    );
    let parent = output_tx(31_000);
    let parent_out = OutPoint::new(parent.hash(), 0);
    let child = spend(31_001, std::slice::from_ref(&parent_out), &[]);
    let child_out = OutPoint::new(child.hash(), 0);
    let grandchild = spend(31_002, std::slice::from_ref(&child_out), &[]);
    let replacement = spend(31_003, std::slice::from_ref(&parent_out), &[]);
    let current = |tx: &TransactionView| store.must_owner(&tx.hash());
    let exp = |tx: &TransactionView, shape, origin, relations| Expected {
        owner: current(tx),
        shape,
        origin,
        timestamp: 0,
        relations,
    };
    let admit = |tx: &TransactionView, origin: Origin, fee| {
        let owner = store
            .owner_of(&tx.hash())
            .unwrap_or_else(|| entry(&store, tx.clone(), origin.source));
        assert!(
            commit_admission(&store, &owner, fee, 19, Status::Pending, &cfg)
                .unwrap()
                .1
                .is_none()
        );
    };

    // 1. Accepting a waited-on parent records `dirty_wakes` before `commit_wake`.
    insert(&store, entry(&store, parent.clone(), local.source));
    insert(&store, entry(&store, child.clone(), remote.source));
    let child_owner = current(&child);
    ingress::ResolutionChange::prepare(
        &child_owner,
        Resolution::Waiting(op_keys([parent_out.clone()]), Premises::default()),
    )
    .unwrap()
    .commit_for_test(&store, &child_owner, store.snapshot().0)
    .unwrap();
    admit(&parent, local, 1_000);
    assert_state(
        &store,
        &[
            exp(&parent, Shape::Pending, local, vec![]),
            exp(
                &child,
                Shape::Waiting,
                remote,
                vec![ExpectedRelation::Waiter(parent_out.clone())],
            ),
        ],
        std::slice::from_ref(&parent_out),
    );
    assert!(crate::tests::common::policy::commit_wake_sync(&store, &mut None).unwrap());

    // 2. Stale `commit_admission` against a superseded owner rejects without mutating state.
    let stale_child = current(&child);
    let stale_verified = verification_fixture(&store, &stale_child, 1_000, 19, Status::Pending);
    ingress::ResolutionChange::prepare(
        &stale_child,
        Resolution::Ready(Arc::clone(stale_verified.resolved())),
    )
    .unwrap()
    .commit_for_test(&store, &stale_child, store.snapshot().0)
    .unwrap();
    assert!(matches!(
        commit_verified(
            &store,
            &stale_child,
            Some(Arc::clone(&stale_child)),
            &stale_verified,
            &cfg,
            Admission::Commit
        ),
        Err(Error::Stale)
    ));
    assert_state(
        &store,
        &[
            exp(&parent, Shape::Pending, local, vec![]),
            exp(&child, Shape::Verify, remote, vec![]),
        ],
        &[],
    );

    // 3. RBF records `dirty_wakes` for detached descendants; stale `commit_removal` rejects cleanly;
    //    removing the replacement wakes history via `parent_out`.
    admit(&child, remote, 1_000);
    admit(&grandchild, local, 1_000);
    let stale_accepted = current(&child);
    admit(&replacement, local, 10_000);
    assert!(matches!(
        membership::commit_removal(&store, &stale_accepted, &cfg, None),
        Err(Error::Stale)
    ));
    assert_state(
        &store,
        &[
            exp(&parent, Shape::Pending, local, vec![]),
            exp(
                &replacement,
                Shape::Pending,
                local,
                vec![
                    ExpectedRelation::Spender(parent_out.clone()),
                    ExpectedRelation::Child(parent.hash()),
                ],
            ),
            exp(
                &child,
                Shape::HistoryAll,
                recovery,
                vec![ExpectedRelation::Waiter(parent_out.clone())],
            ),
            exp(
                &grandchild,
                Shape::HistoryAll,
                recovery,
                vec![ExpectedRelation::Waiter(child_out.clone())],
            ),
        ],
        std::slice::from_ref(&child_out),
    );
    assert!(crate::tests::common::policy::commit_wake_sync(&store, &mut None).unwrap());
    membership::commit_removal(&store, &current(&replacement), &cfg, None).unwrap();
    assert_state(
        &store,
        &[
            exp(&parent, Shape::Pending, local, vec![]),
            exp(
                &child,
                Shape::HistoryAll,
                recovery,
                vec![ExpectedRelation::Waiter(parent_out.clone())],
            ),
            exp(
                &grandchild,
                Shape::HistoryAll,
                recovery,
                vec![ExpectedRelation::Waiter(child_out)],
            ),
        ],
        std::slice::from_ref(&parent_out),
    );
}

#[test]
fn accepted_readers_deduplicates_spender_and_multiple_cell_dep_readers() {
    use crate::core::entry::OutPointKey;

    let s = store();
    let shared_parent = s.accept_fee(output_tx(50_100), 10, Status::Pending);
    let shared_point = OutPoint::new(shared_parent, 0);
    let key = OutPointKey::from_out_point(&shared_point);
    let assert_readers = |expected: &[[u8; 32]]| {
        let out: Vec<_> = s.state_read().accepted_readers(&key).collect();
        assert_eq!(out.len(), expected.len());
        assert_eq!(
            out.into_iter().collect::<BTreeSet<_>>(),
            expected.iter().copied().collect()
        );
    };

    // 1. Multiple cell-dep readers with no spender (`ReaderSet::One` -> `Many`).
    let dep_readers: Vec<_> = (0..6u32)
        .map(|i| {
            hash_key(&s.accept_fee(
                spend(50_110 + i, &[], std::slice::from_ref(&shared_point)),
                10,
                Status::Pending,
            ))
        })
        .collect();
    assert_readers(&dep_readers);

    // 2. Spender distinct from all cell-dep readers.
    let pure_spender = s.accept_fee(
        spend(50_120, std::slice::from_ref(&shared_point), &[]),
        10,
        Status::Pending,
    );
    let mut with_spender = dep_readers.clone();
    with_spender.push(hash_key(&pure_spender));
    assert_readers(&with_spender);

    // 3. Remove pure_spender and add a transaction that is BOTH spender AND cell-dep reader.
    delete(&s, s.must_owner(&pure_spender)).unwrap();
    let dual = s.accept_fee(
        spend(
            50_121,
            std::slice::from_ref(&shared_point),
            std::slice::from_ref(&shared_point),
        ),
        10,
        Status::Pending,
    );
    let mut with_dual = dep_readers;
    with_dual.push(hash_key(&dual));
    assert_readers(&with_dual);
}

#[test]
fn spent_deps_count_stays_exact_beyond_initial_map_capacity() {
    let s = store();
    let readers: Vec<_> = (0..96u32)
        .map(|i| {
            let dep = OutPoint::new(Byte32::new([(i as u8).wrapping_add(1); 32]), i);
            let input = OutPoint::new(Byte32::new([0x80; 32]), i);
            s.accept_fee(spend(60_000 + i, &[input], &[dep]), 100, Status::Proposed)
        })
        .collect();
    assert!(s.state_read().cell_deps.capacity() > 64);
    assert_eq!(s.state_read().spent_deps_count, 0);
    assert!(s.capture_accepted().dependencies.no_spent_deps);

    let spender = s.accept_fee(
        spend(60_500, &[OutPoint::new(Byte32::new([1u8; 32]), 0)], &[]),
        100,
        Status::Proposed,
    );
    assert_eq!(s.state_read().spent_deps_count, 1);
    assert!(!s.capture_accepted().dependencies.no_spent_deps);

    delete(&s, s.must_owner(&spender)).unwrap();
    assert_eq!(s.state_read().spent_deps_count, 0);
    assert!(s.capture_accepted().dependencies.no_spent_deps);

    for hash in readers {
        delete(&s, s.must_owner(&hash)).unwrap();
    }
    assert_eq!(s.state_read().spent_deps_count, 0);
    assert!(s.capture_accepted().dependencies.no_spent_deps);
}
