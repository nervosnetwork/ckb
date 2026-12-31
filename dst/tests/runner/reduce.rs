//! Exhaustive reduction of four optional fault groups in fork and churn scenarios.
use super::{RunnerCase, RunnerSignature, churn, runner_signature};
use std::path::Path;

fn candidates(mask: u8) -> Vec<u8> {
    let mut smaller: Vec<_> = (0..mask).filter(|bits| bits & !mask == 0).collect();
    smaller.sort_by_key(|bits| bits.count_ones());
    smaller
}

fn family(case: &RunnerCase) -> (&'static str, u8) {
    if let Some(plan) = churn::Plan::parse(&case.fault) {
        return (plan.base, plan.mask);
    }
    (
        churn::MIXED,
        churn::mixed_mask(&case.fault).expect("reduction requires mixed forks or churn"),
    )
}

// Keep every observed event except the precise actions being removed.
// In particular, retain the delays and mining order drawn from the seed.
fn project(original: &RunnerSignature, case: &RunnerCase, mask: u8) -> RunnerSignature {
    let (base, old) = family(case);
    let replacements = churn::Plan::parse(&case.fault)
        .map(|plan| plan.events(case.seed))
        .unwrap_or_default();
    let reason = original.reason.replacen(
        &format!(" {} relay`:", case.fault),
        &format!(" {base}-{mask} relay`:"),
        1,
    );
    let attempts = original
        .attempts
        .iter()
        .map(|log| {
            let mut index = 0;
            log.iter()
                .filter_map(|event| {
                    if base != churn::MIXED {
                        // A failure may leave the hold checkpoint without its replacement.
                        if event.starts_with("churn-hold ") || event.starts_with("replaced ") {
                            let group = replacements
                                .get(index)
                                .expect("unexpected replacement")
                                .group;
                            index += usize::from(event.starts_with("replaced "));
                            if mask & (1 << group) == 0 {
                                return None;
                            }
                        }
                        return Some(event.clone());
                    }
                    if let Some(plan) = event.strip_prefix(&format!("schedule mask={old} ")) {
                        return Some(format!("schedule mask={mask} {plan}"));
                    }
                    if mask & 8 == 0
                        && matches!(
                            event.as_str(),
                            "primary-replaced height=13" | "primary-replaced height=16"
                        )
                    {
                        return None;
                    }
                    for i in 0..3 {
                        if mask & (1 << i) == 0
                            && event
                                .starts_with(&format!("link-released height={} delay_ms=", 14 + i))
                        {
                            return None;
                        }
                    }
                    Some(event.clone())
                })
                .collect()
        })
        .collect();
    RunnerSignature { reason, attempts }
}

pub(super) fn minimize(case: &RunnerCase, original: &RunnerSignature, output: &Path) {
    minimize_with(case, original, output, |candidate, dir| {
        candidate.failure(dir).map(|(_, reason)| reason)
    });
}

fn minimize_with(
    case: &RunnerCase,
    original: &RunnerSignature,
    output: &Path,
    mut worker: impl FnMut(&RunnerCase, &Path) -> Option<String>,
) {
    let (base, mask) = family(case);
    let recorded = |log: &Vec<String>| {
        if base == churn::MIXED {
            case.height == 19
                && log
                    .iter()
                    .any(|line| line.starts_with(&format!("schedule mask={mask} ")))
        } else {
            log.first()
                .is_some_and(|line| line == "sources-ready peers=2")
        }
    };
    assert!(
        case.workload == "relay"
            && original.reason.starts_with("runner failed;")
            && original.attempts.iter().all(recorded),
        "need a worker error with a recorded schedule"
    );
    assert!(!output.exists(), "output already exists");
    let mut capture = |fault: &str, expected: &RunnerSignature| {
        let candidate = RunnerCase {
            fault: fault.into(),
            ..case.clone()
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("runner.json"),
            serde_json::to_vec_pretty(&candidate).unwrap(),
        )
        .unwrap();
        let reason = worker(&candidate, dir.path())?;
        std::fs::write(dir.path().join("failure.txt"), reason).unwrap();
        (runner_signature(dir.path()).as_ref() == Some(expected)).then_some(dir)
    };
    // Check the unmodified failure in a fresh worker before searching.
    assert!(
        capture(&case.fault, original).is_some(),
        "original failure did not reproduce"
    );
    for bits in candidates(mask) {
        let fault = format!("{base}-{bits}");
        let expected = project(original, case, bits);
        if capture(&fault, &expected).is_some()
            && let Some(verified) = capture(&fault, &expected)
        {
            std::fs::create_dir(output).unwrap();
            for entry in std::fs::read_dir(verified.path()).unwrap() {
                let file = entry.unwrap();
                std::fs::copy(file.path(), output.join(file.file_name())).unwrap();
            }
            assert_eq!(runner_signature(output), Some(expected));
            eprintln!("Reduced {} to {fault} in {}", case.fault, output.display());
            return;
        }
    }
    panic!("no smaller reproducible schedule");
}

#[test]
fn checkpoints_project_only_removed_actions() {
    assert_eq!(candidates(13), [0, 1, 4, 8, 5, 9, 12]);
    assert_eq!(churn::mixed_mask("multi-peer-mixed-16"), None);
    assert_eq!(churn::mixed_mask("multi-peer-mixed-02"), None);
    let case = RunnerCase {
        version: 1,
        seed: 7,
        height: 19,
        fault: churn::MIXED.into(),
        workload: "relay".into(),
    };
    let original = RunnerSignature {
        reason: concat!(
            "runner failed; rerun with ",
            "`cargo run -p ckb-dst -- 7 19 multi-peer-mixed relay`: failed"
        )
        .into(),
        attempts: vec![vec![
            "schedule mask=15 delays=[1, 2, 3]".into(),
            "primary-replaced height=13".into(),
            "link-released height=14 delay_ms=1".into(),
            "link-released height=15 delay_ms=2".into(),
            "fork-round height=15 primary=A backup=B".into(),
        ]],
    };
    let reduced = project(&original, &case, 2);
    assert!(
        reduced
            .reason
            .ends_with("multi-peer-mixed-2 relay`: failed")
    );
    assert_eq!(
        reduced.attempts[0],
        [
            "schedule mask=2 delays=[1, 2, 3]",
            "link-released height=15 delay_ms=2",
            "fork-round height=15 primary=A backup=B"
        ]
    );

    // Mask 0 passes. Mask 1 has a different failure on confirmation.
    // Only mask 2 reproduces the original error twice.
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("reduced");
    let mut tried = Vec::new();
    minimize_with(&case, &original, &output, |candidate, path| {
        let mask = churn::mixed_mask(&candidate.fault).unwrap();
        tried.push(mask);
        if mask == 0 {
            return None;
        }
        let observed = if mask == 15 {
            &original
        } else {
            &project(&original, &case, mask)
        };
        let log = observed.attempts[0]
            .iter()
            .map(|line| format!("DST_CHECKPOINT {line}\n"))
            .collect::<String>();
        std::fs::write(path.join("1.stderr"), log).unwrap();
        let raw = observed.reason.replace("`: failed", "`: Error: failed");
        if mask == 1 && tried.ends_with(&[1, 1]) {
            return Some(format!("{raw} differently"));
        }
        Some(raw)
    });
    assert_eq!(tried, [15, 0, 1, 1, 2, 2]);
    assert_eq!(runner_signature(&output), Some(reduced));
    let saved: RunnerCase =
        serde_json::from_slice(&std::fs::read(output.join("runner.json")).unwrap()).unwrap();
    assert_eq!(saved.fault, "multi-peer-mixed-2");
}

#[test]
fn checkpoints_project_original_churn_groups() {
    for base in [churn::FIXED, churn::SEEDED, churn::LONG] {
        let case = RunnerCase {
            version: 1,
            seed: 7,
            height: 12,
            fault: format!("{base}-13"),
            workload: "relay".into(),
        };
        let schedule = |mask| {
            let mut log = vec!["sources-ready peers=2".to_owned()];
            for event in (churn::Plan { base, mask }).events(7) {
                if event.hold_ms > 0 {
                    log.push(format!("churn-hold ms={}", event.hold_ms));
                }
                let role = if event.primary { "primary" } else { "backup" };
                log.push(format!("replaced role={role} retired_inflight=0"));
            }
            log.push("failover backup_ready=true".into());
            log
        };
        let original = RunnerSignature {
            reason: format!(
                "runner failed; rerun with `cargo run -p ckb-dst -- 7 12 {base}-13 relay`: failed"
            ),
            attempts: vec![schedule(13), schedule(13)[..2].to_vec()],
        };
        let reduced = project(&original, &case, 12);
        assert_eq!(reduced.attempts[0], schedule(12));
        assert_eq!(reduced.attempts[1], ["sources-ready peers=2"]);
        assert!(
            reduced
                .reason
                .ends_with(&format!("{base}-12 relay`: failed"))
        );
        assert_eq!(project(&original, &case, 0).attempts[0], schedule(0));
    }
}
