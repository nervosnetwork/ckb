use super::{
    BoundedIdentifierSequenceError, BoundedTransaction, BoundedTransactionError, RelayTxBatchError,
    bound_fixed_ids_with_limit, bound_notify_txs, bound_remote_txs,
};
use ckb_types::{
    bytes::Bytes,
    core::{BlockBuilder, TransactionBuilder, tx_pool::TRANSACTION_SIZE_LIMIT},
    packed::{Byte32, ProposalShortId},
    prelude::{Entity, Pack},
};

#[test]
fn bounded_transaction_owns_compact_carrier_and_enforces_size_limit() {
    let outer = BlockBuilder::default()
        .transaction(
            TransactionBuilder::default()
                .witness(Bytes::from(vec![7; 64 * 1024]))
                .build(),
        )
        .build();
    let outer_data = outer.data();
    let outer_range = outer_data.as_slice().as_ptr() as usize
        ..outer_data.as_slice().as_ptr() as usize + outer_data.as_slice().len();
    let shared = outer.transactions().into_iter().next().unwrap();
    assert!(outer_range.contains(&(shared.data().as_slice().as_ptr() as usize)));

    let transaction = BoundedTransaction::try_new(shared)
        .unwrap()
        .into_transaction();
    let (data, hash, witness_hash) = (
        transaction.data(),
        transaction.hash(),
        transaction.witness_hash(),
    );
    let data_start = data.as_slice().as_ptr() as usize;
    let hash_start = hash.as_slice().as_ptr() as usize;
    assert!(!outer_range.contains(&data_start));
    assert_eq!(hash_start, data_start + data.as_slice().len());
    assert_eq!(
        witness_hash.as_slice().as_ptr() as usize,
        hash_start + hash.as_slice().len()
    );

    let overhead = TransactionBuilder::default()
        .witness(Bytes::new())
        .build()
        .data()
        .serialized_size_in_block();
    for extra in [0, 1] {
        let size = TRANSACTION_SIZE_LIMIT as usize + extra;
        let tx = TransactionBuilder::default()
            .witness(Bytes::from(vec![0; size - overhead]))
            .build();
        assert_eq!(tx.data().serialized_size_in_block(), size);
        let result = BoundedTransaction::try_new(tx.clone());
        if extra == 0 {
            assert_eq!(result.unwrap().into_transaction().as_ref(), &tx);
        } else {
            assert!(matches!(
                result,
                Err(BoundedTransactionError::TooLarge {
                    actual,
                    maximum: TRANSACTION_SIZE_LIMIT,
                }) if actual == size as u64
            ));
        }
    }
}

#[test]
fn bounded_fixed_ids_reject_excess_count_and_share_one_backing_carrier() {
    assert_eq!(
        bound_fixed_ids_with_limit(
            [ProposalShortId::default(), ProposalShortId::default()].into_iter(),
            1,
            false
        )
        .unwrap_err(),
        BoundedIdentifierSequenceError::TooMany {
            actual: 2,
            maximum: 1
        }
    );
    assert_eq!(
        bound_fixed_ids_with_limit(
            [Byte32::new([1; 32]), Byte32::new([2; 32])].into_iter(),
            1,
            true
        )
        .unwrap_err(),
        BoundedIdentifierSequenceError::TooMany {
            actual: 2,
            maximum: 1
        }
    );

    let (low, high) = (Byte32::new([1; 32]), Byte32::new([2; 32]));
    let hashes =
        bound_fixed_ids_with_limit([high.clone(), low.clone()].into_iter(), 2, true).unwrap();
    assert_eq!(hashes, vec![low, high]);
    let mut starts: Vec<_> = hashes
        .iter()
        .map(|h| h.as_slice().as_ptr() as usize)
        .collect();
    starts.sort_unstable();
    assert_eq!(starts[1], starts[0] + hashes[0].as_slice().len());

    let ids = vec![ProposalShortId::new([1; 10]), ProposalShortId::new([2; 10])];
    let compact = bound_fixed_ids_with_limit(ids.clone().into_iter(), ids.len(), false).unwrap();
    assert_eq!(compact, ids);
    assert_eq!(
        compact[1].as_slice().as_ptr() as usize,
        compact[0].as_slice().as_ptr() as usize + compact[0].as_slice().len()
    );
}

#[test]
fn relay_batches_preserve_count_then_total_bytes_then_transaction_error_priority() {
    use ckb_constant::sync::{MAX_RELAY_TXS_BYTES_PER_BATCH, MAX_RELAY_TXS_NUM_PER_BATCH};

    let oversized = TransactionBuilder::default()
        .output_data(Bytes::from(vec![0; TRANSACTION_SIZE_LIMIT as usize + 1]).pack())
        .build();
    let bytes = oversized.data().total_size();
    let cases = [
        (
            vec![oversized.clone(); MAX_RELAY_TXS_NUM_PER_BATCH + 1],
            RelayTxBatchError::TooMany {
                actual: MAX_RELAY_TXS_NUM_PER_BATCH + 1,
                maximum: MAX_RELAY_TXS_NUM_PER_BATCH,
            },
        ),
        (
            vec![oversized.clone(); 4],
            RelayTxBatchError::TooLarge {
                actual: 4 * bytes,
                maximum: MAX_RELAY_TXS_BYTES_PER_BATCH,
            },
        ),
        (
            vec![oversized.clone()],
            RelayTxBatchError::TransactionTooLarge {
                actual: oversized.data().serialized_size_in_block() as u64,
                maximum: TRANSACTION_SIZE_LIMIT,
            },
        ),
    ];
    for (transactions, expected) in cases {
        let submissions = transactions.iter().cloned().map(|tx| (tx, 1)).collect();
        assert_eq!(
            bound_notify_txs(transactions)
                .unwrap_err()
                .downcast_ref::<RelayTxBatchError>(),
            Some(&expected)
        );
        assert_eq!(
            bound_remote_txs(submissions)
                .unwrap_err()
                .downcast_ref::<RelayTxBatchError>(),
            Some(&expected)
        );
    }
}
