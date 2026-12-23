use super::*;

fn for_cycles(cycles: u64, cap: Duration) -> Duration {
    for_workload(cycles, 1, cap)
}

impl VmTiming {
    fn limit(&self, cycles: u64, cap: Duration) -> Duration {
        self.limit_for_groups(cycles, 1, cap)
    }
}

#[test]
fn lifecycle_budget_stays_bounded_by_the_configured_cap() {
    use_network_cap_for_test();
    for cap in [
        Duration::ZERO,
        Duration::from_millis(1),
        Duration::from_secs(8),
    ] {
        for cycles in [0, 1, SAMPLE_CYCLES, u64::MAX] {
            assert_eq!(for_cycles(cycles, cap), cap);
            assert_eq!(for_workload(cycles, 32, cap), cap);
        }
    }
}

/// Hardware observations run separately from concurrent unit tests. The
/// holdouts exercise a short branch loop and a larger division/remainder
/// program, at cycle counts below and above the calibration quantum.
#[cfg(feature = "calibration-observation")]
#[test]
#[ignore = "hardware observation: run alone with the prod profile and --nocapture"]
fn observe_calibration_against_holdout_workloads() {
    let calibration = Measurement::measure().unwrap();
    let timing = VmTiming::from_sample(calibration).unwrap();
    println!(
        "CALIBRATION_SAMPLE {}",
        serde_json::json!({
            "backend": std::any::type_name::<Machine>(),
            "cycles": calibration.cycles,
            "loading_ns": calibration.loading_time.as_nanos(),
            "execution_ns": calibration.execution_time.as_nanos(),
            "cycles_per_ms": timing.cycles_per_ms,
            "per_group_load_ns": timing.per_group_load.as_nanos(),
            "minimum_ms": timing.minimum.as_millis(),
        })
    );
    let workloads: [(&str, &[u32], usize, u64); 2] = [
        (
            "branch",
            &[0x0012_8293, 0xffdf_f06f], // addi t0,t0,1; j -4
            4 * 1024,
            1_000_000,
        ),
        (
            "division",
            &[
                0x0012_8293, // addi t0,t0,1
                0x0252_c333, // div t1,t0,t0
                0x0253_63b3, // rem t2,t1,t0
                0xff5f_f06f, // j -12
            ],
            1024 * 1024,
            50_000_000,
        ),
    ];
    for (name, instructions, size, cycles) in workloads {
        let mut program = vec![0; size];
        for (bytes, instruction) in program.chunks_exact_mut(4).zip(instructions) {
            bytes.copy_from_slice(&instruction.to_le_bytes());
        }
        let program = Bytes::from(program);
        let metadata = ProgramMetadata {
            actions: vec![LoadingAction {
                addr: 0,
                size: size as u64,
                flags: FLAG_EXECUTABLE | FLAG_FREEZED,
                source: 0..size as u64,
                offset_from_addr: 0,
            }],
            entry: 0,
        };
        for version in [ScriptVersion::V0, ScriptVersion::V1, ScriptVersion::V2] {
            for repeat in 0..3 {
                let sample = Measurement::sample(version, &program, &metadata, cycles)
                    .expect("the holdout must execute to its cycle limit");
                let elapsed = sample.loading_time + sample.execution_time;
                let budget = timing.limit(cycles, Duration::from_secs(8));
                println!(
                    "CALIBRATION_HOLDOUT {}",
                    serde_json::json!({
                        "workload": name, "version": format!("{version:?}"),
                        "repeat": repeat, "program_bytes": size,
                        "declared_cycles": cycles, "executed_cycles": sample.cycles,
                        "loading_ns": sample.loading_time.as_nanos(),
                        "execution_ns": sample.execution_time.as_nanos(),
                        "budget_ns": budget.as_nanos(),
                        "within_budget": elapsed <= budget,
                    })
                );
                assert!(sample.cycles > cycles - 32 && sample.cycles <= cycles);
                assert!(
                    elapsed <= budget,
                    "{name} {version:?}: {elapsed:?} > {budget:?}"
                );
            }
        }
    }
}

#[test]
fn fixed_workloads_run_to_their_cycle_limit_on_every_script_version() {
    let sample = Measurement::measure().unwrap();
    assert!(sample.cycles > SAMPLE_CYCLES - 32);
    assert!(sample.cycles <= SAMPLE_CYCLES);
    for (program, metadata) in [
        Measurement::alu_stack_kernel(),
        Measurement::branch_stride_kernel(),
    ] {
        for version in [ScriptVersion::V0, ScriptVersion::V1, ScriptVersion::V2] {
            let s = Measurement::sample(version, &program, &metadata, SAMPLE_CYCLES).unwrap();
            assert!(s.cycles > SAMPLE_CYCLES - 32 && s.cycles <= SAMPLE_CYCLES);
        }
    }
}

#[test]
fn calibration_scales_rate_startup_and_multi_group_allowance_with_the_machine() {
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
    assert_eq!(fast.per_group_load, Duration::from_millis(32));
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
    // Single-group additive startup (32 ms) + execution (1600 ms) = 1632 ms.
    assert_eq!(fast.limit(50_000_000, cap), Duration::from_millis(1_632));
    // Multi-group transactions receive proportional startup allowance, still capped.
    assert_eq!(
        fast.limit_for_groups(5_000_000, 10, cap),
        Duration::from_millis(480)
    );
    assert_eq!(fast.limit_for_groups(5_000_000, 10_000, cap), cap);
    assert_eq!(fast.limit(u64::MAX, cap), cap);
    assert_eq!(
        fast.limit(0, Duration::from_millis(1)),
        Duration::from_millis(1)
    );
}

#[test]
fn calibration_store_enforces_cooldown_single_flight_and_retains_valid_on_failure() {
    let store = CalibrationStore::new();
    let t0 = Instant::now();
    let initial = VmTiming::from_sample(Measurement {
        cycles: SAMPLE_CYCLES,
        loading_time: Duration::from_millis(1),
        execution_time: Duration::from_millis(10),
    })
    .unwrap();
    *store.entry.write() = Some(CalibrationEntry {
        timing: Some(initial),
        calibrated_at: t0,
    });

    // Fresh calibration refuses refresh.
    assert!(
        store
            .try_begin_refresh(Duration::from_secs(60), t0)
            .is_none()
    );

    // Stale calibration grants exactly one single-flight refresh guard.
    let t1 = t0 + Duration::from_secs(60);
    let guard = store
        .try_begin_refresh(Duration::from_secs(60), t1)
        .expect("stale calibration should start refresh");
    assert!(
        store
            .try_begin_refresh(Duration::from_secs(60), t1)
            .is_none(),
        "concurrent refresh must not stampede"
    );
    // Transient measurement failure preserves previous timing and advances cooldown.
    store.commit_refresh(None, t1);
    drop(guard);
    assert_eq!(store.entry.read().unwrap().timing, Some(initial));
    assert!(
        store
            .try_begin_refresh(Duration::from_secs(60), t1)
            .is_none()
    );

    // Subsequent stale refresh updates timing atomically.
    let t2 = t1 + Duration::from_secs(60);
    let slower = VmTiming::from_sample(Measurement {
        cycles: SAMPLE_CYCLES,
        loading_time: Duration::from_millis(2),
        execution_time: Duration::from_millis(20),
    })
    .unwrap();
    let guard = store
        .try_begin_refresh(Duration::from_secs(60), t2)
        .expect("cooldown elapsed");
    store.commit_refresh(Some(slower), t2);
    drop(guard);
    assert_eq!(store.entry.read().unwrap().timing, Some(slower));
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
