use super::*;

#[test]
fn fixed_workload_runs_to_its_cycle_limit_on_every_script_version() {
    let sample = Measurement::measure().unwrap();
    assert!(sample.cycles > SAMPLE_CYCLES - 32);
    assert!(sample.cycles <= SAMPLE_CYCLES);
}

#[test]
fn calibration_scales_rate_and_startup_allowance_with_the_machine() {
    let sample = Measurement {
        cycles: 5_000_000,
        loading_time: Duration::from_millis(2),
        execution_time: Duration::from_millis(10),
    };
    let fast = VmTiming::from_sample(sample).unwrap();
    let slow = VmTiming::from_sample(Measurement {
        loading_time: sample.loading_time * 4,
        execution_time: sample.execution_time * 4,
        ..sample
    })
    .unwrap();
    let cap = Duration::from_secs(8);
    assert_eq!(fast.cycles_per_ms, 31_250);
    assert_eq!(fast.minimum, Duration::from_millis(192));
    assert_eq!(slow.minimum, fast.minimum * 4);
    let slow_loading = VmTiming::from_sample(Measurement {
        loading_time: Duration::from_millis(200),
        ..sample
    })
    .unwrap();
    assert_eq!(slow_loading.cycles_per_ms, fast.cycles_per_ms);
    assert_eq!(slow_loading.limit(1, cap), Duration::from_millis(3_360));
    for cycles in [0, 1, 100_000, 5_000_000, 50_000_000, u64::MAX] {
        assert!(slow.limit(cycles, cap) >= fast.limit(cycles, cap));
        assert!(slow.limit(cycles, cap) <= cap);
    }
    assert_eq!(fast.limit(6_000_001, cap), Duration::from_millis(193));
    assert_eq!(fast.limit(50_000_000, cap), Duration::from_millis(1_600));
    assert_eq!(fast.limit(u64::MAX, cap), cap);
    assert_eq!(
        fast.limit(0, Duration::from_millis(1)),
        Duration::from_millis(1)
    );
}

#[test]
fn clock_availability_and_calibration_failure_have_distinct_fallbacks() {
    let cap = Duration::from_secs(8);
    let measured = Calibration::Measured(VmTiming {
        cycles_per_ms: 1_000,
        minimum: Duration::from_millis(10),
    });
    for cycles in [None, Some(0), Some(10_001), Some(u64::MAX)] {
        assert_eq!(Calibration::Unavailable.limit(cycles, cap), None);
        assert_eq!(Calibration::CapOnly.limit(cycles, cap), Some(cap));
        assert!(measured.limit(cycles, cap).unwrap() <= cap);
    }
    assert_eq!(measured.limit(None, cap), Some(cap));
    assert_eq!(
        measured.limit(Some(10_001), cap),
        Some(Duration::from_millis(11))
    );
}

#[test]
fn zero_execution_cannot_define_a_rate_but_zero_loading_is_valid() {
    let sample = Measurement {
        cycles: SAMPLE_CYCLES,
        loading_time: Duration::ZERO,
        execution_time: Duration::ZERO,
    };
    for loading_time in [Duration::ZERO, Duration::from_millis(10)] {
        assert!(
            VmTiming::from_sample(Measurement {
                loading_time,
                ..sample
            })
            .is_none()
        );
    }
    let timing = VmTiming::from_sample(Measurement {
        execution_time: Duration::from_millis(10),
        ..sample
    })
    .unwrap();
    assert_eq!(timing.cycles_per_ms, 31_250);
    assert_eq!(timing.minimum, Duration::from_millis(160));
}

#[test]
fn extreme_measurements_preserve_the_cap() {
    for elapsed in [Duration::from_nanos(1), Duration::MAX] {
        let timing = VmTiming::from_sample(Measurement {
            cycles: u64::MAX,
            loading_time: elapsed,
            execution_time: elapsed,
        })
        .unwrap();
        assert!(timing.cycles_per_ms > 0);
        assert!(!timing.minimum.is_zero());
        assert_eq!(timing.limit(u64::MAX, Duration::ZERO), Duration::ZERO);
        assert_eq!(
            timing.limit(u64::MAX, Duration::from_millis(1)),
            Duration::from_millis(1)
        );
    }
}
