use super::{Algorithm, MAX_BUCKET_FEE_RATE, MAX_BUCKET_INDEX, TxStatus};
use crate::constants;
use ckb_types::core::FeeRate;

#[test]
fn test_bucket_index_and_fee_rate_expected() {
    let testdata = [
        (0, 0),
        (1, 1_000),
        (2, 2_000),
        (10, 10_000),
        (11, 12_000),
        (12, 14_000),
        (30, 50_000),
        (31, 55_000),
        (32, 60_000),
        (60, 200_000),
        (61, 210_000),
        (62, 220_000),
        (90, 500_000),
        (91, 520_000),
        (92, 540_000),
        (115, 1_000_000),
        (116, 1_050_000),
        (117, 1_100_000),
        (135, 2_000_000),
    ];
    for (bucket_index, fee_rate) in &testdata[..] {
        let expected_fee_rate = Algorithm::lowest_fee_rate_by_bucket_index(*bucket_index).as_u64();
        assert_eq!(expected_fee_rate, *fee_rate);
        let actual_bucket_index =
            Algorithm::max_bucket_index_by_fee_rate(FeeRate::from_u64(*fee_rate));
        assert_eq!(actual_bucket_index, *bucket_index);
    }
}

#[test]
fn test_bucket_index_and_fee_rate_continuous() {
    for fee_rate in 0..=MAX_BUCKET_FEE_RATE {
        let bucket_index = Algorithm::max_bucket_index_by_fee_rate(FeeRate::from_u64(fee_rate));
        let fee_rate_le = Algorithm::lowest_fee_rate_by_bucket_index(bucket_index).as_u64();
        let fee_rate_gt = Algorithm::lowest_fee_rate_by_bucket_index(bucket_index + 1).as_u64();
        assert!(
            fee_rate_le <= fee_rate && fee_rate < fee_rate_gt,
            "Error for bucket[{}]: {} <= {} < {}",
            bucket_index,
            fee_rate_le,
            fee_rate,
            fee_rate_gt,
        );
    }
}

#[test]
fn test_bucket_index_is_capped_for_large_fee_rates() {
    assert_eq!(
        Algorithm::max_bucket_index_by_fee_rate(FeeRate::from_u64(MAX_BUCKET_FEE_RATE)),
        MAX_BUCKET_INDEX
    );
    assert_eq!(
        Algorithm::max_bucket_index_by_fee_rate(FeeRate::from_u64(MAX_BUCKET_FEE_RATE + 1)),
        MAX_BUCKET_INDEX
    );
    assert_eq!(
        Algorithm::max_bucket_index_by_fee_rate(FeeRate::from_u64(u64::MAX)),
        MAX_BUCKET_INDEX
    );
}

#[test]
fn test_estimate_caps_large_fee_rate_bucket_allocation() {
    let mut algorithm = Algorithm::new();
    algorithm.update_ibd_state(false);
    algorithm.boot_tip = 1;
    algorithm.current_tip = constants::MIN_TARGET * 2 + 1;

    let txs = [TxStatus {
        weight: 1,
        fee_rate: FeeRate::from_u64(u64::MAX),
    }];
    let estimate = algorithm
        .do_estimate(constants::MIN_TARGET, &txs)
        .expect("large fee rates should be clamped to the highest bucket");

    assert_eq!(estimate, constants::LOWEST_FEE_RATE);
}
