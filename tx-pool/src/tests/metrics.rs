use super::*;
use ckb_error::{ErrorKind, OtherError};
use ckb_types::core::error::{ARGV_TOO_LONG_TEXT, OutPointError};

#[test]
fn rejection_metrics_preserve_validity_exceptions_and_local_refusals() {
    for (reject, expected) in [
        (
            Reject::Verification(ErrorKind::Script.because(OtherError::new("script failure"))),
            RejectionClass::Malformed,
        ),
        (
            Reject::Verification(ErrorKind::Script.because(OtherError::new(ARGV_TOO_LONG_TEXT))),
            RejectionClass::Policy,
        ),
        (
            Reject::Resolve(OutPointError::OverMaxDepExpansionLimit),
            RejectionClass::Malformed,
        ),
        (Reject::Full("pipeline".into()), RejectionClass::Capacity),
        (
            Reject::ExceededMaximumAncestorsCount,
            RejectionClass::Capacity,
        ),
        (
            Reject::ExceededTransactionSizeLimit(2, 1),
            RejectionClass::Policy,
        ),
        (
            Reject::Duplicated(Default::default()),
            RejectionClass::Duplicate,
        ),
    ] {
        assert_eq!(RejectionClass::from_reject(&reject), expected, "{reject:?}");
    }
}

#[test]
fn authority_runtime_metrics_record_when_enabled() {
    let _ = ckb_metrics::METRICS_SERVICE_ENABLED.set(true);
    let metrics = ckb_metrics::handle().expect("metrics enabled in isolated nextest process");
    let before_waits = metrics.ckb_tx_pool_reorg_gate_waits.get();
    record_reorg_gate_wait();
    assert_eq!(metrics.ckb_tx_pool_reorg_gate_waits.get(), before_waits + 1);

    record_authority_write(
        std::time::Duration::from_micros(25),
        std::time::Duration::from_micros(120),
        42,
    );
    assert!(
        metrics
            .ckb_tx_pool_authority_write_wait_seconds
            .get_sample_count()
            >= 1
    );
    assert!(
        metrics
            .ckb_tx_pool_authority_write_hold_seconds
            .get_sample_count()
            >= 1
    );
    assert_eq!(
        metrics
            .ckb_tx_pool_authority_runtime
            .descendant_index_entries
            .get(),
        42
    );

    record_direct_gate_usage(7, 2);
    assert_eq!(
        metrics.ckb_tx_pool_authority_runtime.direct_inflight.get(),
        7
    );
    assert_eq!(
        metrics
            .ckb_tx_pool_authority_runtime
            .callback_read_inflight
            .get(),
        2
    );

    let before_remote = metrics.ckb_tx_pool_verify_time_budget_exceeded.remote.get();
    let before_proposal = metrics
        .ckb_tx_pool_verify_time_budget_exceeded
        .proposal
        .get();
    let before_cooldown = metrics.ckb_tx_pool_verify_budget_cooldown_hits.get();
    record_verify_cpu_budget_ratio(
        std::time::Duration::from_millis(25),
        std::time::Duration::from_millis(100),
    );
    record_verify_time_budget_exceeded(false);
    record_verify_time_budget_exceeded(true);
    record_verify_calibration_cycles_per_ms(125_000);
    record_verify_budget_cooldown_hit();
    assert!(
        metrics
            .ckb_tx_pool_verify_cpu_budget_ratio
            .get_sample_count()
            >= 1
    );
    assert_eq!(
        metrics.ckb_tx_pool_verify_time_budget_exceeded.remote.get(),
        before_remote + 1
    );
    assert_eq!(
        metrics
            .ckb_tx_pool_verify_time_budget_exceeded
            .proposal
            .get(),
        before_proposal + 1
    );
    assert_eq!(
        metrics.ckb_tx_pool_verify_calibration_cycles_per_ms.get(),
        125_000
    );
    assert_eq!(
        metrics.ckb_tx_pool_verify_budget_cooldown_hits.get(),
        before_cooldown + 1
    );
}
