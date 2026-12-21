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
    network::DummyTxPoolNetwork,
    service::TxVerificationResult,
};
use ckb_fee_estimator::FeeEstimator;
use ckb_jsonrpc_types::PoolTransactionReject;
use std::{
    future::Future,
    time::{Duration, Instant},
};

fn fixture(callbacks: Callbacks) -> (Arc<Outbox>, Endpoints, RelayReceiver) {
    let store = store();
    let (sink, receiver) =
        super::super::relay::production_authority_relay_mailbox(1024, 128).unwrap();
    let endpoints = Endpoints::new(
        Arc::new(DummyTxPoolNetwork),
        sink,
        Arc::new(callbacks),
        None,
        FeeEstimator::new_dummy(),
    );
    (Arc::clone(&store.outbox), endpoints, receiver)
}

fn effect(nonce: u32) -> Effect {
    Effect::Relay(TxVerificationResult::Reject {
        tx_hash: tx(nonce).hash(),
    })
}

fn callback_effect(nonce: u32) -> Effect {
    let store = store();
    let hash = accept(&store, output_tx(nonce), 1, 1, Status::Pending);
    let owner = store.point(&hash).1.unwrap();
    let selected = super::super::membership::entry_snapshot(&owner, Default::default()).unwrap();
    Effect::Accepted {
        callback: Box::new(CallbackEvent::Pending(selected)),
        relay: TxVerificationResult::Reject {
            tx_hash: tx(nonce).hash(),
        },
    }
}

fn append(outbox: &Arc<Outbox>, effects: Vec<Effect>) -> Arc<Batch> {
    outbox
        .reserve(effects, Class::Trusted)
        .unwrap()
        .unwrap()
        .append()
}

fn poll_pending(future: std::pin::Pin<&mut impl Future>) {
    assert!(
        future
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    );
}

#[test]
fn removal_notices_follow_owner_phase_and_origin() {
    let store = store();
    let hash = accept(&store, output_tx(9500), 1, 1, Status::Pending);
    let accepted = store.point(&hash).1.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    for (source, remote) in [
        (Source::Local, false),
        (Source::Recovery, false),
        (Source::Proposal { remote: None }, false),
        (
            Source::Proposal {
                remote: Some(RemoteOrigin {
                    peer: 7.into(),
                    deadline,
                }),
            },
            true,
        ),
        (
            Source::Remote {
                origin: RemoteOrigin {
                    peer: 7.into(),
                    deadline,
                },
                cycles: Some(1),
            },
            true,
        ),
    ] {
        for was_accepted in [false, true] {
            let owner = accepted.with_source_and_phase(
                source,
                if was_accepted {
                    accepted.phase.clone()
                } else {
                    Phase::Resolve
                },
            );
            let snapshot = was_accepted.then(|| {
                super::super::membership::entry_snapshot(&owner, Default::default()).unwrap()
            });
            let effect = Effect::removed(&owner, Reject::Expiry(0), snapshot).unwrap();
            assert_eq!(
                effect.relay_result().is_some(),
                was_accepted || remote,
                "{source:?}"
            );
            if let Some(relay) = effect.relay_result() {
                assert!(
                    matches!(relay, TxVerificationResult::Reject { tx_hash } if *tx_hash == hash)
                );
            }
            assert_eq!(effect.callback().is_some(), was_accepted, "{source:?}");
            if let Some(callback) = effect.callback() {
                assert!(
                    matches!(callback, CallbackEvent::Reject(entry, Reject::Expiry(0))
                    if entry.transaction.hash() == hash)
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn later_activation_cannot_overtake_committed_fifo_head() {
    let (outbox, endpoints, receiver) = fixture(Callbacks::new());
    let first = append(&outbox, vec![effect(1), effect(2)]);
    let second = append(&outbox, vec![effect(3)]);
    second.activate(&outbox);
    outbox.close();
    let mut publisher = Box::pin(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
    poll_pending(publisher.as_mut());
    assert!(receiver.try_recv().is_none());
    assert!(!second.published.load(Ordering::SeqCst));
    first.activate(&outbox);
    publisher.await.unwrap();
    first.wait(&outbox).await.unwrap();
    second.wait(&outbox).await.unwrap();
    for nonce in 1..=3 {
        assert!(
            matches!(receiver.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == tx(nonce).hash())
        );
    }
    assert!(receiver.try_recv().is_none());
    assert!(outbox.drained());
}

#[test]
fn direct_publication_respects_activation_fifo_and_the_prefix_bound() {
    let (outbox, endpoints, receiver) = fixture(Callbacks::new());
    let mut owner = Box::pin(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
    poll_pending(owner.as_mut());
    let batches = (0..=PUBLISH_BATCH_LIMIT)
        .map(|index| append(&outbox, vec![effect(1000 + u32::try_from(index).unwrap())]))
        .collect::<Vec<_>>();
    for batch in &batches[1..] {
        batch.activate(&outbox);
    }
    assert!(!outbox.try_publish().unwrap());
    assert!(receiver.try_recv().is_none());
    batches[0].activate(&outbox);
    assert!(outbox.try_publish().unwrap());
    for (index, batch) in batches.iter().enumerate() {
        assert_eq!(
            batch.published.load(Ordering::SeqCst),
            index < PUBLISH_BATCH_LIMIT
        );
    }
    outbox.close();
    assert!(matches!(
        owner
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop())),
        std::task::Poll::Ready(Ok(()))
    ));
    for index in 0..=PUBLISH_BATCH_LIMIT {
        let expected = tx(1000 + u32::try_from(index).unwrap()).hash();
        assert!(
            matches!(receiver.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == expected)
        );
    }
    assert!(receiver.try_recv().is_none());
    assert!(outbox.drained());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cancelling_the_publisher_joins_a_callback_borrowed_by_a_submitter() {
    // This wrapper observes cancellation before its field drops. With one
    // runtime worker, the later probe can run only after that drop finishes or
    // hands the worker back while waiting for the borrowed endpoint lease.
    struct OnDrop<F> {
        _owner: F,
        dropping: Option<tokio::sync::oneshot::Sender<()>>,
    }
    impl<F> Drop for OnDrop<F> {
        fn drop(&mut self) {
            self.dropping.take().unwrap().send(()).unwrap();
        }
    }
    let (entered, mut events) = tokio::sync::mpsc::unbounded_channel();
    let (release, waiting) = std::sync::mpsc::channel();
    let waiting = std::sync::Mutex::new(waiting);
    let mut callbacks = Callbacks::new();
    callbacks.register_pending(Box::new(move |_| {
        entered.send(()).unwrap();
        waiting
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
    }));
    let (outbox, endpoints, receiver) = fixture(callbacks);
    let signal = CancellationToken::new();
    let mut future = Box::pin(Arc::clone(&outbox).run(endpoints, signal.clone()));
    poll_pending(future.as_mut());
    let (dropping, cancelled) = tokio::sync::oneshot::channel();
    let (ready, started) = tokio::sync::oneshot::channel();
    let owner = tokio::spawn(async move {
        let _owner = OnDrop {
            _owner: future,
            dropping: Some(dropping),
        };
        ready.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    started.await.unwrap();
    let first = append(&outbox, vec![callback_effect(1040)]);
    let second = append(&outbox, vec![effect(1041)]);
    let unfinished = append(&outbox, vec![effect(1042)]);
    first.activate(&outbox);
    second.activate(&outbox);
    let borrowed = Arc::clone(&outbox);
    let submitter = tokio::spawn(async move { borrowed.try_publish() });
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    owner.abort();
    cancelled.await.unwrap();
    let observed = owner.abort_handle();
    let prematurely_finished = tokio::spawn(async move { observed.is_finished() })
        .await
        .unwrap();
    // Cancellation must reach the request generation before joining this
    // callback: its nested read can otherwise wait for an abandoned runtime.
    let generation_cancelled = signal.is_cancelled();
    // Release before asserting so a regression also leaves no blocked callback.
    release.send(()).unwrap();
    assert!(
        generation_cancelled,
        "cancel requests before joining a borrowed callback"
    );
    assert!(!prematurely_finished);
    assert!(submitter.await.unwrap().unwrap());
    assert!(owner.await.unwrap_err().is_cancelled());
    assert!(first.published.load(Ordering::SeqCst));
    assert!(second.published.load(Ordering::SeqCst));
    assert!(matches!(
        unfinished.wait(&outbox).await,
        Err(Error::Fault(_))
    ));
    assert_eq!(outbox.state.lock().budget.total.used.items, 1);
    for nonce in [1040, 1041] {
        assert!(
            matches!(receiver.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == tx(nonce).hash())
        );
    }
    assert!(receiver.try_recv().is_none());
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
    let (finished, completion) = std::sync::mpsc::channel();
    let runtime_owner = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut publisher = Box::pin(owned.run(endpoints, CancellationToken::new()));
            poll_pending(publisher.as_mut());
            tokio::spawn(publisher);
        });
        drop(runtime);
        finished.send(()).unwrap();
    });
    completion.recv_timeout(Duration::from_secs(5)).unwrap();
    runtime_owner.join().unwrap();
    assert!(released.upgrade().is_none());
    assert!(outbox.faulted.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_reservation_creates_no_sequence_gap_and_returns_all_capacity() {
    let (outbox, endpoints, receiver) = fixture(Callbacks::new());
    let reservation = outbox.reserve(vec![effect(1)], Class::Remote).unwrap();
    assert_eq!(outbox.state.lock().budget.total.used.items, 1);
    drop(reservation);
    assert_eq!(outbox.state.lock().budget.total.used.items, 0);
    let committed = append(&outbox, vec![effect(2)]);
    committed.activate(&outbox);
    outbox.close();
    Arc::clone(&outbox)
        .run(endpoints, CancellationToken::new())
        .await
        .unwrap();
    assert!(
        matches!(receiver.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == tx(2).hash())
    );
    assert!(outbox.drained());
}

#[test]
fn ordinary_saturation_preserves_trusted_and_critical_headroom() {
    let (outbox, _, _) = fixture(Callbacks::new());
    let mut remote = Vec::new();
    while let Ok(Some(reservation)) = outbox.reserve(vec![effect(1)], Class::Remote) {
        remote.push(reservation);
    }
    assert_eq!(
        remote.len(),
        crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES
    );
    let mut trusted = Vec::new();
    while let Ok(Some(reservation)) = outbox.reserve(vec![effect(1)], Class::Trusted) {
        trusted.push(reservation);
    }
    assert_eq!(
        trusted.len(),
        crate::constants::EFFECT_TRUSTED_HEADROOM_BATCHES
    );
    let critical = outbox
        .reserve(vec![Effect::reset()], Class::Critical)
        .unwrap()
        .unwrap();
    assert!(matches!(
        outbox.reserve(vec![effect(1)], Class::Critical),
        Err(Error::Full(_))
    ));
    drop((remote, trusted, critical));
    assert_eq!(outbox.state.lock().budget.total.used.items, 0);
    assert!(!outbox.faulted.load(Ordering::SeqCst));
}

#[test]
fn total_saturation_refuses_remote_without_retaining_partial_charges() {
    let (outbox, _, _) = fixture(Callbacks::new());
    {
        let mut state = outbox.state.lock();
        state.budget.remote.limit.items = 1;
        state.budget.ordinary.limit.items = 2;
        state.budget.total.limit.items = 3;
    }
    let mut critical = (0..3)
        .map(|_| {
            outbox
                .reserve(vec![Effect::reset()], Class::Critical)
                .unwrap()
                .unwrap()
        })
        .collect::<Vec<_>>();
    let full_total = outbox.state.lock().budget.total.used;
    assert!(matches!(
        outbox.reserve(vec![effect(1)], Class::Remote),
        Err(Error::Full(FullReason::NoticeOutbox))
    ));
    {
        let state = outbox.state.lock();
        assert_eq!(state.budget.remote.used.items, 0);
        assert_eq!(state.budget.remote.used.bytes, 0);
        assert_eq!(state.budget.ordinary.used.items, 0);
        assert_eq!(state.budget.ordinary.used.bytes, 0);
        assert_eq!(state.budget.total.used.items, full_total.items);
        assert_eq!(state.budget.total.used.bytes, full_total.bytes);
    }
    // Releasing only total capacity is enough to retry: the refusal must not
    // consume the still-unused remote and ordinary headroom.
    drop(critical.pop());
    let remote = outbox
        .reserve(vec![effect(1)], Class::Remote)
        .unwrap()
        .unwrap();
    drop((critical, remote));
    let state = outbox.state.lock();
    for used in [
        state.budget.remote.used,
        state.budget.ordinary.used,
        state.budget.total.used,
    ] {
        assert_eq!(used.items, 0);
        assert_eq!(used.bytes, 0);
    }
    assert!(!outbox.faulted.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn older_acknowledgement_cannot_erase_later_pending_rejection() {
    let (outbox, endpoints, _) = fixture(Callbacks::new());
    let hash = tx(1).hash();
    let rejected = |reason: &str| {
        Effect::rejected(
            &hash,
            Reject::Malformed(reason.into(), String::new()),
            None,
            false,
        )
        .unwrap()
    };
    let first = append(&outbox, vec![rejected("first")]);
    let second = append(&outbox, vec![rejected("second")]);
    first.activate(&outbox);
    let mut publisher = Box::pin(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
    poll_pending(publisher.as_mut());
    assert!(first.published.load(Ordering::SeqCst));
    let encoded = outbox.pending_reject(&hash).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&encoded).unwrap(),
        serde_json::json!({"type": "Malformed", "description": "Malformed second transaction"}),
    );
    second.activate(&outbox);
    outbox.close();
    publisher.await.unwrap();
    assert!(outbox.pending_reject(&hash).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_failure_disables_all_callback_kinds_while_later_relay_drains() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut callbacks = Callbacks::new();
    let observed = Arc::clone(&calls);
    callbacks.register_pending(Box::new(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
        panic!("injected callback failure");
    }));
    let other_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = Arc::clone(&other_calls);
    callbacks.register_proposed(Box::new(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
    }));
    let observed = Arc::clone(&other_calls);
    callbacks.register_reject(Box::new(move |_, _| {
        observed.fetch_add(1, Ordering::SeqCst);
    }));
    let (outbox, endpoints, receiver) = fixture(callbacks);
    let store = store();
    let owner = accept(&store, output_tx(33), 1, 1, Status::Pending);
    let owner = store.point(&owner).1.unwrap();
    let selected = super::super::membership::entry_snapshot(&owner, Default::default()).unwrap();
    for nonce in 1..=2 {
        let event = Effect::Accepted {
            callback: Box::new(CallbackEvent::Pending(selected.clone())),
            relay: TxVerificationResult::Reject {
                tx_hash: tx(nonce).hash(),
            },
        };
        append(&outbox, vec![event]).activate(&outbox);
    }
    for (nonce, callback) in [
        (3, CallbackEvent::Proposed(selected.clone())),
        (4, CallbackEvent::Reject(selected, Reject::Expiry(0))),
    ] {
        let event = Effect::Accepted {
            callback: Box::new(callback),
            relay: TxVerificationResult::Reject {
                tx_hash: tx(nonce).hash(),
            },
        };
        append(&outbox, vec![event]).activate(&outbox);
    }
    outbox.close();
    Arc::clone(&outbox)
        .run(endpoints, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(other_calls.load(Ordering::SeqCst), 0);
    for nonce in 1..=4 {
        assert!(matches!(
            receiver.try_recv(),
            Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == tx(nonce).hash()
        ));
    }
    assert!(receiver.try_recv().is_none());
    assert!(outbox.drained());
    assert!(!outbox.faulted.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn recent_write_errors_throttle_new_attempts_and_unwind_disables_them() {
    use std::cell::RefCell;
    let calls = RefCell::new(Vec::new());
    let mut writes = RecentWrites::default();
    writes.write(|| {
        calls.borrow_mut().push(1);
        Err(ckb_error::OtherError::new("controlled write error").into())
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
        panic!("controlled endpoint unwind");
    });
    tokio::time::advance(Duration::from_secs(2)).await;
    writes.write(|| {
        calls.borrow_mut().push(7);
        Ok(())
    });
    assert_eq!(*calls.borrow(), [1, 4, 5, 6]);
    assert!(matches!(writes, RecentWrites::Disabled));
}

#[tokio::test(start_paused = true)]
async fn recent_write_cooldown_settles_batches_and_later_records_without_replay() {
    let directory = tempfile::tempdir().unwrap();
    let recent = Arc::new(RecentReject::new(directory.path(), 100, -1).unwrap());
    let (outbox, mut endpoints, receiver) = fixture(Callbacks::new());
    endpoints.recent = Some(Arc::clone(&recent));
    endpoints
        .recent_writes
        .write(|| Err(ckb_error::OtherError::new("controlled write error").into()));
    let first_hash = tx(805).hash();
    let second_hash = tx(806).hash();
    let first = append(
        &outbox,
        vec![Effect::rejected(&first_hash, Reject::Expiry(0), None, true).unwrap()],
    );
    first.activate(&outbox);
    assert!(outbox.pending_reject(&first_hash).is_some());
    let mut publisher = Box::pin(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
    poll_pending(publisher.as_mut());
    assert!(first.published.load(Ordering::SeqCst));
    assert!(outbox.pending_reject(&first_hash).is_none());
    assert!(recent.get(&first_hash).unwrap().is_none());
    assert!(matches!(
        receiver.try_recv(),
        Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == first_hash
    ));

    tokio::time::advance(Duration::from_secs(1)).await;
    let second = append(
        &outbox,
        vec![Effect::rejected(&second_hash, Reject::Expiry(0), None, true).unwrap()],
    );
    second.activate(&outbox);
    outbox.close();
    publisher.await.unwrap();
    second.wait(&outbox).await.unwrap();
    assert!(recent.get(&second_hash).unwrap().is_some());
    assert!(recent.get(&first_hash).unwrap().is_none());
    assert!(outbox.pending_reject(&second_hash).is_none());
    assert!(matches!(
        receiver.try_recv(),
        Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == second_hash
    ));
    assert!(receiver.try_recv().is_none());
    assert!(outbox.drained());
    assert!(!outbox.faulted.load(Ordering::SeqCst));
}

#[test]
fn rejection_diagnostics_keep_policy_public_shape_and_bounded_owned_strings() {
    use ckb_error::ErrorKind;
    use ckb_types::core::error::TransactionError;
    let cases = [
        Reject::Verification(TransactionError::InvalidSince { index: 0 }.into()),
        Reject::Verification(
            ckb_script::ScriptError::Other("bounded script fixture".to_owned())
                .output_type_script(0)
                .into(),
        ),
        Reject::Verification(
            ErrorKind::Transaction.because(ErrorKind::Script.other("nested fixture")),
        ),
    ];
    for original in cases {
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
        panic!("same variant")
    };
    assert_eq!(text, "short transient diagnostic");
    assert!(text.capacity() <= MAX_TX_POOL_REJECT_DESCRIPTION_BYTES);
    let rejection = bound_reject_diagnostic(
        Reject::RBFRejected("界".repeat(MAX_TX_POOL_REJECT_DESCRIPTION_BYTES)),
        MAX_DYNAMIC_REJECT_TEXT_BYTES,
    );
    assert!(rejection.should_recorded());
    let Reject::RBFRejected(text) = rejection else {
        panic!("same RBF variant")
    };
    assert!(text.len() <= MAX_DYNAMIC_REJECT_TEXT_BYTES);
}

#[test]
fn escaped_rejection_records_keep_the_original_public_type_within_the_byte_limit() {
    let message = "\u{0}".repeat(MAX_TX_POOL_REJECT_DESCRIPTION_BYTES);
    let cases = [
        Reject::Full(message.clone()),
        Reject::Malformed(message.clone(), message.clone()),
        Reject::RBFRejected(message.clone()),
        Reject::Invalidated(message.clone()),
        Reject::Verification(ckb_error::ErrorKind::Transaction.other(message)),
    ];
    for reject in cases {
        let public = PoolTransactionReject::try_from(reject.clone()).unwrap();
        let original = serde_json::to_value(public).unwrap();
        let effect = Effect::rejected(&tx(9).hash(), reject, None, false).unwrap();
        let (_, encoded) = effect.recent().unwrap();
        assert!(encoded.len() <= MAX_TX_POOL_REJECT_DESCRIPTION_BYTES);
        let recorded: serde_json::Value = serde_json::from_str(encoded).unwrap();
        assert_eq!(recorded["type"], original["type"]);
    }
}

#[test]
fn interrupted_verification_releases_relay_without_persistent_rejection() {
    for reject in [
        Reject::ExcessiveVerifyTime,
        Reject::Verification(ckb_script::ScriptError::Interrupts.unknown_source().into()),
    ] {
        let effect = Effect::rejected(&tx(10).hash(), reject, None, true).unwrap();
        assert!(effect.recent().is_none());
        assert!(effect.callback().is_none());
        assert!(matches!(
            effect.relay_result(),
            Some(TxVerificationResult::Reject { .. })
        ));
        let Effect::Rejected(rejected) = effect else {
            panic!("expected Rejected effect");
        };
        let detached = rejected.rejection.reason;
        assert!(detached.is_verification_interrupted());
        assert!(PoolTransactionReject::try_from(detached).is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_rejection_in_one_batch_exposes_the_last_value_until_whole_batch_acknowledgement()
{
    let (outbox, endpoints, _) = fixture(Callbacks::new());
    let hash = tx(800).hash();
    let events = ["first", "second"].map(|reason| {
        Effect::rejected(
            &hash,
            Reject::Malformed(reason.into(), String::new()),
            None,
            false,
        )
        .unwrap()
    });
    let batch = append(&outbox, events.into());
    let encoded = outbox.pending_reject(&hash).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&encoded).unwrap(),
        serde_json::json!({"type": "Malformed", "description": "Malformed second transaction"}),
    );
    batch.activate(&outbox);
    outbox.close();
    Arc::clone(&outbox)
        .run(endpoints, CancellationToken::new())
        .await
        .unwrap();
    assert!(outbox.pending_reject(&hash).is_none());
    assert!(outbox.drained());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rbf_candidate_diagnostic_preserves_victim_callback_and_both_recent_outcomes() {
    let records = capture_rejections();
    let store = store();
    let victim = accept(&store, output_tx(805), 1, 1, Status::Pending);
    let owner = store.point(&victim).1.unwrap();
    let snapshot = super::super::membership::entry_snapshot(&owner, Default::default()).unwrap();
    let candidate = tx(806).hash();
    let reason = Reject::RBFRejected("replacement policy".into());
    let rejected = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&rejected);
    let mut callbacks = Callbacks::new();
    callbacks.register_reject(Box::new(move |entry, reason| {
        observed.lock().push((entry.transaction.hash(), reason));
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
                &store.state_read().usage,
                &store.budget.limits,
                super::RelayRejectPolicy::EmitIfRemote,
            )
            .unwrap(),
            Effect::rejected(&victim, reason.clone(), Some(snapshot), true).unwrap(),
        ],
    );
    for hash in [&candidate, &victim] {
        let encoded = outbox.pending_reject(hash).unwrap();
        let public = PoolTransactionReject::try_from(reason.clone()).unwrap();
        assert_eq!(encoded, serde_json::to_string(&public).unwrap());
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
    assert!(matches!(&rejected.lock()[..], [(hash, Reject::RBFRejected(_))] if *hash == victim));
    for hash in [&candidate, &victim] {
        assert!(
            matches!(receiver.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == *hash)
        );
        assert!(outbox.pending_reject(hash).is_none());
    }
    assert!(receiver.try_recv().is_none());
    assert!(outbox.idle_for_test());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_rejection_diagnostics_require_commit_and_activation() {
    let records = capture_rejections();
    let store = store();
    let source = super::super::ingress::remote_source(17.into(), 1).unwrap();
    let hash = tx(803).hash();
    let refusal = || {
        Effect::capacity_refused(
            &hash,
            FullReason::Other("peer pipeline"),
            source,
            &store.state_read().usage,
            &store.budget.limits,
            super::RelayRejectPolicy::EmitIfRemote,
        )
    };
    let (sink, receiver) =
        super::super::relay::production_authority_relay_mailbox(1024, 128).unwrap();
    let mut endpoints = Endpoints::new(
        Arc::new(DummyTxPoolNetwork),
        sink,
        Arc::new(Callbacks::new()),
        None,
        FeeEstimator::new_dummy(),
    );
    let reservation = store
        .outbox
        .reserve(vec![refusal()], Class::Remote)
        .unwrap();
    drop(reservation);
    assert!(!store.outbox.publish_ready(&mut endpoints).unwrap());
    assert!(records.lock().is_empty());
    assert!(store.outbox.idle_for_test());

    let owner = entry(&store, tx(804), Source::Local);
    insert(&store, Arc::clone(&owner));
    replace(&store, Arc::clone(&owner), Phase::Resolve);
    let stale_commit = store.commit_with(|tx| {
        if !tx
            .state
            .owner(&owner.hash_bytes())
            .is_some_and(|current| Arc::ptr_eq(current, &owner))
        {
            return Err(Error::Stale);
        }
        let effect = Effect::capacity_refused(
            &hash,
            FullReason::Other("peer pipeline"),
            source,
            &tx.state.usage,
            tx.limits,
            super::RelayRejectPolicy::EmitIfRemote,
        );
        tx.commit_single(
            owner.hash_bytes(),
            Some(Arc::clone(&owner)),
            None,
            vec![effect],
            Class::Remote,
        )
    });
    assert!(matches!(stale_commit, Err(Error::Stale)));
    assert!(!store.outbox.publish_ready(&mut endpoints).unwrap());
    assert!(records.lock().is_empty());
    assert!(store.outbox.idle_for_test());

    let batch = append(&store.outbox, vec![refusal()]);
    assert!(store.outbox.pending_reject(&hash).is_none());
    assert!(!store.outbox.publish_ready(&mut endpoints).unwrap());
    assert!(records.lock().is_empty());
    batch.activate(&store.outbox);
    assert!(store.outbox.publish_ready(&mut endpoints).unwrap());
    batch.wait(&store.outbox).await.unwrap();
    assert_eq!(records.lock().len(), 1);
    let record = records.lock()[0].clone();
    assert_eq!(record["event"], "committed_rejection");
    assert_eq!(record["hash"], diagnostic_hash(&hash));
    assert_eq!(record["reason"], "Full(\"peer pipeline\")");
    assert_eq!(record["stage"], "ingress");
    assert_eq!(record["source"], "remote");
    assert_eq!(record["peer"], 17);
    assert_eq!(record["resource_observation"], "rejection_preparation");
    assert_eq!(record["accounts"].as_array().unwrap().len(), 5);
    assert!(
        matches!(receiver.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == hash)
    );
    assert!(receiver.try_recv().is_none());
    assert!(store.outbox.pending_reject(&hash).is_none());
    assert!(store.outbox.idle_for_test());
}

#[test]
fn largest_admission_and_missing_parent_notice_shapes_fit_their_reserved_regions() {
    let store = store();
    let outbox = &store.outbox;
    let hash = accept(&store, output_tx(801), 1000, 1, Status::Pending);
    let owner = store.point(&hash).1.unwrap();
    let selected = super::super::membership::entry_snapshot(&owner, Default::default()).unwrap();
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
        let reservation = outbox.reserve(events.clone(), class).unwrap().unwrap();
        drop(reservation);
    }
    let parents = (0..store.budget.limits.per_job.edges)
        .map(|n| tx(n as u32).hash())
        .collect();
    let request = Effect::Relay(TxVerificationResult::UnknownParents {
        peer: 1.into(),
        parents,
    });
    let reservation = outbox
        .reserve(vec![request], Class::Remote)
        .unwrap()
        .unwrap();
    drop(reservation);
    let mut too_many = vec![effect(802); outbox.remote_batch.effects + 1];
    too_many.shrink_to_fit();
    assert!(matches!(
        outbox.reserve(too_many, Class::Remote),
        Err(Error::Full(FullReason::Other("indivisible notice batch")))
    ));
    assert!(!store.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn publisher_abort_keeps_a_running_callback_and_its_batch_owned_until_return() {
    let mut callbacks = Callbacks::new();
    let gate = CallbackGate::on_pending(&mut callbacks);
    let (outbox, endpoints, _) = fixture(callbacks);
    let batch = append(&outbox, vec![callback_effect(803)]);
    batch.activate(&outbox);
    let publisher = tokio::spawn(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
    gate.wait_entered();
    publisher.abort();
    assert!(!publisher.is_finished());
    assert!(!batch.published.load(Ordering::SeqCst));
    assert_eq!(outbox.state.lock().budget.total.used.items, 1);
    gate.release();
    let result = within(publisher).await;
    assert!(result.unwrap_err().is_cancelled());
    assert!(batch.published.load(Ordering::SeqCst));
    assert_eq!(outbox.state.lock().budget.total.used.items, 0);
    assert!(outbox.faulted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn cancelling_the_dedicated_publisher_does_not_join_a_running_callback() {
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
    assert!(signal.is_cancelled());
    assert!(outbox.faulted.load(Ordering::SeqCst));
    assert!(!batch.is_published());
    gate.release();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_selection_excludes_later_activation_and_append() {
    for (initial_count, callback_head) in [(1, true), (2, true), (2, false)] {
        let (entered, mut events) = tokio::sync::mpsc::unbounded_channel();
        let (release, waiting) = std::sync::mpsc::channel();
        let waiting = std::sync::Mutex::new(waiting);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let mut callbacks = Callbacks::new();
        callbacks.register_pending(Box::new(move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                entered.send(()).unwrap();
                waiting
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
        }));
        let (outbox, mut endpoints, receiver) = fixture(callbacks);
        let first = append(
            &outbox,
            vec![if callback_head {
                callback_effect(805)
            } else {
                effect(805)
            }],
        );
        let second = append(&outbox, vec![callback_effect(806)]);
        let third = append(&outbox, vec![effect(807)]);
        let fourth = append(&outbox, vec![effect(808)]);
        first.activate(&outbox);
        if initial_count == 2 {
            second.activate(&outbox);
        }
        fourth.activate(&outbox);
        let publishing = Arc::clone(&outbox);
        let operation = tokio::spawn(async move {
            let result = publishing.publish_ready(&mut endpoints);
            (result, endpoints)
        });
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        second.activate(&outbox);
        third.activate(&outbox);
        let fifth = append(&outbox, vec![effect(809)]);
        fifth.activate(&outbox);
        outbox.close();
        release.send(()).unwrap();
        let (result, endpoints) = operation.await.unwrap();
        assert!(result.unwrap());
        assert!(first.published.load(Ordering::SeqCst));
        assert_eq!(second.published.load(Ordering::SeqCst), initial_count == 2);
        for batch in [&third, &fourth, &fifth] {
            assert!(!batch.published.load(Ordering::SeqCst));
        }
        Arc::clone(&outbox)
            .run(endpoints, CancellationToken::new())
            .await
            .unwrap();
        for nonce in 805..=809 {
            assert!(
                matches!(receiver.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == tx(nonce).hash())
            );
        }
        assert!(receiver.try_recv().is_none());
        assert!(outbox.drained());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn later_callback_observes_prior_batch_settled_and_released() {
    for cancel in [false, true] {
        let (entered, mut events) = tokio::sync::mpsc::unbounded_channel();
        let (release, waiting) = std::sync::mpsc::channel();
        let waiting = std::sync::Mutex::new(waiting);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let mut callbacks = Callbacks::new();
        callbacks.register_pending(Box::new(move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                entered.send(()).unwrap();
                waiting
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
        }));
        let (outbox, endpoints, _) = fixture(callbacks);
        let first = append(&outbox, vec![callback_effect(809)]);
        let second = append(&outbox, vec![callback_effect(810)]);
        first.activate(&outbox);
        second.activate(&outbox);
        if !cancel {
            outbox.close();
        }
        let publisher = tokio::spawn(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        first.wait(&outbox).await.unwrap();
        assert_eq!(outbox.state.lock().budget.total.used.items, 1);
        assert_eq!(Arc::strong_count(&first), 1);
        let released = Arc::downgrade(&first);
        drop(first);
        assert!(released.upgrade().is_none());
        assert!(!second.published.load(Ordering::SeqCst));
        if cancel {
            publisher.abort();
            assert!(!publisher.is_finished());
        }
        release.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), publisher)
            .await
            .unwrap();
        if cancel {
            assert!(result.unwrap_err().is_cancelled());
            assert!(outbox.faulted.load(Ordering::SeqCst));
            outbox.close();
        } else {
            result.unwrap().unwrap();
            assert!(!outbox.faulted.load(Ordering::SeqCst));
        }
        assert!(second.published.load(Ordering::SeqCst));
        assert!(outbox.drained());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unregistered_callback_prefix_is_bounded_without_a_blocking_boundary() {
    let (outbox, mut endpoints, receiver) = fixture(Callbacks::new());
    let selected = match callback_effect(811).callback().unwrap().clone() {
        CallbackEvent::Pending(entry) => entry,
        _ => panic!("expected pending callback fixture"),
    };
    let variants = [
        CallbackEvent::Pending(selected.clone()),
        CallbackEvent::Proposed(selected.clone()),
        CallbackEvent::Reject(selected, Reject::Full("fixture".into())),
    ];
    let expected: Vec<_> = (0..PUBLISH_BATCH_LIMIT + 1)
        .map(|i| tx(812 + u32::try_from(i).unwrap()).hash())
        .collect();
    let batches: Vec<_> = expected
        .iter()
        .enumerate()
        .map(|(index, hash)| {
            let batch = append(
                &outbox,
                vec![Effect::Accepted {
                    callback: Box::new(variants[index % variants.len()].clone()),
                    relay: TxVerificationResult::Reject {
                        tx_hash: hash.clone(),
                    },
                }],
            );
            batch.activate(&outbox);
            batch
        })
        .collect();
    outbox.close();
    // An unconditional outer block_in_place would panic inside this LocalSet.
    tokio::task::LocalSet::new()
        .run_until(async {
            assert!(outbox.publish_ready(&mut endpoints).unwrap());
            assert!(
                batches[..PUBLISH_BATCH_LIMIT]
                    .iter()
                    .all(|batch| batch.published.load(Ordering::SeqCst))
            );
            assert!(
                !batches[PUBLISH_BATCH_LIMIT]
                    .published
                    .load(Ordering::SeqCst)
            );
            assert_eq!(outbox.state.lock().budget.total.used.items, 1);
            assert!(outbox.publish_ready(&mut endpoints).unwrap());
            assert!(!outbox.publish_ready(&mut endpoints).unwrap());
        })
        .await;
    assert!(!endpoints.callbacks_disabled);
    assert_relayed_rejects(&receiver, &expected);
    assert!(outbox.drained());
}

#[test]
fn completion_wakes_only_its_batch_and_preserves_multiple_and_cancelled_waiters() {
    let (outbox, mut endpoints, receiver) = fixture(Callbacks::new());
    let batches = (900..916)
        .map(|nonce| append(&outbox, vec![effect(nonce)]))
        .collect::<Vec<_>>();
    let mut waiters = batches
        .iter()
        .flat_map(|batch| {
            [
                Some(Box::pin(batch.wait(&outbox))),
                Some(Box::pin(batch.wait(&outbox))),
            ]
        })
        .collect::<Vec<_>>();
    let counters: Vec<_> = (0..waiters.len()).map(|_| WakeCounter::new()).collect();
    let wakers: Vec<_> = counters.iter().map(WakeCounter::waker).collect();
    for (waiter, waker) in waiters.iter_mut().zip(&wakers) {
        assert!(
            waiter
                .as_mut()
                .unwrap()
                .as_mut()
                .poll(&mut std::task::Context::from_waker(waker))
                .is_pending()
        );
    }
    // Dropping one listener unregisters it without cancelling its batch or
    // the other listener. Closing likewise leaves committed work pending.
    const CANCELLED: usize = 5;
    drop(waiters[CANCELLED].take());
    outbox.close();
    assert!(counters.iter().all(|counter| counter.wakes() == 0));
    for (published, batch) in batches.iter().enumerate() {
        batch.activate(&outbox);
        assert!(outbox.publish_ready(&mut endpoints).unwrap());
        for (index, ((waiter, waker), counter)) in
            waiters.iter_mut().zip(&wakers).zip(&counters).enumerate()
        {
            assert_eq!(
                counter.wakes(),
                usize::from(index / 2 <= published && index != CANCELLED),
                "listener {index}, published batch {published}"
            );
            if let Some(waiting) = waiter.as_mut() {
                let polled = waiting
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(waker));
                if index / 2 == published {
                    assert!(matches!(polled, std::task::Poll::Ready(Ok(()))));
                    drop(waiter.take());
                } else {
                    // Model promptly repolling handlers between completions;
                    // the shared broadcast would repeatedly wake these tasks.
                    assert!(polled.is_pending());
                }
            }
        }
    }
    assert!(waiters.iter().all(Option::is_none));
    assert!(outbox.drained());
    let expected: Vec<_> = (900..916).map(|n| tx(n).hash()).collect();
    assert_relayed_rejects(&receiver, &expected);
}

#[test]
fn store_fault_and_publisher_cancellation_wake_every_unfinished_batch() {
    for (cancel, close_first) in [(false, true), (true, true), (true, false)] {
        let store = store();
        let outbox = Arc::clone(&store.outbox);
        let (_, mut endpoints, _receiver) = fixture(Callbacks::new());
        let finished = append(&outbox, vec![effect(920)]);
        finished.activate(&outbox);
        assert!(outbox.publish_ready(&mut endpoints).unwrap());
        let batches = [
            append(&outbox, vec![effect(921)]),
            append(&outbox, vec![effect(922)]),
        ];
        let counters = batches.each_ref().map(|_| WakeCounter::new());
        let wakers = counters.each_ref().map(WakeCounter::waker);
        let mut waiters = batches
            .each_ref()
            .map(|batch| Box::pin(batch.wait(&outbox)));
        for (waiter, waker) in waiters.iter_mut().zip(&wakers) {
            assert!(
                waiter
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(waker))
                    .is_pending()
            );
        }
        let mut publisher = Box::pin(Arc::clone(&outbox).run(endpoints, CancellationToken::new()));
        poll_pending(publisher.as_mut());
        if close_first {
            outbox.close();
        }
        assert!(counters.iter().all(|counter| counter.wakes() == 0));
        if !cancel {
            store.fault();
            assert!(counters.iter().all(|counter| counter.wakes() > 0));
        }
        drop(publisher);
        for ((waiter, waker), counter) in waiters.iter_mut().zip(&wakers).zip(&counters) {
            assert!(counter.wakes() > 0);
            assert!(matches!(
                waiter
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(waker)),
                std::task::Poll::Ready(Err(Error::Fault(_)))
            ));
        }
        // Late listeners observe Fault on unfinished batches and Ok on finished ones.
        assert!(matches!(
            Box::pin(batches[0].wait(&outbox))
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop())),
            std::task::Poll::Ready(Err(Error::Fault(_)))
        ));
        assert!(matches!(
            Box::pin(finished.wait(&outbox))
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop())),
            std::task::Poll::Ready(Ok(()))
        ));
        assert!(
            batches
                .iter()
                .all(|batch| !batch.published.load(Ordering::SeqCst))
        );
        assert_eq!(outbox.state.lock().budget.total.used.items, 2);
        assert!(!outbox.drained());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_fault_wakes_later_batch_before_the_next_callback_returns() {
    let store = store();
    let outbox = Arc::clone(&store.outbox);
    let first = append(&outbox, vec![effect(930)]);
    let second = append(&outbox, vec![callback_effect(931)]);
    let last = append(&outbox, vec![effect(932)]);
    let counter = WakeCounter::new();
    let waker = counter.waker();
    let mut waiter = Box::pin(last.wait(&outbox));
    assert!(
        waiter
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending()
    );
    let (entered, mut events) = tokio::sync::mpsc::unbounded_channel();
    let (release, waiting) = std::sync::mpsc::channel();
    let waiting = std::sync::Mutex::new(waiting);
    let mut callbacks = Callbacks::new();
    callbacks.register_pending(Box::new(move |_| {
        entered.send(()).unwrap();
        waiting
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
    }));
    let (_, mut endpoints, _receiver) = fixture(callbacks);
    first.activate(&outbox);
    second.activate(&outbox);
    // The first release cannot subtract its charge from this ledger. Other
    // counters still release, and publication reaches the next callback.
    outbox.state.lock().budget.ordinary.used.bytes = 0;
    let publishing = Arc::clone(&outbox);
    let publisher = tokio::spawn(async move { publishing.publish_ready(&mut endpoints) });
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    let woke_before_callback_return = counter.wakes() > 0;
    let failed_while_callback_waits = waiter
        .as_mut()
        .poll(&mut std::task::Context::from_waker(&waker));
    let first_completed = Box::pin(first.wait(&outbox))
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
    // Always release and join before asserting the recorded ordering.
    release.send(()).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), publisher)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    );
    assert!(woke_before_callback_return);
    assert!(matches!(
        failed_while_callback_waits,
        std::task::Poll::Ready(Err(Error::Fault(_)))
    ));
    assert!(matches!(first_completed, std::task::Poll::Ready(Ok(()))));
    assert!(second.published.load(Ordering::SeqCst));
    assert!(!last.published.load(Ordering::SeqCst));
    let state = outbox.state.lock();
    assert_eq!(state.budget.total.used.items, 1);
    assert_eq!(state.budget.total.used.bytes, last.charge.bytes);
}

#[test]
fn unappended_release_fault_wakes_committed_waiter_without_a_publisher() {
    let (outbox, _, _receiver) = fixture(Callbacks::new());
    let batch = append(&outbox, vec![effect(940)]);
    let reservation = outbox.reserve(vec![effect(941)], Class::Trusted).unwrap();
    let counter = WakeCounter::new();
    let waker = counter.waker();
    let mut waiter = Box::pin(batch.wait(&outbox));
    assert!(
        waiter
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending()
    );
    outbox.state.lock().budget.ordinary.used.bytes = 0;
    drop(reservation);
    assert!(counter.wakes() > 0);
    assert!(matches!(
        waiter
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker)),
        std::task::Poll::Ready(Err(Error::Fault(_)))
    ));
    assert!(!batch.published.load(Ordering::SeqCst));
    let state = outbox.state.lock();
    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.budget.total.used.items, 1);
    assert_eq!(state.budget.total.used.bytes, batch.charge.bytes);
}

#[test]
fn try_publish_skips_idle_wakeup_but_wakes_after_contention() {
    let (outbox, endpoints, _receiver) = fixture(Callbacks::new());
    *outbox.publisher.lock() = Some(endpoints);

    // 1. Clean single-batch drain leaves the queue empty and does not emit a
    //    spurious `outbox.changed` wake to an already-idle background owner.
    let batch = append(&outbox, vec![effect(950)]);
    batch.activate(&outbox);
    let mut idle_wait = Box::pin(outbox.changed.notified());
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    // Register the waiter BEFORE calling `try_publish` (draining the permit from `activate`).
    let _ = idle_wait.as_mut().poll(&mut cx);
    let mut post_drain_wait = Box::pin(outbox.changed.notified());
    assert!(post_drain_wait.as_mut().poll(&mut cx).is_pending());
    assert!(outbox.try_publish().unwrap());
    assert!(batch.published.load(Ordering::SeqCst));
    assert!(post_drain_wait.as_mut().poll(&mut cx).is_pending());

    // 2. Contending on a held `publisher` lock sets `publisher_contended`, so
    //    even an empty `try_publish` (`progress == false`) after release still
    //    wakes `outbox.changed` and prevents a missed shutdown or late batch.
    let held = outbox.publisher.lock();
    assert!(!outbox.try_publish().unwrap());
    assert!(outbox.publisher_contended.load(Ordering::SeqCst));
    drop(held);
    assert!(!outbox.try_publish().unwrap());
    assert!(post_drain_wait.as_mut().poll(&mut cx).is_ready());
    assert!(!outbox.publisher_contended.load(Ordering::SeqCst));
}

fn installed_outbox(
    callbacks: Callbacks,
    recent: Option<Arc<RecentReject>>,
) -> (Arc<Outbox>, RelayReceiver, u64) {
    let (outbox, mut endpoints, receiver) = fixture(callbacks);
    endpoints.recent = recent;
    *outbox.publisher.lock() = Some(endpoints);
    let epoch = outbox.wake_epoch.load(Ordering::SeqCst);
    (outbox, receiver, epoch)
}

#[test]
fn nonblocking_inline_publish_respects_blocking_boundaries_fifo_order_and_contention() {
    use std::sync::atomic::AtomicUsize;

    // 1. Callback-free accepted batch publishes inline without waking publisher.
    let (outbox, receiver, epoch) = installed_outbox(Callbacks::new(), None);
    let batch = append(&outbox, vec![callback_effect(951)]);
    batch.activate_nonblocking(&outbox);
    assert!(batch.is_published());
    assert_eq!(outbox.wake_epoch.load(Ordering::SeqCst), epoch);
    assert_relayed_rejects(&receiver, &[tx(951).hash()]);

    // 2. Non-blocking head publishes inline while registered-callback follower defers & wakes publisher.
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let mut callbacks = Callbacks::new();
    callbacks.register_pending(Box::new(move |_| {
        calls_cb.fetch_add(1, Ordering::SeqCst);
    }));
    let (outbox, receiver, epoch) = installed_outbox(callbacks, None);
    let batch_a = append(&outbox, vec![effect(962)]);
    let batch_b = append(&outbox, vec![callback_effect(963)]);
    batch_b.ready.store(true, Ordering::SeqCst);
    batch_a.activate_nonblocking(&outbox);
    assert!(batch_a.is_published() && !batch_b.is_published());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(outbox.wake_epoch.load(Ordering::SeqCst) > epoch);
    assert_relayed_rejects(&receiver, &[tx(962).hash()]);
    assert!(outbox.try_publish().unwrap());
    assert!(batch_b.is_published() && outbox.idle_for_test());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 3. Rejection with `recent_reject` DB write defers to publisher.
    let dir = tempfile::tempdir().unwrap();
    let recent = Arc::new(RecentReject::new(dir.path(), 1, 1024 * 1024).unwrap());
    let (outbox, _, _) = installed_outbox(Callbacks::new(), Some(recent));
    let rej = Effect::rejected(
        &tx(953).hash(),
        Reject::RBFRejected("low".into()),
        None,
        true,
    )
    .unwrap();
    let batch = append(&outbox, vec![rej]);
    batch.activate_nonblocking(&outbox);
    assert!(!batch.is_published());
    assert!(outbox.try_publish().unwrap());
    assert!(batch.is_published());

    // 4. Follower activating before unready head defers; head flat-combines FIFO without wakeup.
    let (outbox, receiver, epoch) = installed_outbox(Callbacks::new(), None);
    let batch_a = append(&outbox, vec![callback_effect(960)]);
    let batch_b = append(&outbox, vec![callback_effect(961)]);
    batch_b.activate_nonblocking(&outbox);
    assert!(!batch_a.is_published() && !batch_b.is_published());
    assert_eq!(outbox.wake_epoch.load(Ordering::SeqCst), epoch);
    assert!(receiver.try_recv().is_none());
    batch_a.activate_nonblocking(&outbox);
    assert!(batch_a.is_published() && batch_b.is_published() && outbox.idle_for_test());
    assert_eq!(outbox.wake_epoch.load(Ordering::SeqCst), epoch);
    assert_relayed_rejects(&receiver, &[tx(960).hash(), tx(961).hash()]);

    // 5. Contending on a held `publisher` lock records contention without spurious wakeup;
    //    subsequent inline pass drains both and clears the flag.
    let (outbox, receiver, epoch) = installed_outbox(Callbacks::new(), None);
    let batch_a = append(&outbox, vec![effect(964)]);
    let held = outbox.publisher.lock();
    batch_a.activate_nonblocking(&outbox);
    assert!(!batch_a.is_published() && outbox.publisher_contended.load(Ordering::SeqCst));
    assert_eq!(outbox.wake_epoch.load(Ordering::SeqCst), epoch);
    drop(held);
    let batch_b = append(&outbox, vec![effect(965)]);
    batch_b.activate_nonblocking(&outbox);
    assert!(batch_a.is_published() && batch_b.is_published());
    assert!(!outbox.publisher_contended.load(Ordering::SeqCst));
    assert_eq!(outbox.wake_epoch.load(Ordering::SeqCst), epoch);
    assert_relayed_rejects(&receiver, &[tx(964).hash(), tx(965).hash()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nonblocking_inline_publish_concurrent_stress_never_loses_wakeups() {
    let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
    let (outbox, endpoints, _receiver) = fixture(Callbacks::new());
    let (publisher, _) =
        Arc::clone(&outbox).spawn_dedicated(&handle, endpoints, CancellationToken::new());

    let barrier = Arc::new(std::sync::Barrier::new(8));
    let threads: Vec<_> = (0..8usize)
        .map(|tid| {
            let outbox = Arc::clone(&outbox);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                (0..64usize)
                    .map(|i| {
                        let seed = (tid * 1000 + i) as u32 + 10_000;
                        let batch = append(&outbox, vec![effect(seed)]);
                        batch.activate_nonblocking(&outbox);
                        batch
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let all_batches: Vec<_> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    for batch in all_batches {
        within(batch.wait(&outbox)).await.unwrap();
    }
    outbox.close();
    within(publisher).await.unwrap().unwrap();
    assert!(outbox.idle_for_test());
}

#[test]
fn trusted_batch_bytes_fits_max_unknown_parents_on_small_pool() {
    let mut cfg = config();
    cfg.max_tx_pool_size = 512 * 1024;
    let store = store_with_config(&cfg);
    let parents = (0..store.budget.limits.per_job.edges)
        .map(|n| tx(50_000 + n as u32).hash())
        .collect();
    let request = Effect::Relay(TxVerificationResult::UnknownParents {
        peer: 3.into(),
        parents,
    });
    for class in [Class::Remote, Class::Trusted] {
        let reservation = store
            .outbox
            .reserve(vec![request.clone()], class)
            .expect("maximum UnknownParents batch must fit both Remote and Trusted limits")
            .unwrap();
        drop(reservation);
    }
    assert!(store.outbox.idle_for_test());
}

#[test]
fn nonblocking_callbacks_publish_inline_while_active_fee_estimator_defers_to_publisher() {
    use std::sync::atomic::AtomicUsize;

    let make_callbacks = |calls: &Arc<AtomicUsize>| {
        let calls_pending = Arc::clone(calls);
        let calls_proposed = Arc::clone(calls);
        let calls_reject = Arc::clone(calls);
        let mut callbacks = Callbacks::new();
        callbacks.register_nonblocking(
            Some(Box::new(move |_| {
                calls_pending.fetch_add(1, Ordering::SeqCst);
            })),
            Some(Box::new(move |_| {
                calls_proposed.fetch_add(1, Ordering::SeqCst);
            })),
            Some(Box::new(move |_, _| {
                calls_reject.fetch_add(1, Ordering::SeqCst);
            })),
        );
        Arc::new(callbacks)
    };

    // 1. Default Dummy estimator + non-blocking callbacks publishes Pending & Reject inline.
    let calls = Arc::new(AtomicUsize::new(0));
    let pool = store();
    let (sink, receiver) =
        super::super::relay::production_authority_relay_mailbox(1024, 128).unwrap();
    let endpoints = Endpoints::new(
        Arc::new(DummyTxPoolNetwork),
        sink,
        make_callbacks(&calls),
        None,
        FeeEstimator::new_dummy(),
    );
    let outbox = Arc::clone(&pool.outbox);
    *outbox.publisher.lock() = Some(endpoints);
    let epoch = outbox.wake_epoch.load(Ordering::SeqCst);

    let batch = append(&outbox, vec![callback_effect(970)]);
    batch.activate_nonblocking(&outbox);
    assert!(batch.is_published());
    assert_eq!(outbox.wake_epoch.load(Ordering::SeqCst), epoch);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_relayed_rejects(&receiver, &[tx(970).hash()]);

    let fixture_store = store();
    let hash = accept(&fixture_store, output_tx(971), 100, 10, Status::Pending);
    let owner = fixture_store.point(&hash).1.unwrap();
    let snap = super::super::membership::entry_snapshot(&owner, Default::default()).unwrap();
    let rej = Effect::removed(&owner, Reject::RBFRejected("replaced".into()), Some(snap)).unwrap();
    let batch_rej = append(&outbox, vec![rej]);
    batch_rej.activate_nonblocking(&outbox);
    assert!(batch_rej.is_published());
    assert_eq!(outbox.wake_epoch.load(Ordering::SeqCst), epoch);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 2. Active WeightUnitsFlow estimator acquires a write lock on Pending, so Pending
    //    defers to the background publisher while Proposed & Reject stay inline.
    let wuf_calls = Arc::new(AtomicUsize::new(0));
    let wuf_pool = store();
    let (wuf_sink, _) = super::super::relay::production_authority_relay_mailbox(1024, 128).unwrap();
    *wuf_pool.outbox.publisher.lock() = Some(Endpoints::new(
        Arc::new(DummyTxPoolNetwork),
        wuf_sink,
        make_callbacks(&wuf_calls),
        None,
        FeeEstimator::new_weight_units_flow(),
    ));
    let wuf_epoch = wuf_pool.outbox.wake_epoch.load(Ordering::SeqCst);
    let wuf_rej = Effect::removed(
        &owner,
        Reject::RBFRejected("replaced".into()),
        Some(super::super::membership::entry_snapshot(&owner, Default::default()).unwrap()),
    )
    .unwrap();
    let batch_wuf_rej = append(&wuf_pool.outbox, vec![wuf_rej]);
    batch_wuf_rej.activate_nonblocking(&wuf_pool.outbox);
    assert!(batch_wuf_rej.is_published());
    assert_eq!(wuf_pool.outbox.wake_epoch.load(Ordering::SeqCst), wuf_epoch);

    let batch_wuf_pending = append(&wuf_pool.outbox, vec![callback_effect(973)]);
    batch_wuf_pending.activate_nonblocking(&wuf_pool.outbox);
    assert!(!batch_wuf_pending.is_published());
    assert!(wuf_pool.outbox.wake_epoch.load(Ordering::SeqCst) > wuf_epoch);

    // 3. ConfirmationFraction acquires a write lock on both Pending and Reject, so both defer.
    let cf_calls = Arc::new(AtomicUsize::new(0));
    let cf_pool = store();
    let (cf_sink, _) = super::super::relay::production_authority_relay_mailbox(1024, 128).unwrap();
    let estimator = FeeEstimator::new_confirmation_fraction();
    *cf_pool.outbox.publisher.lock() = Some(Endpoints::new(
        Arc::new(DummyTxPoolNetwork),
        cf_sink,
        make_callbacks(&cf_calls),
        None,
        estimator.clone(),
    ));
    let cf_epoch = cf_pool.outbox.wake_epoch.load(Ordering::SeqCst);
    let batch_cf_pending = append(&cf_pool.outbox, vec![callback_effect(974)]);
    batch_cf_pending.activate_nonblocking(&cf_pool.outbox);
    assert!(!batch_cf_pending.is_published());
    assert!(cf_pool.outbox.wake_epoch.load(Ordering::SeqCst) > cf_epoch);

    // 4. Panic in a non-blocking callback disables callbacks without disabling FeeEstimator.
    let mut panicking = Callbacks::new();
    panicking.register_nonblocking(Some(Box::new(|_| panic!("boom"))), None, None);
    let (sink2, _receiver2) =
        super::super::relay::production_authority_relay_mailbox(1024, 128).unwrap();
    let mut ep2 = Endpoints::new(
        Arc::new(DummyTxPoolNetwork),
        sink2,
        Arc::new(panicking),
        None,
        estimator,
    );
    ep2.publish_batch(&[callback_effect(972)]);
    assert!(ep2.callbacks_disabled);
    assert!(!ep2.estimator_disabled);
}
