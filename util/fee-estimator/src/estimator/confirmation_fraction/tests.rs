use super::*;

#[test]
fn test_estimate_median() {
    let mut bucket_fee_rate = 1000;
    let bucket_end_fee_rate = 5000;
    let rate = 1.1f64;
    // decay = exp(ln(0.5) / 100), so decay.pow(100) =~ 0.5
    let decay = 0.993f64;
    let max_confirm_blocks = 1000;
    // prepare fee rate buckets
    let mut buckets = vec![];
    while bucket_fee_rate < bucket_end_fee_rate {
        buckets.push(FeeRate::from_u64(bucket_fee_rate));
        bucket_fee_rate = (rate * bucket_fee_rate as f64) as u64;
    }
    let mut stat = TxConfirmStat::new(buckets, max_confirm_blocks, decay);
    // txs data
    let fee_rate_and_confirms = vec![
        (2500, 5),
        (3000, 5),
        (3500, 5),
        (1500, 10),
        (2000, 10),
        (2100, 10),
        (2200, 10),
        (1200, 15),
        (1000, 15),
    ];
    for (fee_rate, blocks_to_confirm) in fee_rate_and_confirms {
        stat.add_confirmed_tx(blocks_to_confirm, FeeRate::from_u64(fee_rate));
    }
    // test basic median fee rate
    assert_eq!(
        stat.estimate_median(5, 3, 1f64),
        Ok(FeeRate::from_u64(3000))
    );
    // test different required samples
    assert_eq!(
        stat.estimate_median(10, 1, 1f64),
        Ok(FeeRate::from_u64(1500))
    );
    assert_eq!(
        stat.estimate_median(10, 3, 1f64),
        Ok(FeeRate::from_u64(2050))
    );
    assert_eq!(
        stat.estimate_median(10, 4, 1f64),
        Ok(FeeRate::from_u64(2050))
    );
    assert_eq!(
        stat.estimate_median(15, 2, 1f64),
        Ok(FeeRate::from_u64(1000))
    );
    assert_eq!(
        stat.estimate_median(15, 3, 1f64),
        Ok(FeeRate::from_u64(1200))
    );
    // test return zero if confirm_blocks or required_samples is zero
    assert_eq!(stat.estimate_median(0, 4, 1f64), Err(Error::LackData));
    assert_eq!(stat.estimate_median(15, 0, 1f64), Err(Error::LackData));
    assert_eq!(stat.estimate_median(0, 3, 1f64), Err(Error::LackData));
}
