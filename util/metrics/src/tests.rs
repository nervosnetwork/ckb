use crate::METRICS;
use std::ops::Deref;

// https://prometheus.io/docs/concepts/data_model/#metric-names-and-labels
// The Metric names may contain ASCII letters and digits, as well as underscores and colons. It must match the regex [a-zA-Z_:][a-zA-Z0-9_:]*.
// The Metric Label names may contain ASCII letters, numbers, as well as underscores. They must match the regex [a-zA-Z_][a-zA-Z0-9_]*. Label names beginning with __ are reserved for internal use.
// Test that all metrics have valid names and labels
// Just simple call .deref() method to make sure all metrics are initialized successfully
// If the metrics name or label is invalid, this test will panic
#[test]
fn test_metrics_name() {
    let _ = METRICS.deref();
}

#[test]
#[should_panic]
fn test_bad_metrics_name() {
    let res = prometheus::register_int_gauge!(
        "ckb.chain.tip",
        "a bad metric which contains '.' in its name"
    );
    assert!(res.is_err());
    let res = prometheus::register_int_gauge!(
        "ckb-chain-tip",
        "a bad metric which contains '-' in its name"
    );
    assert!(res.is_err());
}
