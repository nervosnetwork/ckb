use super::*;
use crate::service::TxVerificationResult;
use ckb_network::PeerIndex;
use ckb_types::packed::Byte32;
use futures_util::FutureExt;
use std::{collections::HashSet, mem::size_of};

fn authority_relay_mailbox(
    max_items: usize,
    max_bytes: usize,
    max_parents: usize,
) -> Result<(RelaySink, RelayReceiver), RelayMailboxConfigError> {
    let minimum_bytes = minimum_relay_mailbox_bytes(max_parents)?;
    authority_relay_mailbox_with_minimum(max_items, max_bytes, minimum_bytes)
}

impl RelayReceiver {
    pub(in crate::authority) fn observation(&self) -> (usize, usize) {
        let state = self.inner.state.lock();
        (state.queue.len(), state.bytes)
    }

    pub(in crate::authority) fn corrupt_bytes_for_test(&self, bytes: usize) {
        self.inner.state.lock().bytes = bytes;
    }
}

const TEST_BYTES: usize = 16 * 1024;
const TEST_MAX_PARENTS: usize = 64;

fn hash(b: u8) -> Byte32 {
    Byte32::new([b; 32])
}
fn ok(peer: Option<PeerIndex>, b: u8) -> TxVerificationResult {
    TxVerificationResult::Ok {
        original_peer: peer,
        tx_hash: hash(b),
    }
}
fn reject(b: u8) -> TxVerificationResult {
    TxVerificationResult::Reject { tx_hash: hash(b) }
}
fn withdraw(b: u8) -> TxVerificationResult {
    TxVerificationResult::Withdraw { tx_hash: hash(b) }
}

#[test]
fn uak_relay_mailbox_wakes_on_high_watermark_and_order_barriers() {
    let (sink, receiver) = authority_relay_mailbox(4, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
    for batch in [0, 3] {
        for (index, wakes) in [(1, false), (2, true), (3, false)] {
            assert_eq!(
                sink.publish(reject(batch + index)),
                RelayMailboxDisposition::Exact
            );
            assert_eq!(receiver.wait_for_drain().now_or_never().is_some(), wakes);
        }
        assert_eq!(receiver.drain(3).len(), 3);
    }
    assert_eq!(
        sink.publish(TxVerificationResult::GenerationReset),
        RelayMailboxDisposition::Exact
    );
    assert!(receiver.wait_for_drain().now_or_never().is_some());
    assert!(matches!(
        receiver.try_recv(),
        Some(TxVerificationResult::GenerationReset)
    ));

    assert_eq!(
        sink.publish(TxVerificationResult::UnknownParents {
            peer: PeerIndex::from(12),
            parents: [hash(7)].into_iter().collect(),
        }),
        RelayMailboxDisposition::Exact
    );
    assert!(receiver.wait_for_drain().now_or_never().is_some());
}

#[test]
fn uak_production_relay_mailbox_fits_reset_and_one_maximum_parent_frontier() {
    assert!(matches!(
        authority_relay_mailbox(2, 256, 32),
        Err(RelayMailboxConfigError::ByteLimit)
    ));
    let (sink, receiver) = production_authority_relay_mailbox(2, TEST_MAX_PARENTS).unwrap();
    let parents: HashSet<_> = (0..TEST_MAX_PARENTS)
        .map(|index| {
            let mut bytes = [0u8; 32];
            bytes[..size_of::<usize>()].copy_from_slice(&index.to_le_bytes());
            Byte32::new(bytes)
        })
        .collect();
    let hint = || TxVerificationResult::UnknownParents {
        peer: 10.into(),
        parents: parents.clone(),
    };
    assert_eq!(sink.publish(ok(None, 1)), RelayMailboxDisposition::Exact);
    assert_eq!(sink.publish(hint()), RelayMailboxDisposition::Exact);
    assert_eq!(sink.publish(hint()), RelayMailboxDisposition::Unavailable);
    assert_eq!(
        sink.publish(ok(None, 1)),
        RelayMailboxDisposition::Reconciled
    );
    for _ in 0..2 {
        assert!(
            matches!(receiver.try_recv(), Some(TxVerificationResult::Ok { tx_hash, .. }) if tx_hash == hash(1))
        );
    }
    assert_eq!(receiver.observation(), (0, 0));
    assert_eq!(
        sink.publish(TxVerificationResult::GenerationReset),
        RelayMailboxDisposition::Exact
    );
    assert_eq!(sink.publish(hint()), RelayMailboxDisposition::Exact);
    assert!(matches!(
        receiver.try_recv(),
        Some(TxVerificationResult::GenerationReset)
    ));
    assert!(
        matches!(receiver.try_recv(), Some(TxVerificationResult::UnknownParents { parents, .. }) if parents.len() == TEST_MAX_PARENTS)
    );
}

#[test]
fn relay_batch_drain_matches_single_receive_order_for_every_prefix() {
    for limit in [0, 1, 2, 3, 4, usize::MAX] {
        let (sink, receiver) = authority_relay_mailbox(4, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
        let parents: HashSet<_> = [hash(9)].into_iter().collect();
        for result in [
            reject(1),
            TxVerificationResult::GenerationReset,
            TxVerificationResult::UnknownParents {
                peer: 3.into(),
                parents: parents.clone(),
            },
            ok(Some(4.into()), 4),
        ] {
            assert_eq!(sink.publish(result), RelayMailboxDisposition::Exact);
        }
        let mut drained = receiver.drain(limit);
        assert_eq!(drained.len(), limit.min(4));
        assert_eq!(receiver.observation().0, 4 - drained.len());
        drained.extend(std::iter::from_fn(|| receiver.try_recv()));
        assert!(matches!(
            drained.as_slice(),
            [
                TxVerificationResult::Reject { tx_hash: r },
                TxVerificationResult::GenerationReset,
                TxVerificationResult::UnknownParents { peer, parents: found },
                TxVerificationResult::Ok { original_peer, tx_hash: a },
            ] if *r == hash(1) && *peer == PeerIndex::from(3) && *found == parents
                && *original_peer == Some(PeerIndex::from(4)) && *a == hash(4)
        ));
        assert_eq!(receiver.observation(), (0, 0));
    }
}

#[test]
fn eviction_bursts_preserve_accepted_prefix_before_reset_for_reject_and_withdraw() {
    let peer = Some(PeerIndex::from(7));
    for is_withdraw in [false, true] {
        for accepted in 1..=4 {
            let (sink, receiver) =
                authority_relay_mailbox(4, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
            for b in 42..42 + accepted {
                sink.publish(ok(peer, b));
            }
            for b in 1..=12 {
                sink.publish(if is_withdraw { withdraw(b) } else { reject(b) });
                assert!(receiver.observation().0 <= 4);
            }
            let kept = accepted.min(2);
            let len = usize::from(kept) + 2;
            assert_eq!(
                receiver.observation(),
                (len, len * size_of::<TxVerificationResult>())
            );
            for b in 42..42 + kept {
                assert!(matches!(
                    receiver.try_recv(),
                    Some(TxVerificationResult::Ok { original_peer, tx_hash })
                        if tx_hash == hash(b) && original_peer == peer
                ));
            }
            assert!(matches!(
                receiver.try_recv(),
                Some(TxVerificationResult::GenerationReset)
            ));
            match receiver.try_recv() {
                Some(TxVerificationResult::Withdraw { tx_hash }) if is_withdraw => {
                    assert_eq!(tx_hash, hash(12))
                }
                Some(TxVerificationResult::Reject { tx_hash }) if !is_withdraw => {
                    assert_eq!(tx_hash, hash(12))
                }
                other => panic!("unexpected tail result: {other:?}"),
            }
            assert_eq!(receiver.observation(), (0, 0));
        }
    }
}

#[test]
fn interleaved_rejections_overflow_order_and_explicit_reset() {
    use TxVerificationResult::{GenerationReset, Ok, Reject};

    let peer = Some(PeerIndex::from(7));
    // 1. Only acceptance at the very end of the production queue survives rejection overflow.
    let slots = crate::authority::service::RELAY_MAILBOX_MAX_ITEMS;
    let (sink, receiver) = production_authority_relay_mailbox(slots, slots).unwrap();
    for index in 1..slots {
        let mut h = [0u8; 32];
        h[..size_of::<usize>()].copy_from_slice(&index.to_le_bytes());
        sink.publish(Reject {
            tx_hash: Byte32::new(h),
        });
    }
    sink.publish(ok(peer, 2));
    assert_eq!(receiver.observation().0, slots);
    sink.publish(reject(3));
    assert!(matches!(
        receiver.drain(slots).as_slice(),
        [GenerationReset, Ok { original_peer, tx_hash }, Reject { tx_hash: last }]
            if *original_peer == peer && *tx_hash == hash(2) && *last == hash(3)
    ));

    // 2. Wrapped deque hitting byte limit before item limit preserves accepted order.
    let bytes = 4 * size_of::<TxVerificationResult>();
    let (sink, receiver) = authority_relay_mailbox(5, bytes, 0).unwrap();
    for _ in 0..4 {
        sink.publish(reject(0));
        receiver.try_recv().unwrap();
    }
    for r in [ok(peer, 1), reject(2), reject(3), ok(peer, 4), ok(peer, 5)] {
        sink.publish(r);
    }
    assert_eq!(receiver.observation(), (4, bytes));
    assert!(matches!(
        receiver.drain(5).as_slice(),
        [Ok { tx_hash: a, .. }, GenerationReset, Ok { tx_hash: b, .. }, Ok { tx_hash: c, .. }]
            if *a == hash(1) && *b == hash(4) && *c == hash(5)
    ));
    assert_eq!(receiver.observation(), (0, 0));

    // 3. Overflow preserves prior order only when reset + new result fit.
    for slots in [3, 4] {
        let (sink, receiver) =
            authority_relay_mailbox(slots, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
        sink.publish(GenerationReset);
        sink.publish(ok(None, 1));
        for _ in 2..slots {
            sink.publish(reject(9));
        }
        assert_eq!(
            sink.publish(ok(None, 2)),
            RelayMailboxDisposition::Reconciled
        );
        if slots == 4 {
            assert!(matches!(receiver.try_recv(), Some(GenerationReset)));
            assert!(matches!(receiver.try_recv(), Some(Ok { tx_hash, .. }) if tx_hash == hash(1)));
        }
        assert!(matches!(receiver.try_recv(), Some(GenerationReset)));
        assert!(matches!(receiver.try_recv(), Some(Ok { tx_hash, .. }) if tx_hash == hash(2)));
        assert_eq!(receiver.observation(), (0, 0));
    }

    // 4. Explicit reset supersedes a byte-limited backlog.
    let (sink, receiver) = authority_relay_mailbox(8, bytes, 0).unwrap();
    for b in 0..5 {
        sink.publish(ok(None, b));
    }
    assert_eq!(receiver.observation(), (4, bytes));
    assert_eq!(
        sink.publish(GenerationReset),
        RelayMailboxDisposition::Reconciled
    );
    assert!(matches!(receiver.drain(8).as_slice(), [GenerationReset]));
    assert_eq!(receiver.observation(), (0, 0));
}

#[test]
fn relay_batch_drain_and_metrics_follow_bounded_backlog_reset_and_accounting_corruption() {
    ckb_metrics::METRICS_SERVICE_ENABLED.set(true).unwrap();
    let metrics = ckb_metrics::handle().unwrap();
    let resets = &metrics.ckb_relay_tx_verify_result_queue_resets;
    assert_eq!((resets.capacity.get(), resets.accounting.get()), (0, 0));

    // Partial drain across overflow reset.
    let (sink, receiver) = authority_relay_mailbox(2, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
    for b in [1, 2, 3] {
        sink.publish(reject(b));
    }
    assert!(matches!(
        receiver.drain(1).as_slice(),
        [TxVerificationResult::GenerationReset]
    ));
    assert!(
        matches!(receiver.drain(8).as_slice(), [TxVerificationResult::Reject { tx_hash }] if *tx_hash == hash(3))
    );
    assert_eq!(receiver.observation(), (0, 0));
    assert_eq!(resets.capacity.get(), 1);

    let (sink, receiver) = authority_relay_mailbox(4, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
    assert_eq!(
        (
            metrics.ckb_relay_tx_verify_result_queue_capacity.get(),
            metrics.ckb_relay_tx_verify_result_queue_size.get()
        ),
        (4, 0)
    );
    for b in 0..6 {
        sink.publish(reject(b));
        let observed = metrics.ckb_relay_tx_verify_result_queue_size.get();
        assert!((1..=4).contains(&observed) && observed == receiver.observation().0 as i64);
    }
    assert_eq!(resets.capacity.get(), 2);
    assert!(matches!(
        receiver.try_recv(),
        Some(TxVerificationResult::GenerationReset)
    ));
    assert_eq!(metrics.ckb_relay_tx_verify_result_queue_size.get(), 2);
    assert_eq!(receiver.drain(4).len(), 2);
    assert_eq!(metrics.ckb_relay_tx_verify_result_queue_size.get(), 0);
    sink.publish(TxVerificationResult::GenerationReset);
    assert_eq!(resets.capacity.get(), 2, "ordinary reset is not pressure");
    drop(receiver);
    assert_eq!(metrics.ckb_relay_tx_verify_result_queue_size.get(), 0);
    assert_eq!(
        sink.publish(TxVerificationResult::GenerationReset),
        RelayMailboxDisposition::Disconnected
    );
    assert_eq!(resets.capacity.get(), 2);

    let (sink, receiver) = authority_relay_mailbox(2, 256, 0).unwrap();
    assert_eq!(
        sink.publish(TxVerificationResult::UnknownParents {
            peer: 9.into(),
            parents: (0u8..32).map(hash).collect(),
        }),
        RelayMailboxDisposition::Unavailable
    );
    assert!(receiver.try_recv().is_none());

    for (count, corrupted, use_drain) in [(1, 0, false), (2, usize::MAX, true)] {
        sink.publish(reject(7));
        receiver.corrupt_bytes_for_test(corrupted);
        if use_drain {
            assert!(matches!(
                receiver.drain(2).as_slice(),
                [TxVerificationResult::GenerationReset]
            ));
        } else {
            assert!(matches!(
                receiver.try_recv(),
                Some(TxVerificationResult::GenerationReset)
            ));
        }
        assert_eq!(receiver.observation(), (0, 0));
        assert_eq!((resets.accounting.get(), resets.capacity.get()), (count, 2));
    }
}
