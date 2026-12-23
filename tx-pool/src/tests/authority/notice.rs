use super::*;
use crate::{
    RecentReject,
    authority::{
        model::{Phase, RemoteOrigin, Source, Status},
        relay::RelayReceiver,
        tests::common::*,
    },
    callback::{CallbackEvent, Callbacks},
    constants::MAX_TX_POOL_REJECT_DESCRIPTION_BYTES,
    error::Reject,
    service::TxVerificationResult,
    test_support::DummyTxPoolNetwork,
};
use ckb_fee_estimator::FeeEstimator;
use ckb_jsonrpc_types::PoolTransactionReject;
use std::{
    future::Future,
    sync::atomic::AtomicUsize,
    task::Poll,
    time::{Duration, Instant},
};

struct OutboxQuotaHold {
    outbox: Arc<Outbox>,
    class: Class,
    charge: Charge,
}

impl Drop for OutboxQuotaHold {
    fn drop(&mut self) {
        let mut state = self.outbox.state.lock();
        for quota in state.budget.charged_by(self.class) {
            quota.used = quota.used.sub(self.charge).unwrap();
        }
        drop(state);
        self.outbox.room.notify_waiters();
    }
}

impl Effect {
    pub(in crate::authority) fn accepted(
        entry: crate::component::entry::TxEntrySnapshot,
        status: Status,
        peer: Option<ckb_network::PeerIndex>,
    ) -> Self {
        let hash = compact_packed(&entry.transaction.hash());
        Self::accepted_with_hash(entry, hash, status, peer)
    }

    pub(in crate::authority) fn relay(result: TxVerificationResult) -> Self {
        Self::Relay(result)
    }
}

impl Outbox {
    pub(in crate::authority) fn idle_for_test(&self) -> bool {
        let state = self.state.lock();
        let b = &state.budget;
        state.queue.is_empty()
            && state.pending.is_empty()
            && [b.remote.used, b.ordinary.used, b.total.used]
                .into_iter()
                .all(|c| c.items == 0 && c.bytes == 0)
    }

    pub(in crate::authority) fn drain_for_test(&self) {
        let mut state = self.state.lock();
        while let Some(batch) = state.queue.pop_front() {
            self.release(&batch, &mut state);
        }
        state.pending.clear();
        drop(state);
        self.room.notify_waiters();
    }

    pub(in crate::authority) fn hold_quota_for_test(
        self: &Arc<Self>,
        class: Class,
    ) -> impl Drop + use<> {
        let charge = Charge { items: 1, bytes: 1 };
        let mut state = self.state.lock();
        state.reserve_quota(charge, class).unwrap();
        OutboxQuotaHold {
            outbox: Arc::clone(self),
            class,
            charge,
        }
    }

    pub(in crate::authority) fn exhaust_quota_for_test(
        self: &Arc<Self>,
        class: Class,
    ) -> impl Drop + use<> {
        let mut state = self.state.lock();
        let remaining_items = state
            .budget
            .charged_by(class)
            .map(|quota| quota.limit.items.saturating_sub(quota.used.items))
            .min()
            .unwrap_or(0);
        let charge = Charge {
            items: remaining_items,
            bytes: 0,
        };
        state.reserve_quota(charge, class).unwrap();
        OutboxQuotaHold {
            outbox: Arc::clone(self),
            class,
            charge,
        }
    }

    fn publish_ready(&self, endpoints: &mut Endpoints) -> Result<bool, Error> {
        Ok(self.drain_ready(endpoints, DrainMode::Background)?.progress)
    }

    pub(in crate::authority) async fn run(
        self: Arc<Self>,
        endpoints: Endpoints,
        signal: CancellationToken,
    ) -> Result<(), Error> {
        {
            let mut publisher = self.publisher.lock();
            if publisher.is_some() {
                return Err(Error::Fault("duplicate notice publisher"));
            }
            *publisher = Some(endpoints);
        }
        let mut shutdown = OnDrop::new({
            let outbox = Arc::clone(&self);
            let signal = signal.clone();
            move || {
                signal.cancel();
                let ep = if let Some(mut p) = outbox.publisher.try_lock() {
                    p.take()
                } else {
                    block_offload(|| outbox.publisher.lock().take())
                };
                drop(ep);
                outbox.publication_failed();
            }
        });
        loop {
            let changed = self.changed.notified();
            if self.try_publish()? {
                continue;
            }
            if self.drained() {
                shutdown.disarm();
                drop(self.publisher.lock().take());
                return Ok(());
            }
            if self.faulted.load(Ordering::SeqCst) {
                return Err(Error::Fault("notice publisher"));
            }
            changed.await;
        }
    }
}

fn fixture_with(
    callbacks: Callbacks,
    recent: Option<Arc<RecentReject>>,
    estimator: FeeEstimator,
) -> (Arc<Outbox>, Endpoints, RelayReceiver) {
    let store = store();
    let (sink, receiver) =
        super::super::relay::production_authority_relay_mailbox(1024, 128).unwrap();
    let endpoints = Endpoints::new(
        Arc::new(DummyTxPoolNetwork),
        sink,
        Arc::new(callbacks),
        recent,
        estimator,
    );
    (Arc::clone(&store.outbox), endpoints, receiver)
}

fn fixture(callbacks: Callbacks) -> (Arc<Outbox>, Endpoints, RelayReceiver) {
    fixture_with(callbacks, None, FeeEstimator::new_dummy())
}

fn installed_outbox(
    callbacks: Callbacks,
    recent: Option<Arc<RecentReject>>,
    estimator: FeeEstimator,
) -> (Arc<Outbox>, RelayReceiver, u64) {
    let (outbox, endpoints, receiver) = fixture_with(callbacks, recent, estimator);
    *outbox.publisher.lock() = Some(endpoints);
    let epoch = outbox.wake_epoch.load(Ordering::SeqCst);
    (outbox, receiver, epoch)
}

fn effect(nonce: u32) -> Effect {
    Effect::Relay(TxVerificationResult::Reject {
        tx_hash: tx(nonce).hash(),
    })
}

fn entry_snap(nonce: u32) -> crate::component::entry::TxEntrySnapshot {
    let s = store();
    let hash = s.accept_pending(output_tx(nonce));
    let owner = s.must_owner(&hash);
    super::super::membership::entry_snapshot(&owner, Default::default()).unwrap()
}

fn callback_effect(nonce: u32) -> Effect {
    Effect::Accepted {
        callback: Box::new(CallbackEvent::Pending(entry_snap(nonce))),
        relay: TxVerificationResult::Reject {
            tx_hash: tx(nonce).hash(),
        },
    }
}

fn append(outbox: &Arc<Outbox>, effects: Vec<Effect>) -> Arc<Batch> {
    outbox.commit(effects, Class::Trusted).unwrap().unwrap()
}

fn poll_pending(future: &mut (impl Future + Unpin)) {
    assert!(poll_now(future).is_pending());
}

#[test]
fn removal_notices_follow_owner_phase_and_origin() {
    let s = store();
    let hash = s.accept_pending(output_tx(9500));
    let accepted = s.must_owner(&hash);
    let origin = RemoteOrigin {
        peer: 7.into(),
        deadline: Instant::now() + Duration::from_secs(60),
    };
    for (source, remote) in [
        (Source::Local, false),
        (Source::Recovery, false),
        (Source::Proposal { remote: None }, false),
        (
            Source::Proposal {
                remote: Some(origin),
            },
            true,
        ),
        (
            Source::Remote {
                origin,
                cycles: Some(1),
            },
            true,
        ),
    ] {
        for was_accepted in [false, true] {
            let phase = if was_accepted {
                accepted.phase.clone()
            } else {
                Phase::Resolve
            };
            let owner = accepted.with_source_and_phase(source, phase);
            let eff = if was_accepted {
                let snap =
                    super::super::membership::entry_snapshot(&owner, Default::default()).unwrap();
                Effect::removed_accepted(&owner, Reject::Expiry(0), snap).unwrap()
            } else {
                Effect::removed_preaccepted(&owner, Reject::Expiry(0)).unwrap()
            };
            assert_eq!(
                eff.relay_result().is_some(),
                was_accepted || remote,
                "{source:?}"
            );
            if let Some(relay) = eff.relay_result() {
                assert!(
                    matches!(relay, TxVerificationResult::Reject { tx_hash } if *tx_hash == hash)
                );
            }
            assert_eq!(eff.callback().is_some(), was_accepted, "{source:?}");
            if let Some(cb) = eff.callback() {
                assert!(
                    matches!(cb, CallbackEvent::Reject(e, Reject::Expiry(0)) if e.transaction.hash() == hash)
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fifo_activation_and_direct_publication_respect_head_and_prefix_bound() {
    // 1. Later activation cannot overtake an unactivated FIFO head.
    {
        let (outbox, endpoints, receiver) = fixture(Callbacks::new());
        let first = append(&outbox, vec![effect(1), effect(2)]);
        let second = append(&outbox, vec![effect(3)]);
        second.activate(&outbox);
        outbox.close();
        let mut publisher = Box::pin(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
        poll_pending(&mut publisher);
        assert!(receiver.try_recv().is_none() && !second.is_published());
        first.activate(&outbox);
        publisher.await.unwrap();
        first.wait(&outbox).await.unwrap();
        second.wait(&outbox).await.unwrap();
        assert_relayed_rejects(&receiver, &[tx(1).hash(), tx(2).hash(), tx(3).hash()]);
        assert!(outbox.drained());
    }

    // 2. Direct publication respects activation FIFO and PUBLISH_BATCH_LIMIT.
    {
        let (outbox, endpoints, receiver) = fixture(Callbacks::new());
        let mut owner = Box::pin(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
        poll_pending(&mut owner);
        let batches: Vec<_> = (0..=PUBLISH_BATCH_LIMIT)
            .map(|i| append(&outbox, vec![effect(1000 + i as u32)]))
            .collect();
        for batch in &batches[1..] {
            batch.activate(&outbox);
        }
        assert!(!outbox.try_publish().unwrap() && receiver.try_recv().is_none());
        batches[0].activate(&outbox);
        assert!(outbox.try_publish().unwrap());
        for (i, b) in batches.iter().enumerate() {
            assert_eq!(b.is_published(), i < PUBLISH_BATCH_LIMIT);
        }
        outbox.close();
        assert!(matches!(poll_now(&mut owner), Poll::Ready(Ok(()))));
        let expected: Vec<_> = (0..=PUBLISH_BATCH_LIMIT)
            .map(|i| tx(1000 + i as u32).hash())
            .collect();
        assert_relayed_rejects(&receiver, &expected);
        assert!(outbox.drained());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cancelling_the_publisher_joins_a_callback_borrowed_by_a_submitter() {
    let mut callbacks = Callbacks::new();
    let gate = CallbackGate::on_pending(&mut callbacks);
    let (outbox, endpoints, receiver) = fixture(callbacks);
    let signal = CancellationToken::new();
    let mut future = Box::pin(Arc::clone(&outbox).run(endpoints, signal.clone()));
    poll_pending(&mut future);
    let (dropping, cancelled) = tokio::sync::oneshot::channel();
    let (ready, started) = tokio::sync::oneshot::channel();
    let owner = tokio::spawn(async move {
        let _owner = future;
        let mut dropping = Some(dropping);
        let _notify = OnDrop::new(move || {
            let _ = dropping.take().unwrap().send(());
        });
        ready.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    started.await.unwrap();
    let (first, second, unfinished) = (
        append(&outbox, vec![callback_effect(1040)]),
        append(&outbox, vec![effect(1041)]),
        append(&outbox, vec![effect(1042)]),
    );
    first.activate(&outbox);
    second.activate(&outbox);
    let borrowed = Arc::clone(&outbox);
    let submitter = tokio::spawn(async move { borrowed.try_publish() });
    gate.wait_entered();
    owner.abort();
    cancelled.await.unwrap();
    let observed = owner.abort_handle();
    let prematurely_finished = tokio::spawn(async move { observed.is_finished() })
        .await
        .unwrap();
    let generation_cancelled = signal.is_cancelled();
    gate.release();
    assert!(generation_cancelled && !prematurely_finished);
    assert!(submitter.await.unwrap().unwrap());
    assert!(owner.await.unwrap_err().is_cancelled());
    assert!(first.is_published() && second.is_published());
    assert!(matches!(
        unfinished.wait(&outbox).await,
        Err(Error::Fault(_))
    ));
    assert_eq!(outbox.state.lock().budget.total.used.items, 1);
    assert_relayed_rejects(&receiver, &[tx(1040).hash(), tx(1041).hash()]);
    assert!(!outbox.drained());
}

#[test]
fn dropping_an_idle_runtime_retires_the_publisher_endpoints() {
    let retained = Arc::new(());
    let released = Arc::downgrade(&retained);
    let mut callbacks = Callbacks::new();
    callbacks.register_pending(Box::new(move |_| {
        let _ = &retained;
    }));
    let (outbox, endpoints, _) = fixture(callbacks);
    let owned = Arc::clone(&outbox);
    let (tx_done, rx_done) = std::sync::mpsc::channel();
    let owner = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut publisher = Box::pin(owned.run(endpoints, CancellationToken::new()));
            poll_pending(&mut publisher);
            tokio::spawn(publisher);
        });
        drop(rt);
        tx_done.send(()).unwrap();
    });
    rx_done.recv_timeout(Duration::from_secs(5)).unwrap();
    owner.join().unwrap();
    assert!(released.upgrade().is_none() && outbox.faulted.load(Ordering::SeqCst));
}

#[test]
fn quota_tiers_preserve_headroom_and_refuse_total_saturation_without_leaks() {
    // 1. Remote saturation preserves Trusted and Critical headroom.
    let (outbox, _, _) = fixture(Callbacks::new());
    let mut remote = 0;
    while let Ok(Some(_)) = outbox.commit(vec![effect(1)], Class::Remote) {
        remote += 1;
    }
    assert_eq!(remote, crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES);
    let mut trusted = 0;
    while let Ok(Some(_)) = outbox.commit(vec![effect(1)], Class::Trusted) {
        trusted += 1;
    }
    assert_eq!(trusted, crate::constants::EFFECT_TRUSTED_HEADROOM_BATCHES);
    outbox
        .commit(vec![Effect::reset()], Class::Critical)
        .unwrap()
        .unwrap();
    assert!(matches!(
        outbox.commit(vec![effect(1)], Class::Critical),
        Err(Error::Full(_))
    ));
    outbox.drain_for_test();
    assert!(outbox.idle_for_test() && !outbox.faulted.load(Ordering::SeqCst));

    // 2. Total saturation refuses Remote without retaining partial charges.
    let (outbox, mut endpoints, _) = fixture(Callbacks::new());
    {
        let mut st = outbox.state.lock();
        st.budget.remote.limit.items = 1;
        st.budget.ordinary.limit.items = 2;
        st.budget.total.limit.items = 3;
    }
    let critical: Vec<_> = (0..3)
        .map(|_| {
            outbox
                .commit(vec![Effect::reset()], Class::Critical)
                .unwrap()
                .unwrap()
        })
        .collect();
    let full_total = outbox.state.lock().budget.total.used;
    assert!(matches!(
        outbox.commit(vec![effect(1)], Class::Remote),
        Err(Error::Full(FullReason::NoticeOutbox))
    ));
    {
        let st = outbox.state.lock();
        assert_eq!(
            (st.budget.remote.used.items, st.budget.remote.used.bytes),
            (0, 0)
        );
        assert_eq!(
            (st.budget.ordinary.used.items, st.budget.ordinary.used.bytes),
            (0, 0)
        );
        assert_eq!(
            (st.budget.total.used.items, st.budget.total.used.bytes),
            (full_total.items, full_total.bytes)
        );
    }
    critical[0].activate(&outbox);
    assert!(outbox.publish_ready(&mut endpoints).unwrap());
    outbox
        .commit(vec![effect(1)], Class::Remote)
        .unwrap()
        .unwrap();
    outbox.drain_for_test();
    assert!(outbox.idle_for_test() && !outbox.faulted.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_rejection_tracks_latest_across_batches_and_within_one_batch() {
    let hash = tx(1).hash();
    let rej = |reason: &str| {
        Effect::rejected(
            &hash,
            Reject::Malformed(reason.into(), String::new()),
            None,
            false,
        )
        .unwrap()
    };
    let expected =
        serde_json::json!({"type": "Malformed", "description": "Malformed second transaction"});

    // 1. Publishing an older batch cannot erase a newer batch's pending rejection.
    let (outbox, endpoints, _) = fixture(Callbacks::new());
    let first = append(&outbox, vec![rej("first")]);
    let second = append(&outbox, vec![rej("second")]);
    first.activate(&outbox);
    let mut publisher = Box::pin(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
    poll_pending(&mut publisher);
    assert!(first.is_published());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&outbox.pending_reject(&hash).unwrap()).unwrap(),
        expected
    );
    second.activate(&outbox);
    outbox.close();
    publisher.await.unwrap();
    assert!(outbox.pending_reject(&hash).is_none());

    // 2. Repeated rejections inside one batch expose the last value until batch completion.
    let (outbox, endpoints, _) = fixture(Callbacks::new());
    let batch = append(&outbox, vec![rej("first"), rej("second")]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&outbox.pending_reject(&hash).unwrap()).unwrap(),
        expected
    );
    batch.activate(&outbox);
    outbox.close();
    Arc::clone(&outbox)
        .run(endpoints, CancellationToken::new())
        .await
        .unwrap();
    assert!(outbox.pending_reject(&hash).is_none() && outbox.drained());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_failure_disables_all_callback_kinds_while_later_relay_drains() {
    let (calls, other_calls) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut callbacks = Callbacks::new();
    let c1 = Arc::clone(&calls);
    callbacks.register_pending(Box::new(move |_| {
        c1.fetch_add(1, Ordering::SeqCst);
        panic!("injected");
    }));
    let (c2, c3) = (Arc::clone(&other_calls), Arc::clone(&other_calls));
    callbacks.register_proposed(Box::new(move |_| {
        c2.fetch_add(1, Ordering::SeqCst);
    }));
    callbacks.register_reject(Box::new(move |_, _| {
        c3.fetch_add(1, Ordering::SeqCst);
    }));

    let (outbox, endpoints, receiver) = fixture(callbacks);
    let snap = entry_snap(33);
    for (nonce, cb) in [
        (1, CallbackEvent::Pending(snap.clone())),
        (2, CallbackEvent::Pending(snap.clone())),
        (3, CallbackEvent::Proposed(snap.clone())),
        (4, CallbackEvent::Reject(snap, Reject::Expiry(0))),
    ] {
        append(
            &outbox,
            vec![Effect::Accepted {
                callback: Box::new(cb),
                relay: TxVerificationResult::Reject {
                    tx_hash: tx(nonce).hash(),
                },
            }],
        )
        .activate(&outbox);
    }
    outbox.close();
    Arc::clone(&outbox)
        .run(endpoints, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        (
            calls.load(Ordering::SeqCst),
            other_calls.load(Ordering::SeqCst)
        ),
        (1, 0)
    );
    assert_relayed_rejects(
        &receiver,
        &[tx(1).hash(), tx(2).hash(), tx(3).hash(), tx(4).hash()],
    );
    assert!(outbox.drained() && !outbox.faulted.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn recent_write_errors_throttle_settle_batches_and_disable_on_unwind() {
    use std::cell::RefCell;

    // 1. State machine throttling & permanent disable on unwind.
    let calls = RefCell::new(Vec::new());
    let mut writes = RecentWrites::default();
    writes.write(|| {
        calls.borrow_mut().push(1);
        Err(ckb_error::OtherError::new("err").into())
    });
    writes.write(|| {
        calls.borrow_mut().push(2);
        Ok(())
    });
    tokio::time::advance(Duration::from_millis(999)).await;
    writes.write(|| {
        calls.borrow_mut().push(3);
        Ok(())
    });
    assert_eq!(*calls.borrow(), [1]);
    tokio::time::advance(Duration::from_millis(1)).await;
    writes.write(|| {
        calls.borrow_mut().push(4);
        Ok(())
    });
    writes.write(|| {
        calls.borrow_mut().push(5);
        Ok(())
    });
    assert_eq!(*calls.borrow(), [1, 4, 5]);
    assert!(matches!(writes, RecentWrites::Available));
    writes.write(|| {
        calls.borrow_mut().push(6);
        panic!("unwind");
    });
    tokio::time::advance(Duration::from_secs(2)).await;
    writes.write(|| {
        calls.borrow_mut().push(7);
        Ok(())
    });
    assert_eq!(*calls.borrow(), [1, 4, 5, 6]);
    assert!(matches!(writes, RecentWrites::Disabled));

    // 2. End-to-end cooldown settles first batch without persisting, then records after cooldown.
    let dir = tempfile::tempdir().unwrap();
    let recent = Arc::new(RecentReject::new(dir.path(), 100, -1).unwrap());
    let (outbox, mut endpoints, receiver) = fixture_with(
        Callbacks::new(),
        Some(Arc::clone(&recent)),
        FeeEstimator::new_dummy(),
    );
    endpoints
        .recent_writes
        .write(|| Err(ckb_error::OtherError::new("err").into()));
    let (h1, h2) = (tx(805).hash(), tx(806).hash());
    let first = append(
        &outbox,
        vec![Effect::rejected(&h1, Reject::Expiry(0), None, true).unwrap()],
    );
    first.activate(&outbox);
    assert!(outbox.pending_reject(&h1).is_some());
    let mut publisher = Box::pin(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
    poll_pending(&mut publisher);
    assert!(
        first.is_published()
            && outbox.pending_reject(&h1).is_none()
            && recent.get(&h1).unwrap().is_none()
    );
    assert_relayed_rejects(&receiver, std::slice::from_ref(&h1));

    tokio::time::advance(Duration::from_secs(1)).await;
    let second = append(
        &outbox,
        vec![Effect::rejected(&h2, Reject::Expiry(0), None, true).unwrap()],
    );
    second.activate(&outbox);
    outbox.close();
    publisher.await.unwrap();
    second.wait(&outbox).await.unwrap();
    assert!(recent.get(&h2).unwrap().is_some() && recent.get(&h1).unwrap().is_none());
    assert!(
        outbox.pending_reject(&h2).is_none()
            && outbox.drained()
            && !outbox.faulted.load(Ordering::SeqCst)
    );
    assert_relayed_rejects(&receiver, std::slice::from_ref(&h2));
}

#[test]
fn rejection_diagnostics_escaping_and_interrupted_verification_preserve_public_contracts() {
    use ckb_error::ErrorKind;
    use ckb_types::core::error::TransactionError;

    // 1. Public shape & bounded owned strings.
    for original in [
        Reject::Verification(TransactionError::InvalidSince { index: 0 }.into()),
        Reject::Verification(
            ckb_script::ScriptError::Other("bounded".to_owned())
                .output_type_script(0)
                .into(),
        ),
        Reject::Verification(ErrorKind::Transaction.because(ErrorKind::Script.other("nested"))),
    ] {
        let expected = original.to_string();
        let public = PoolTransactionReject::try_from(original.clone()).unwrap();
        let bounded = bound_reject_diagnostic(original, MAX_DYNAMIC_REJECT_TEXT_BYTES);
        assert_eq!(bounded.to_string(), expected);
        assert_eq!(PoolTransactionReject::try_from(bounded).unwrap(), public);
    }
    let mut text = String::with_capacity(MAX_TX_POOL_REJECT_DESCRIPTION_BYTES * 4);
    text.push_str("short transient diagnostic");
    let Reject::Full(text) =
        bound_reject_diagnostic(Reject::Full(text), MAX_DYNAMIC_REJECT_TEXT_BYTES)
    else {
        panic!()
    };
    assert!(
        text == "short transient diagnostic"
            && text.capacity() <= MAX_TX_POOL_REJECT_DESCRIPTION_BYTES
    );
    let rbf = bound_reject_diagnostic(
        Reject::RBFRejected("界".repeat(MAX_TX_POOL_REJECT_DESCRIPTION_BYTES)),
        MAX_DYNAMIC_REJECT_TEXT_BYTES,
    );
    assert!(rbf.should_recorded());
    let Reject::RBFRejected(text) = rbf else {
        panic!()
    };
    assert!(text.len() <= MAX_DYNAMIC_REJECT_TEXT_BYTES);

    // 2. Heavily escaped strings stay within byte limit and keep original JSON type.
    let msg = "\u{0}".repeat(MAX_TX_POOL_REJECT_DESCRIPTION_BYTES);
    for reject in [
        Reject::Full(msg.clone()),
        Reject::Malformed(msg.clone(), msg.clone()),
        Reject::RBFRejected(msg.clone()),
        Reject::Invalidated(msg.clone()),
        Reject::Verification(ErrorKind::Transaction.other(msg)),
    ] {
        let original =
            serde_json::to_value(PoolTransactionReject::try_from(reject.clone()).unwrap()).unwrap();
        let eff = Effect::rejected(&tx(9).hash(), reject, None, false).unwrap();
        let (_, encoded) = eff.recent().unwrap();
        assert!(encoded.len() <= MAX_TX_POOL_REJECT_DESCRIPTION_BYTES);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(encoded).unwrap()["type"],
            original["type"]
        );
    }

    // 3. Interrupted verification releases relay without persistent rejection.
    for reject in [
        Reject::ExcessiveVerifyTime,
        Reject::Verification(ckb_script::ScriptError::Interrupts.unknown_source().into()),
    ] {
        let eff = Effect::rejected(&tx(10).hash(), reject, None, true).unwrap();
        assert!(eff.recent().is_none() && eff.callback().is_none());
        assert!(matches!(
            eff.relay_result(),
            Some(TxVerificationResult::Reject { .. })
        ));
        let Effect::Rejected(r) = eff else { panic!() };
        assert!(
            r.rejection.reason.is_verification_interrupted()
                && PoolTransactionReject::try_from(r.rejection.reason).is_err()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rbf_candidate_diagnostic_preserves_victim_callback_and_both_recent_outcomes() {
    let records = capture_rejections();
    let s = store();
    let victim = s.accept_pending(output_tx(805));
    let snap = super::super::membership::entry_snapshot(&s.must_owner(&victim), Default::default())
        .unwrap();
    let candidate = tx(806).hash();
    let reason = Reject::RBFRejected("replacement policy".into());
    let rejected = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&rejected);
    let mut callbacks = Callbacks::new();
    callbacks.register_reject(Box::new(move |e, r| {
        observed.lock().push((e.transaction.hash(), r))
    }));
    let (outbox, endpoints, receiver) = fixture(callbacks);
    let batch = append(
        &outbox,
        vec![
            Effect::candidate_rejected(
                &candidate,
                reason.clone(),
                super::super::ingress::remote_source(17.into(), 1).unwrap(),
                None,
                &s.state_read().usage,
                &s.budget.limits,
                super::RelayRejectPolicy::EmitIfRemote,
            )
            .unwrap(),
            Effect::rejected(&victim, reason.clone(), Some(snap), true).unwrap(),
        ],
    );
    let expected_json =
        serde_json::to_string(&PoolTransactionReject::try_from(reason.clone()).unwrap()).unwrap();
    for h in [&candidate, &victim] {
        assert_eq!(outbox.pending_reject(h).unwrap(), expected_json);
    }
    batch.activate(&outbox);
    outbox.close();
    Arc::clone(&outbox)
        .run(endpoints, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(records.lock().len(), 1);
    assert_eq!(records.lock()[0]["hash"], diagnostic_hash(&candidate));
    assert_eq!(records.lock()[0]["reason"], format!("{reason:?}"));
    assert!(matches!(&rejected.lock()[..], [(h, Reject::RBFRejected(_))] if *h == victim));
    assert_relayed_rejects(&receiver, &[candidate.clone(), victim.clone()]);
    assert!(
        outbox.pending_reject(&candidate).is_none()
            && outbox.pending_reject(&victim).is_none()
            && outbox.idle_for_test()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_rejection_diagnostics_require_commit_and_activation() {
    let records = capture_rejections();
    let s = store();
    let source = super::super::ingress::remote_source(17.into(), 1).unwrap();
    let hash = tx(803).hash();
    let refusal = || {
        Effect::capacity_refused(
            &hash,
            FullReason::Other("peer pipeline"),
            source,
            &s.state_read().usage,
            &s.budget.limits,
            super::RelayRejectPolicy::EmitIfRemote,
        )
    };
    let (_, mut endpoints, receiver) = fixture(Callbacks::new());

    drop(s.outbox.hold_quota_for_test(Class::Remote));
    assert!(
        !s.outbox.publish_ready(&mut endpoints).unwrap()
            && records.lock().is_empty()
            && s.outbox.idle_for_test()
    );

    let owner = entry(&s, tx(804), Source::Local);
    insert(&s, Arc::clone(&owner));
    replace(&s, Arc::clone(&owner), Phase::Resolve);
    let stale = s.commit_with(|tx| {
        if !tx
            .state()
            .owner(&owner.hash_bytes())
            .is_some_and(|c| Arc::ptr_eq(c, &owner))
        {
            return Err(Error::Stale);
        }
        let eff = Effect::capacity_refused(
            &hash,
            FullReason::Other("peer pipeline"),
            source,
            &tx.state().usage,
            tx.limits(),
            super::RelayRejectPolicy::EmitIfRemote,
        );
        tx.commit(
            crate::authority::state::OwnerEdit::remove(Arc::clone(&owner)),
            Vec::new(),
            crate::authority::store::CommitNotice::Effects(vec![eff], Class::Remote),
        )
    });
    assert!(matches!(stale, Err(Error::Stale)));
    assert!(
        !s.outbox.publish_ready(&mut endpoints).unwrap()
            && records.lock().is_empty()
            && s.outbox.idle_for_test()
    );

    let batch = append(&s.outbox, vec![refusal()]);
    assert!(
        s.outbox.pending_reject(&hash).is_none()
            && !s.outbox.publish_ready(&mut endpoints).unwrap()
            && records.lock().is_empty()
    );
    batch.activate(&s.outbox);
    assert!(s.outbox.publish_ready(&mut endpoints).unwrap());
    batch.wait(&s.outbox).await.unwrap();
    let rec = records.lock()[0].clone();
    assert_eq!(records.lock().len(), 1);
    assert_eq!(rec["event"], "committed_rejection");
    assert_eq!(rec["hash"], diagnostic_hash(&hash));
    assert_eq!(rec["reason"], "Full(\"peer pipeline\")");
    assert_eq!(
        (&rec["stage"], &rec["source"], &rec["peer"]),
        (
            &serde_json::json!("ingress"),
            &serde_json::json!("remote"),
            &serde_json::json!(17)
        )
    );
    assert_eq!(rec["resource_observation"], "rejection_preparation");
    assert_eq!(rec["accounts"].as_array().unwrap().len(), 5);
    assert_relayed_rejects(&receiver, std::slice::from_ref(&hash));
    assert!(s.outbox.pending_reject(&hash).is_none() && s.outbox.idle_for_test());
}

#[test]
fn largest_admission_and_missing_parent_notice_shapes_fit_their_reserved_regions() {
    for pool_size in [config().max_tx_pool_size, 512 * 1024] {
        let mut cfg = config();
        cfg.max_tx_pool_size = pool_size;
        let s = store_with_config(&cfg);
        let parents = (0..s.budget.limits.per_job.edges)
            .map(|n| tx(50_000 + n as u32).hash())
            .collect();
        let req = Effect::Relay(TxVerificationResult::UnknownParents {
            peer: 1.into(),
            parents,
        });
        for class in [Class::Remote, Class::Trusted] {
            s.outbox.commit(vec![req.clone()], class).unwrap().unwrap();
            s.outbox.drain_for_test();
        }
        assert!(s.outbox.idle_for_test());
    }

    let s = store();
    let outbox = &s.outbox;
    let hash = s.accept_fee(output_tx(801), 1000, Status::Pending);
    let selected =
        super::super::membership::entry_snapshot(&s.must_owner(&hash), Default::default()).unwrap();
    let mut events = Vec::with_capacity(outbox.remote_batch.effects);
    for _ in 1..outbox.remote_batch.effects {
        events.push(
            Effect::rejected(
                &hash,
                Reject::Malformed(
                    "x".repeat(MAX_TX_POOL_REJECT_DESCRIPTION_BYTES),
                    "y".repeat(MAX_TX_POOL_REJECT_DESCRIPTION_BYTES),
                ),
                Some(selected.clone()),
                true,
            )
            .unwrap(),
        );
    }
    events.push(Effect::accepted(selected, Status::Pending, None));
    for class in [Class::Remote, Class::Trusted] {
        outbox.commit(events.clone(), class).unwrap().unwrap();
        outbox.drain_for_test();
    }
    let mut too_many = vec![effect(802); outbox.remote_batch.effects + 1];
    too_many.shrink_to_fit();
    assert!(matches!(
        outbox.commit(too_many, Class::Remote),
        Err(Error::Full(FullReason::Other("indivisible notice batch")))
    ));
    assert!(!s.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn publisher_abort_and_dedicated_cancel_keep_callback_ownership_and_fault_cleanly() {
    // 1. Async publisher abort keeps running callback batch owned until return.
    let mut callbacks = Callbacks::new();
    let gate = CallbackGate::on_pending(&mut callbacks);
    let (outbox, endpoints, _) = fixture(callbacks);
    let batch = append(&outbox, vec![callback_effect(803)]);
    batch.activate(&outbox);
    let publisher = tokio::spawn(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
    gate.wait_entered();
    publisher.abort();
    assert!(
        !publisher.is_finished()
            && !batch.is_published()
            && outbox.state.lock().budget.total.used.items == 1
    );
    gate.release();
    assert!(within(publisher).await.unwrap_err().is_cancelled());
    assert!(
        batch.is_published()
            && outbox.state.lock().budget.total.used.items == 0
            && outbox.faulted.load(Ordering::SeqCst)
    );

    // 2. Cancelling dedicated publisher returns immediately, sets signal+fault, without joining callback.
    let mut callbacks = Callbacks::new();
    let gate = CallbackGate::on_pending(&mut callbacks);
    let (outbox, endpoints, _rx) = fixture(callbacks);
    let batch = append(&outbox, vec![callback_effect(804)]);
    batch.activate(&outbox);
    let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
    let signal = CancellationToken::new();
    let (publisher, _) = Arc::clone(&outbox).spawn_dedicated(&handle, endpoints, signal.clone());
    gate.wait_entered();
    publisher.abort();
    assert!(publisher.await.unwrap_err().is_cancelled());
    assert!(
        signal.is_cancelled() && outbox.faulted.load(Ordering::SeqCst) && !batch.is_published()
    );
    gate.release();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_selection_excludes_later_activation_and_append() {
    for (initial_count, callback_head) in [(1, true), (2, true), (2, false)] {
        let calls = AtomicUsize::new(0);
        let mut callbacks = Callbacks::new();
        let gate = CallbackGate::on_pending_when(&mut callbacks, move |_| {
            calls.fetch_add(1, Ordering::SeqCst) == 0
        });
        let (outbox, mut endpoints, receiver) = fixture(callbacks);
        let first = append(
            &outbox,
            vec![if callback_head {
                callback_effect(805)
            } else {
                effect(805)
            }],
        );
        let (second, third, fourth) = (
            append(&outbox, vec![callback_effect(806)]),
            append(&outbox, vec![effect(807)]),
            append(&outbox, vec![effect(808)]),
        );
        first.activate(&outbox);
        if initial_count == 2 {
            second.activate(&outbox);
        }
        fourth.activate(&outbox);
        let publishing = Arc::clone(&outbox);
        let op = tokio::spawn(async move { (publishing.publish_ready(&mut endpoints), endpoints) });
        gate.wait_entered();
        second.activate(&outbox);
        third.activate(&outbox);
        let fifth = append(&outbox, vec![effect(809)]);
        fifth.activate(&outbox);
        outbox.close();
        gate.release();
        let (res, endpoints) = op.await.unwrap();
        assert!(
            res.unwrap() && first.is_published() && second.is_published() == (initial_count == 2)
        );
        assert!(!third.is_published() && !fourth.is_published() && !fifth.is_published());
        Arc::clone(&outbox)
            .run(endpoints, CancellationToken::new())
            .await
            .unwrap();
        let expected: Vec<_> = (805..=809).map(|n| tx(n).hash()).collect();
        assert_relayed_rejects(&receiver, &expected);
        assert!(outbox.drained());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn later_callback_observes_prior_batch_settled_and_released() {
    for cancel in [false, true] {
        let calls = AtomicUsize::new(0);
        let mut callbacks = Callbacks::new();
        let gate = CallbackGate::on_pending_when(&mut callbacks, move |_| {
            calls.fetch_add(1, Ordering::SeqCst) == 1
        });
        let (outbox, endpoints, _) = fixture(callbacks);
        let (first, second) = (
            append(&outbox, vec![callback_effect(809)]),
            append(&outbox, vec![callback_effect(810)]),
        );
        first.activate(&outbox);
        second.activate(&outbox);
        if !cancel {
            outbox.close();
        }
        let publisher = tokio::spawn(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
        gate.wait_entered();
        first.wait(&outbox).await.unwrap();
        assert_eq!(
            (
                outbox.state.lock().budget.total.used.items,
                Arc::strong_count(&first)
            ),
            (1, 1)
        );
        let released = Arc::downgrade(&first);
        drop(first);
        assert!(released.upgrade().is_none() && !second.is_published());
        if cancel {
            publisher.abort();
            assert!(!publisher.is_finished());
        }
        gate.release();
        let res = within(publisher).await;
        if cancel {
            assert!(res.unwrap_err().is_cancelled() && outbox.faulted.load(Ordering::SeqCst));
            outbox.close();
        } else {
            res.unwrap().unwrap();
            assert!(!outbox.faulted.load(Ordering::SeqCst));
        }
        assert!(second.is_published() && outbox.drained());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unregistered_callback_prefix_is_bounded_without_a_blocking_boundary() {
    let (outbox, mut endpoints, receiver) = fixture(Callbacks::new());
    let selected = entry_snap(811);
    let variants = [
        CallbackEvent::Pending(selected.clone()),
        CallbackEvent::Proposed(selected.clone()),
        CallbackEvent::Reject(selected, Reject::Full("fixture".into())),
    ];
    let expected: Vec<_> = (0..PUBLISH_BATCH_LIMIT + 1)
        .map(|i| tx(812 + i as u32).hash())
        .collect();
    let batches: Vec<_> = expected
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let b = append(
                &outbox,
                vec![Effect::Accepted {
                    callback: Box::new(variants[i % 3].clone()),
                    relay: TxVerificationResult::Reject { tx_hash: h.clone() },
                }],
            );
            b.activate(&outbox);
            b
        })
        .collect();
    outbox.close();
    tokio::task::LocalSet::new()
        .run_until(async {
            assert!(outbox.publish_ready(&mut endpoints).unwrap());
            assert!(
                batches[..PUBLISH_BATCH_LIMIT]
                    .iter()
                    .all(|b| b.is_published())
            );
            assert!(
                !batches[PUBLISH_BATCH_LIMIT].is_published()
                    && outbox.state.lock().budget.total.used.items == 1
            );
            assert!(
                outbox.publish_ready(&mut endpoints).unwrap()
                    && !outbox.publish_ready(&mut endpoints).unwrap()
            );
        })
        .await;
    assert!(!endpoints.callbacks_disabled && outbox.drained());
    assert_relayed_rejects(&receiver, &expected);
}

#[test]
fn completion_wakes_only_its_batch_and_preserves_multiple_and_cancelled_waiters() {
    let (outbox, mut endpoints, receiver) = fixture(Callbacks::new());
    let batches: Vec<_> = (900..916)
        .map(|n| append(&outbox, vec![effect(n)]))
        .collect();
    let mut waiters: Vec<_> = batches
        .iter()
        .flat_map(|b| {
            [
                Some(Box::pin(b.wait(&outbox))),
                Some(Box::pin(b.wait(&outbox))),
            ]
        })
        .collect();
    let counters: Vec<_> = (0..waiters.len()).map(|_| WakeCounter::new()).collect();
    let wakers: Vec<_> = counters.iter().map(WakeCounter::waker).collect();
    for (w, waker) in waiters.iter_mut().zip(&wakers) {
        assert!(
            w.as_mut()
                .unwrap()
                .as_mut()
                .poll(&mut std::task::Context::from_waker(waker))
                .is_pending()
        );
    }
    const CANCELLED: usize = 5;
    drop(waiters[CANCELLED].take());
    outbox.close();
    assert!(counters.iter().all(|c| c.wakes() == 0));
    for (published, batch) in batches.iter().enumerate() {
        batch.activate(&outbox);
        assert!(outbox.publish_ready(&mut endpoints).unwrap());
        for (idx, ((w, waker), c)) in waiters.iter_mut().zip(&wakers).zip(&counters).enumerate() {
            assert_eq!(
                c.wakes(),
                usize::from(idx / 2 <= published && idx != CANCELLED)
            );
            if let Some(waiting) = w.as_mut() {
                let polled = waiting
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(waker));
                if idx / 2 == published {
                    assert!(matches!(polled, Poll::Ready(Ok(()))));
                    drop(w.take());
                } else {
                    assert!(polled.is_pending());
                }
            }
        }
    }
    assert!(waiters.iter().all(Option::is_none) && outbox.drained());
    let expected: Vec<_> = (900..916).map(|n| tx(n).hash()).collect();
    assert_relayed_rejects(&receiver, &expected);
}

#[test]
fn store_fault_and_publisher_cancellation_wake_every_unfinished_batch() {
    for (cancel, close_first) in [(false, true), (true, true), (true, false)] {
        let s = store();
        let outbox = Arc::clone(&s.outbox);
        let (_, mut endpoints, _) = fixture(Callbacks::new());
        let finished = append(&outbox, vec![effect(920)]);
        finished.activate(&outbox);
        assert!(outbox.publish_ready(&mut endpoints).unwrap());
        let batches = [
            append(&outbox, vec![effect(921)]),
            append(&outbox, vec![effect(922)]),
        ];
        let counters = batches.each_ref().map(|_| WakeCounter::new());
        let wakers = counters.each_ref().map(WakeCounter::waker);
        let mut waiters = batches.each_ref().map(|b| Box::pin(b.wait(&outbox)));
        for (w, waker) in waiters.iter_mut().zip(&wakers) {
            assert!(
                w.as_mut()
                    .poll(&mut std::task::Context::from_waker(waker))
                    .is_pending()
            );
        }
        let mut publisher = Box::pin(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
        poll_pending(&mut publisher);
        if close_first {
            outbox.close();
        }
        assert!(counters.iter().all(|c| c.wakes() == 0));
        if !cancel {
            s.fault();
            assert!(counters.iter().all(|c| c.wakes() > 0));
        }
        drop(publisher);
        for ((w, waker), c) in waiters.iter_mut().zip(&wakers).zip(&counters) {
            assert!(
                c.wakes() > 0
                    && matches!(
                        w.as_mut().poll(&mut std::task::Context::from_waker(waker)),
                        Poll::Ready(Err(Error::Fault(_)))
                    )
            );
        }
        assert!(matches!(
            poll_now(&mut Box::pin(batches[0].wait(&outbox))),
            Poll::Ready(Err(Error::Fault(_)))
        ));
        assert!(matches!(
            poll_now(&mut Box::pin(finished.wait(&outbox))),
            Poll::Ready(Ok(()))
        ));
        assert!(
            batches.iter().all(|b| !b.is_published())
                && outbox.state.lock().budget.total.used.items == 2
                && !outbox.drained()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_fault_wakes_later_batch_before_the_next_callback_returns() {
    let s = store();
    let outbox = Arc::clone(&s.outbox);
    let (first, second, last) = (
        append(&outbox, vec![effect(930)]),
        append(&outbox, vec![callback_effect(931)]),
        append(&outbox, vec![effect(932)]),
    );
    let counter = WakeCounter::new();
    let waker = counter.waker();
    let mut waiter = Box::pin(last.wait(&outbox));
    assert!(
        waiter
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending()
    );
    let mut callbacks = Callbacks::new();
    let gate = CallbackGate::on_pending(&mut callbacks);
    let (_, mut endpoints, _) = fixture(callbacks);
    first.activate(&outbox);
    second.activate(&outbox);
    outbox.state.lock().budget.ordinary.used.bytes = 0;
    let publishing = Arc::clone(&outbox);
    let publisher = tokio::spawn(async move { publishing.publish_ready(&mut endpoints) });
    gate.wait_entered();
    let woke = counter.wakes() > 0;
    let failed = waiter
        .as_mut()
        .poll(&mut std::task::Context::from_waker(&waker));
    let first_done = poll_now(&mut Box::pin(first.wait(&outbox)));
    gate.release();
    assert!(within(publisher).await.unwrap().unwrap());
    assert!(
        woke && matches!(failed, Poll::Ready(Err(Error::Fault(_))))
            && matches!(first_done, Poll::Ready(Ok(())))
    );
    assert!(second.is_published() && !last.is_published());
    let st = outbox.state.lock();
    assert_eq!(
        (st.budget.total.used.items, st.budget.total.used.bytes),
        (1, last.charge.bytes)
    );
}

#[test]
fn inline_nonblocking_publish_and_try_publish_respect_boundaries_contention_and_estimators() {
    // 1. try_publish skips idle wakeup, but wakes after publisher contention.
    let (outbox, _rx, epoch) = installed_outbox(Callbacks::new(), None, FeeEstimator::new_dummy());
    let b = append(&outbox, vec![effect(950)]);
    b.ready.store(true, Ordering::SeqCst);
    assert!(
        outbox.try_publish().unwrap()
            && b.is_published()
            && outbox.wake_epoch.load(Ordering::SeqCst) == epoch
    );
    let held = outbox.publisher.lock();
    assert!(!outbox.try_publish().unwrap() && outbox.publisher_contended.load(Ordering::SeqCst));
    drop(held);
    assert!(
        !outbox.try_publish().unwrap()
            && outbox.wake_epoch.load(Ordering::SeqCst) == epoch + 1
            && !outbox.publisher_contended.load(Ordering::SeqCst)
    );

    // 2. Callback-free accepted batch publishes inline without wakeup.
    let (outbox, rx, epoch) = installed_outbox(Callbacks::new(), None, FeeEstimator::new_dummy());
    let b = append(&outbox, vec![callback_effect(951)]);
    b.activate_nonblocking(&outbox);
    assert!(b.is_published() && outbox.wake_epoch.load(Ordering::SeqCst) == epoch);
    assert_relayed_rejects(&rx, &[tx(951).hash()]);

    // 3. Non-blocking head publishes inline while registered-callback follower defers & wakes.
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let mut cbs = Callbacks::new();
    cbs.register_pending(Box::new(move |_| {
        c.fetch_add(1, Ordering::SeqCst);
    }));
    let (outbox, rx, epoch) = installed_outbox(cbs, None, FeeEstimator::new_dummy());
    let (ba, bb) = (
        append(&outbox, vec![effect(962)]),
        append(&outbox, vec![callback_effect(963)]),
    );
    bb.ready.store(true, Ordering::SeqCst);
    ba.activate_nonblocking(&outbox);
    assert!(
        ba.is_published()
            && !bb.is_published()
            && calls.load(Ordering::SeqCst) == 0
            && outbox.wake_epoch.load(Ordering::SeqCst) > epoch
    );
    assert_relayed_rejects(&rx, &[tx(962).hash()]);
    assert!(
        outbox.try_publish().unwrap()
            && bb.is_published()
            && outbox.idle_for_test()
            && calls.load(Ordering::SeqCst) == 1
    );

    // 4. Recent-reject DB write defers to background publisher.
    let dir = tempfile::tempdir().unwrap();
    let recent = Arc::new(RecentReject::new(dir.path(), 1, 1024 * 1024).unwrap());
    let (outbox, _, _) =
        installed_outbox(Callbacks::new(), Some(recent), FeeEstimator::new_dummy());
    let b = append(
        &outbox,
        vec![
            Effect::rejected(
                &tx(953).hash(),
                Reject::RBFRejected("low".into()),
                None,
                true,
            )
            .unwrap(),
        ],
    );
    b.activate_nonblocking(&outbox);
    assert!(!b.is_published() && outbox.try_publish().unwrap() && b.is_published());

    // 5. Out-of-order follower defers; head flat-combines FIFO; lock contention clears on follow-up.
    let (outbox, rx, epoch) = installed_outbox(Callbacks::new(), None, FeeEstimator::new_dummy());
    let (ba, bb) = (
        append(&outbox, vec![callback_effect(960)]),
        append(&outbox, vec![callback_effect(961)]),
    );
    bb.activate_nonblocking(&outbox);
    assert!(
        !ba.is_published()
            && !bb.is_published()
            && outbox.wake_epoch.load(Ordering::SeqCst) == epoch
            && rx.try_recv().is_none()
    );
    ba.activate_nonblocking(&outbox);
    assert!(
        ba.is_published()
            && bb.is_published()
            && outbox.idle_for_test()
            && outbox.wake_epoch.load(Ordering::SeqCst) == epoch
    );
    assert_relayed_rejects(&rx, &[tx(960).hash(), tx(961).hash()]);

    let (outbox, rx, epoch) = installed_outbox(Callbacks::new(), None, FeeEstimator::new_dummy());
    let ba = append(&outbox, vec![effect(964)]);
    let held = outbox.publisher.lock();
    ba.activate_nonblocking(&outbox);
    assert!(
        !ba.is_published()
            && outbox.publisher_contended.load(Ordering::SeqCst)
            && outbox.wake_epoch.load(Ordering::SeqCst) == epoch
    );
    drop(held);
    let bb = append(&outbox, vec![effect(965)]);
    bb.activate_nonblocking(&outbox);
    assert!(
        ba.is_published()
            && bb.is_published()
            && !outbox.publisher_contended.load(Ordering::SeqCst)
            && outbox.wake_epoch.load(Ordering::SeqCst) == epoch
    );
    assert_relayed_rejects(&rx, &[tx(964).hash(), tx(965).hash()]);

    // 6. Non-blocking callbacks + Dummy/WeightUnitsFlow/ConfirmationFraction estimators + panic isolation.
    let make_nb = |calls: &Arc<AtomicUsize>| {
        let (c1, c2, c3) = (Arc::clone(calls), Arc::clone(calls), Arc::clone(calls));
        let mut cbs = Callbacks::new();
        cbs.register_nonblocking(
            Some(Box::new(move |_| {
                c1.fetch_add(1, Ordering::SeqCst);
            })),
            Some(Box::new(move |_| {
                c2.fetch_add(1, Ordering::SeqCst);
            })),
            Some(Box::new(move |_, _| {
                c3.fetch_add(1, Ordering::SeqCst);
            })),
        );
        cbs
    };
    let s = store();
    let hash = accept(&s, output_tx(971), 100, 10, Status::Pending);
    let owner = s.must_owner(&hash);
    let make_rej = || {
        Effect::removed_accepted(
            &owner,
            Reject::RBFRejected("replaced".into()),
            super::super::membership::entry_snapshot(&owner, Default::default()).unwrap(),
        )
        .unwrap()
    };

    for (est, expect_pending_inline, expect_rej_inline) in [
        (FeeEstimator::new_dummy(), true, true),
        (FeeEstimator::new_weight_units_flow(), false, true),
        (FeeEstimator::new_confirmation_fraction(), false, false),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let (outbox, _, epoch) = installed_outbox(make_nb(&calls), None, est);
        let b_rej = append(&outbox, vec![make_rej()]);
        b_rej.activate_nonblocking(&outbox);
        assert_eq!(b_rej.is_published(), expect_rej_inline);
        if expect_rej_inline {
            assert_eq!(outbox.wake_epoch.load(Ordering::SeqCst), epoch);
            let b_pend = append(&outbox, vec![callback_effect(973)]);
            b_pend.activate_nonblocking(&outbox);
            assert_eq!(b_pend.is_published(), expect_pending_inline);
            assert_eq!(
                outbox.wake_epoch.load(Ordering::SeqCst) > epoch,
                !expect_pending_inline
            );
        } else {
            assert!(outbox.wake_epoch.load(Ordering::SeqCst) > epoch);
        }
    }

    let mut panicking = Callbacks::new();
    panicking.register_nonblocking(Some(Box::new(|_| panic!("boom"))), None, None);
    let (_, mut ep, _) = fixture_with(panicking, None, FeeEstimator::new_confirmation_fraction());
    ep.publish_batch(&[callback_effect(972)]);
    assert!(ep.callbacks_disabled && !ep.estimator_disabled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nonblocking_inline_publish_concurrent_stress_never_loses_wakeups() {
    let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
    let (outbox, endpoints, _) = fixture(Callbacks::new());
    let (publisher, _) =
        Arc::clone(&outbox).spawn_dedicated(&handle, endpoints, CancellationToken::new());
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let threads: Vec<_> = (0..8usize)
        .map(|tid| {
            let (outbox, barrier) = (Arc::clone(&outbox), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                (0..64usize)
                    .map(|i| {
                        let b = append(&outbox, vec![effect((tid * 1000 + i) as u32 + 10_000)]);
                        b.activate_nonblocking(&outbox);
                        b
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    for b in threads.into_iter().flat_map(|t| t.join().unwrap()) {
        within(b.wait(&outbox)).await.unwrap();
    }
    outbox.close();
    within(publisher).await.unwrap().unwrap();
    assert!(outbox.idle_for_test());
}
