//! Replay protocol milestones in fresh processes, including failed runs.
use super::{check_delayed_unknown_parents, failover, watchdog};
use serde::{Deserialize, Serialize};
use std::{env, fs, path::PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "scenario", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Case {
    Failover {
        seed: u64,
        delay_ms: u64,
        drop_backup: bool,
    },
    UnknownParents {
        seed: u64,
        disconnect: bool,
    },
}

pub(super) const FAILOVER: [Case; 2] = [
    Case::Failover {
        seed: 7,
        delay_ms: 0,
        drop_backup: false,
    },
    Case::Failover {
        seed: 19,
        delay_ms: 100,
        drop_backup: false,
    },
];
pub(super) const UNKNOWN_PARENTS: [Case; 2] = [
    Case::UnknownParents {
        seed: 7,
        disconnect: false,
    },
    Case::UnknownParents {
        seed: 7,
        disconnect: true,
    },
];

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    journal: String,
    panic: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    case: Case,
    attempts: [Observation; 2],
}

#[test]
fn trace_worker() {
    let Ok(input) = env::var("CKB_DST_TRACE_WORKER") else {
        return;
    };
    match serde_json::from_str(&input).unwrap() {
        Case::Failover {
            seed,
            delay_ms,
            drop_backup,
        } => failover::joint_worker(seed, delay_ms, drop_backup),
        Case::UnknownParents { seed, disconnect } => {
            check_delayed_unknown_parents(seed, disconnect)
        }
    }
}

fn observe(case: Case) -> Observation {
    let (seed, markers): (_, &[&str]) = match case {
        Case::Failover { seed, delay_ms, .. } => {
            assert!(delay_ms <= 250);
            (
                seed,
                &[
                    "dropped A request",
                    "B reannounced",
                    "tip verified",
                    "B request",
                    "transaction known",
                ],
            )
        }
        Case::UnknownParents { seed, .. } => (
            seed,
            &[
                "queue=1 requests=",
                "queue=3 requests=",
                "queue=2 requests=",
                "queue=0 requests=",
                "queue drained",
            ],
        ),
    };
    let (output, journal) = watchdog::run(
        "relayer::tests::turmoil::trace_case::trace_worker",
        watchdog::trace_timeout(),
        &format!("{case:?}"),
        |command| {
            command.env(
                "CKB_DST_TRACE_WORKER",
                serde_json::to_string(&case).unwrap(),
            );
        },
    )
    .unwrap_or_else(|err| panic!("{err}"));
    let journal = fs::read_to_string(journal.path()).unwrap();
    assert!(
        journal.starts_with(&format!("seed={seed} ")),
        "worker did not start: {output:?}"
    );
    let panic = if output.status.success() {
        let mut rest = journal.as_str();
        for marker in markers {
            rest = rest
                .split_once(marker)
                .unwrap_or_else(|| panic!("missing {marker}: {journal}"))
                .1;
        }
        None
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let (_, error) = stderr
            .split_once(" panicked at ")
            .unwrap_or_else(|| panic!("{output:?}"));
        let message = error
            .lines()
            .skip(1)
            .take_while(|line| !line.starts_with("note:") && !line.starts_with("stack backtrace:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!message.is_empty(), "{output:?}");
        Some(message)
    };
    Observation { journal, panic }
}

fn run(case: Case) -> Failure {
    Failure {
        case,
        attempts: [observe(case), observe(case)],
    }
}

pub(super) fn check(case: Case) {
    check_pair(run(case));
}

fn check_pair(result: Failure) -> Observation {
    let [a, b] = &result.attempts;
    if a.panic.is_some() || a != b {
        let root = env::var_os("CKB_DST_FAILURE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(env::temp_dir);
        let path = tempfile::Builder::new()
            .prefix("p2p-trace-")
            .tempdir_in(root)
            .unwrap()
            .keep()
            .join("failure.json");
        fs::write(&path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
        panic!("trace failure saved to {}: {a:?} vs {b:?}", path.display());
    }
    let [first, _] = result.attempts;
    first
}

fn reproduce(failure: &Failure) {
    let [a, b] = &failure.attempts;
    assert!(
        a.panic.is_some() || a != b,
        "input describes a successful run"
    );
    assert_eq!(
        run(failure.case).attempts,
        failure.attempts,
        "failure changed"
    );
}

fn minimize(mut failure: Failure) -> Failure {
    reproduce(&failure);
    let [a, b] = &failure.attempts;
    assert!(a == b && a.panic.is_some(), "requires a repeatable panic");
    // Delay changes virtual timestamps. Keep the complete ordered event sequence.
    let events = |o: &Observation| {
        o.journal
            .lines()
            .map(|line| {
                line.split_once(' ')
                    .map_or(line, |(_, event)| event)
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };
    let original = events(a);
    for remove_delay in [true, false] {
        let mut case = failure.case;
        let Case::Failover {
            delay_ms,
            drop_backup,
            ..
        } = &mut case
        else {
            panic!("requires failover")
        };
        if remove_delay {
            *delay_ms = 0;
        } else {
            *drop_backup = false;
        }
        if case == failure.case {
            continue;
        }
        let next = run(case);
        if next
            .attempts
            .iter()
            .all(|o| o.panic == failure.attempts[0].panic && events(o) == original)
            && next.attempts[0] == next.attempts[1]
        {
            failure = next;
        }
    }
    reproduce(&failure);
    failure
}

#[test]
fn replay_saved_trace() {
    let Some(path) = env::var_os("CKB_DST_TRACE_INPUT") else {
        return;
    };
    let data = fs::read(path).unwrap();
    if let Some(out) = env::var_os("CKB_DST_TRACE_MINIMIZE") {
        let result = minimize(serde_json::from_slice(&data).unwrap());
        use std::io::Write;
        fs::File::create_new(out)
            .unwrap()
            .write_all(&serde_json::to_vec_pretty(&result).unwrap())
            .unwrap();
    } else if env::var_os("CKB_DST_TRACE_REPRODUCE").is_some() {
        reproduce(&serde_json::from_slice(&data).unwrap());
    } else {
        check(serde_json::from_slice(&data).unwrap());
    }
}

// Compare every round with the first observation, even across changes in load.
#[test]
#[ignore = "runs four independent workers for eight rounds"]
fn protocol_traces_under_load() {
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|workers| {
        for case in FAILOVER.into_iter().chain(UNKNOWN_PARENTS) {
            let start = &barrier;
            workers.spawn(move || {
                start.wait();
                let mut baseline = observe(case);
                for _ in 1..8 {
                    baseline = check_pair(Failure {
                        case,
                        attempts: [baseline, observe(case)],
                    });
                }
                eprintln!("8 matching runs for {case:?}");
            });
        }
    });
}
