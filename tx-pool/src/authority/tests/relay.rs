use super::super::relay::{
    RelayMailboxConfigError, RelayMailboxDisposition, authority_relay_mailbox,
    production_authority_relay_mailbox,
};
use crate::service::TxVerificationResult;
use ckb_network::PeerIndex;
use ckb_types::packed::Byte32;
use futures_util::FutureExt;
use std::{collections::HashSet, mem::size_of};
const TEST_BYTES: usize = 16 * 1024;
const TEST_MAX_PARENTS: usize = 64;

#[test]
fn uak_relay_mailbox_coalesces_and_rearms_ordinary_high_watermark_wakes() {
    let (sink, receiver) = authority_relay_mailbox(4, TEST_BYTES, TEST_MAX_PARENTS)
        .expect("the bounded relay mailbox fixture is valid");
    for batch in [0, 3] {
        for (index, wakes) in [(1, false), (2, true), (3, false)] {
            assert_eq!(
                sink.publish(TxVerificationResult::Reject {
                    tx_hash: Byte32::new([batch + index; 32]),
                }),
                RelayMailboxDisposition::Exact
            );
            assert_eq!(
                receiver.wait_for_drain().now_or_never().is_some(),
                wakes,
                "only crossing the high watermark signals an ordinary batch"
            );
        }
        // Draining below the watermark must rearm the next occupied interval.
        assert_eq!(receiver.drain(3).len(), 3);
    }
}

#[test]
fn uak_relay_mailbox_retains_early_wakes_for_order_barriers() {
    let (sink, receiver) = authority_relay_mailbox(4, TEST_BYTES, TEST_MAX_PARENTS)
        .expect("the bounded relay mailbox fixture is valid");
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
            parents: [Byte32::new([7; 32])].into_iter().collect(),
        }),
        RelayMailboxDisposition::Exact
    );
    assert!(receiver.wait_for_drain().now_or_never().is_some());
}

#[test]
fn uak_production_relay_mailbox_fits_reset_and_one_maximum_parent_frontier() {
    let (sink, receiver) = production_authority_relay_mailbox(2, TEST_MAX_PARENTS)
        .expect("the production formula reserves one indivisible frontier behind reset");
    let accepted = Byte32::new([1; 32]);
    let ok = || TxVerificationResult::Ok {
        tx_hash: accepted.clone(),
        original_peer: None,
    };
    assert_eq!(sink.publish(ok()), RelayMailboxDisposition::Exact);
    let parents = (0..TEST_MAX_PARENTS)
        .map(|index| {
            let mut hash = [0u8; 32];
            hash[..size_of::<usize>()].copy_from_slice(&index.to_le_bytes());
            Byte32::new(hash)
        })
        .collect::<HashSet<_>>();
    let hint = || TxVerificationResult::UnknownParents {
        peer: 10.into(),
        parents: parents.clone(),
    };
    assert_eq!(sink.publish(hint()), RelayMailboxDisposition::Exact);
    assert_eq!(sink.publish(hint()), RelayMailboxDisposition::Unavailable);
    assert_eq!(sink.publish(ok()), RelayMailboxDisposition::Reconciled);
    for _ in 0..2 {
        assert!(
            matches!(receiver.try_recv(), Some(TxVerificationResult::Ok { tx_hash, .. }) if tx_hash == accepted)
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
        matches!(receiver.try_recv(), Some(TxVerificationResult::UnknownParents { parents, .. })
            if parents.len() == TEST_MAX_PARENTS)
    );
}

#[test]
fn uak_relay_mailbox_bounds_oversized_parent_detail_without_blocking() {
    assert!(matches!(
        authority_relay_mailbox(2, 256, 32),
        Err(RelayMailboxConfigError::ByteLimit)
    ));
    let (sink, receiver) =
        authority_relay_mailbox(2, 256, 0).expect("the defensive fixture declares no parents");
    let parents = (0u8..32)
        .map(|byte| Byte32::new([byte; 32]))
        .collect::<HashSet<_>>();
    assert_eq!(
        sink.publish(TxVerificationResult::UnknownParents {
            peer: PeerIndex::from(9),
            parents,
        }),
        RelayMailboxDisposition::Unavailable
    );
    assert!(receiver.try_recv().is_none());
}

#[test]
fn uak_relay_mailbox_disconnect_is_a_stable_local_disposition() {
    let (sink, receiver) = authority_relay_mailbox(2, TEST_BYTES, TEST_MAX_PARENTS)
        .expect("the bounded relay mailbox fixture is valid");
    drop(receiver);
    assert_eq!(
        sink.publish(TxVerificationResult::GenerationReset),
        RelayMailboxDisposition::Disconnected
    );
}

#[test]
fn uak_relay_mailbox_accounting_mismatch_rebuilds_instead_of_saturating() {
    for corrupted_bytes in [0, usize::MAX] {
        let (sink, receiver) = authority_relay_mailbox(2, TEST_BYTES, TEST_MAX_PARENTS)
            .expect("the bounded relay mailbox fixture is valid");
        assert_eq!(
            sink.publish(TxVerificationResult::Reject {
                tx_hash: Byte32::new([7; 32]),
            }),
            RelayMailboxDisposition::Exact
        );
        receiver.corrupt_bytes_for_test(corrupted_bytes);

        assert!(matches!(
            receiver.try_recv(),
            Some(TxVerificationResult::GenerationReset)
        ));
        assert_eq!(receiver.observation(), (0, 0));
    }
}

#[test]
fn relay_batch_drain_matches_single_receive_order_for_every_prefix() {
    for limit in [0, 1, 2, 3, 4, usize::MAX] {
        let (sink, receiver) = authority_relay_mailbox(4, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
        let parents: HashSet<_> = [Byte32::new([9; 32])].into_iter().collect();
        for result in [
            TxVerificationResult::Reject {
                tx_hash: Byte32::new([1; 32]),
            },
            TxVerificationResult::GenerationReset,
            TxVerificationResult::UnknownParents {
                peer: 3.into(),
                parents: parents.clone(),
            },
            TxVerificationResult::Ok {
                original_peer: Some(4.into()),
                tx_hash: Byte32::new([4; 32]),
            },
        ] {
            assert_eq!(sink.publish(result), RelayMailboxDisposition::Exact);
        }
        let mut drained = receiver.drain(limit);
        assert_eq!(drained.len(), limit.min(4));
        assert_eq!(receiver.observation().0, 4 - drained.len());
        drained.extend(std::iter::from_fn(|| receiver.try_recv()));
        let [first, second, third, fourth]: [TxVerificationResult; 4] = drained.try_into().unwrap();
        assert!(
            matches!(first, TxVerificationResult::Reject { tx_hash } if tx_hash == Byte32::new([1; 32]))
        );
        assert!(matches!(second, TxVerificationResult::GenerationReset));
        assert!(
            matches!(third, TxVerificationResult::UnknownParents { peer, parents: found } if peer == PeerIndex::from(3) && found == parents)
        );
        assert!(
            matches!(fourth, TxVerificationResult::Ok { original_peer, tx_hash } if original_peer == Some(PeerIndex::from(4)) && tx_hash == Byte32::new([4; 32]))
        );
        assert_eq!(receiver.observation(), (0, 0));
    }
}

#[test]
fn rejection_bursts_keep_the_undrained_acceptances_that_fit_before_the_reset() {
    for accepted in 1..=4 {
        let (sink, receiver) = authority_relay_mailbox(4, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
        let peer = Some(PeerIndex::from(7));
        for byte in 42..42 + accepted {
            sink.publish(TxVerificationResult::Ok {
                original_peer: peer,
                tx_hash: Byte32::new([byte; 32]),
            });
        }
        for byte in 1..=12 {
            sink.publish(TxVerificationResult::Reject {
                tx_hash: Byte32::new([byte; 32]),
            });
            assert!(receiver.observation().0 <= 4);
        }
        // The reset and the latest rejection need two of the four envelopes.
        let kept = accepted.min(2);
        let len = usize::from(kept) + 2;
        assert_eq!(
            receiver.observation(),
            (len, len * size_of::<TxVerificationResult>())
        );
        for byte in 42..42 + kept {
            assert!(matches!(
                receiver.try_recv(),
                Some(TxVerificationResult::Ok { original_peer, tx_hash })
                    if tx_hash == Byte32::new([byte; 32]) && original_peer == peer
            ));
        }
        assert!(matches!(
            receiver.try_recv(),
            Some(TxVerificationResult::GenerationReset)
        ));
        assert!(matches!(
            receiver.try_recv(),
            Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == Byte32::new([12; 32])
        ));
        assert_eq!(receiver.observation(), (0, 0));
    }
}

#[test]
fn interleaved_rejections_keep_queued_acceptances_in_order() {
    use TxVerificationResult::{GenerationReset, Ok, Reject};

    let peer = Some(PeerIndex::from(7));
    let accepted = |byte| Ok {
        original_peer: peer,
        tx_hash: Byte32::new([byte; 32]),
    };
    let reject = |byte| Reject {
        tx_hash: Byte32::new([byte; 32]),
    };
    // The only acceptance can land at the very end of the production queue.
    let slots = crate::authority::service::RELAY_MAILBOX_MAX_ITEMS;
    let (sink, receiver) = production_authority_relay_mailbox(slots, slots).unwrap();
    for index in 1..slots {
        let mut hash = [0u8; 32];
        hash[..size_of::<usize>()].copy_from_slice(&index.to_le_bytes());
        sink.publish(Reject {
            tx_hash: Byte32::new(hash),
        });
    }
    sink.publish(accepted(2));
    assert_eq!(receiver.observation().0, slots);
    sink.publish(reject(3));
    assert!(matches!(
        receiver.drain(slots).as_slice(),
        [GenerationReset, Ok { original_peer, tx_hash }, Reject { tx_hash: last }]
            if *original_peer == peer && *tx_hash == Byte32::new([2; 32])
                && *last == Byte32::new([3; 32])
    ));

    // Wrap the deque and force the byte limit before the item limit.
    let bytes = 4 * size_of::<TxVerificationResult>();
    let (sink, receiver) = authority_relay_mailbox(5, bytes, 0).unwrap();
    for _ in 0..4 {
        sink.publish(reject(0));
        receiver.try_recv().unwrap();
    }
    for result in [accepted(1), reject(2), reject(3), accepted(4), accepted(5)] {
        sink.publish(result);
    }
    assert_eq!(receiver.observation(), (4, bytes));
    assert!(matches!(
        receiver.drain(5).as_slice(),
        [Ok { tx_hash: first, .. }, GenerationReset, Ok { tx_hash: second, .. }, Ok { tx_hash: last, .. }]
            if *first == Byte32::new([1; 32]) && *second == Byte32::new([4; 32])
                && *last == Byte32::new([5; 32])
    ));
    assert_eq!(receiver.observation(), (0, 0));
}

#[test]
fn overflow_preserves_order_only_when_the_reset_and_new_result_fit() {
    let ok = |byte| TxVerificationResult::Ok {
        original_peer: None,
        tx_hash: Byte32::new([byte; 32]),
    };
    let reject = || TxVerificationResult::Reject {
        tx_hash: Byte32::new([9; 32]),
    };
    for slots in [3, 4] {
        let (sink, receiver) =
            authority_relay_mailbox(slots, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
        sink.publish(TxVerificationResult::GenerationReset);
        sink.publish(ok(1));
        for _ in 2..slots {
            sink.publish(reject());
        }
        assert_eq!(sink.publish(ok(2)), RelayMailboxDisposition::Reconciled);
        if slots == 4 {
            assert!(matches!(
                receiver.try_recv(),
                Some(TxVerificationResult::GenerationReset)
            ));
            assert!(
                matches!(receiver.try_recv(), Some(TxVerificationResult::Ok { tx_hash, .. })
                if tx_hash == Byte32::new([1; 32]))
            );
        }
        assert!(matches!(
            receiver.try_recv(),
            Some(TxVerificationResult::GenerationReset)
        ));
        assert!(
            matches!(receiver.try_recv(), Some(TxVerificationResult::Ok { tx_hash, .. })
            if tx_hash == Byte32::new([2; 32]))
        );
        assert_eq!(receiver.observation(), (0, 0));
    }
}

#[test]
fn explicit_reset_supersedes_a_byte_limited_backlog() {
    let bytes = 4 * size_of::<TxVerificationResult>();
    let (sink, receiver) = authority_relay_mailbox(8, bytes, 0).unwrap();
    for byte in 0..5 {
        sink.publish(TxVerificationResult::Ok {
            original_peer: None,
            tx_hash: Byte32::new([byte; 32]),
        });
    }
    assert_eq!(receiver.observation(), (4, bytes));
    assert_eq!(
        sink.publish(TxVerificationResult::GenerationReset),
        RelayMailboxDisposition::Reconciled
    );
    assert!(matches!(
        receiver.drain(8).as_slice(),
        [TxVerificationResult::GenerationReset]
    ));
    assert_eq!(receiver.observation(), (0, 0));
}

#[test]
fn relay_batch_drain_preserves_overflow_and_accounting_resets() {
    let (sink, receiver) = authority_relay_mailbox(2, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
    for byte in [1, 2, 3] {
        sink.publish(TxVerificationResult::Reject {
            tx_hash: Byte32::new([byte; 32]),
        });
    }
    assert!(matches!(
        receiver.drain(1).as_slice(),
        [TxVerificationResult::GenerationReset]
    ));
    assert!(
        matches!(receiver.drain(8).as_slice(), [TxVerificationResult::Reject { tx_hash }] if *tx_hash == Byte32::new([3; 32]))
    );
    assert_eq!(receiver.observation(), (0, 0));

    for corrupted in [0, usize::MAX] {
        let (sink, receiver) = authority_relay_mailbox(2, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
        sink.publish(TxVerificationResult::Reject {
            tx_hash: Byte32::new([7; 32]),
        });
        receiver.corrupt_bytes_for_test(corrupted);
        assert!(matches!(
            receiver.drain(2).as_slice(),
            [TxVerificationResult::GenerationReset]
        ));
        assert_eq!(receiver.observation(), (0, 0));
    }
}

#[test]
fn relay_metrics_follow_bounded_backlog_reset_and_drain() {
    ckb_metrics::METRICS_SERVICE_ENABLED.set(true).unwrap();
    let metrics = ckb_metrics::handle().unwrap();
    let resets = &metrics.ckb_relay_tx_verify_result_queue_resets;
    assert_eq!(resets.capacity.get(), 0);
    assert_eq!(resets.accounting.get(), 0);
    let (sink, receiver) = authority_relay_mailbox(4, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
    assert_eq!(metrics.ckb_relay_tx_verify_result_queue_capacity.get(), 4);
    assert_eq!(metrics.ckb_relay_tx_verify_result_queue_size.get(), 0);
    for byte in 0..6 {
        sink.publish(TxVerificationResult::Reject {
            tx_hash: Byte32::new([byte; 32]),
        });
        let observed = metrics.ckb_relay_tx_verify_result_queue_size.get();
        assert!((1..=4).contains(&observed));
        assert_eq!(observed, receiver.observation().0 as i64);
    }
    // Overflow replaced earlier detail with a reset before the later results.
    assert_eq!(resets.capacity.get(), 1);
    assert!(matches!(
        receiver.try_recv(),
        Some(TxVerificationResult::GenerationReset)
    ));
    assert_eq!(metrics.ckb_relay_tx_verify_result_queue_size.get(), 2);
    assert_eq!(receiver.drain(4).len(), 2);
    assert_eq!(metrics.ckb_relay_tx_verify_result_queue_size.get(), 0);
    sink.publish(TxVerificationResult::GenerationReset);
    assert_eq!(resets.capacity.get(), 1, "ordinary reset is not pressure");
    drop(receiver);
    assert_eq!(metrics.ckb_relay_tx_verify_result_queue_size.get(), 0);
    assert_eq!(
        sink.publish(TxVerificationResult::GenerationReset),
        RelayMailboxDisposition::Disconnected
    );
    assert_eq!(metrics.ckb_relay_tx_verify_result_queue_size.get(), 0);
    assert_eq!(resets.capacity.get(), 1, "closed receiver is not pressure");

    let (sink, receiver) = authority_relay_mailbox(2, 256, 0).unwrap();
    assert_eq!(
        sink.publish(TxVerificationResult::UnknownParents {
            peer: 9.into(),
            parents: (0u8..32).map(|byte| Byte32::new([byte; 32])).collect(),
        }),
        RelayMailboxDisposition::Unavailable
    );
    assert_eq!(resets.capacity.get(), 1);
    assert!(receiver.try_recv().is_none());

    for (count, corrupted_bytes) in [(1, 0), (2, usize::MAX)] {
        sink.publish(TxVerificationResult::Reject {
            tx_hash: Byte32::new([7; 32]),
        });
        receiver.corrupt_bytes_for_test(corrupted_bytes);
        assert!(matches!(
            receiver.try_recv(),
            Some(TxVerificationResult::GenerationReset)
        ));
        assert_eq!(receiver.observation(), (0, 0));
        assert_eq!(resets.accounting.get(), count);
        assert_eq!(resets.capacity.get(), 1);
    }
}

#[test]
fn withdraw_overflow_coalesces_to_generation_reset_preserving_accepted_prefix() {
    let (sink, receiver) = authority_relay_mailbox(4, TEST_BYTES, TEST_MAX_PARENTS).unwrap();
    let ok = |byte| TxVerificationResult::Ok {
        original_peer: None,
        tx_hash: Byte32::new([byte; 32]),
    };
    let withdraw = |byte| TxVerificationResult::Withdraw {
        tx_hash: Byte32::new([byte; 32]),
    };

    assert_eq!(sink.publish(ok(1)), RelayMailboxDisposition::Exact);
    assert_eq!(sink.publish(ok(2)), RelayMailboxDisposition::Exact);
    assert_eq!(sink.publish(withdraw(3)), RelayMailboxDisposition::Exact);
    assert_eq!(sink.publish(withdraw(4)), RelayMailboxDisposition::Exact);
    assert_eq!(
        sink.publish(withdraw(5)),
        RelayMailboxDisposition::Reconciled
    );

    let drained = receiver.drain(8);
    assert_eq!(drained.len(), 4);
    assert!(matches!(
        &drained[0],
        TxVerificationResult::Ok { tx_hash, .. } if *tx_hash == Byte32::new([1; 32])
    ));
    assert!(matches!(
        &drained[1],
        TxVerificationResult::Ok { tx_hash, .. } if *tx_hash == Byte32::new([2; 32])
    ));
    assert!(matches!(&drained[2], TxVerificationResult::GenerationReset));
    assert!(matches!(
        &drained[3],
        TxVerificationResult::Withdraw { tx_hash } if *tx_hash == Byte32::new([5; 32])
    ));
    assert_eq!(receiver.observation(), (0, 0));
}
