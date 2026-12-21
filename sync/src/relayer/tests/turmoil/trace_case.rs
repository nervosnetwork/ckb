//! Replay protocol milestones in fresh processes, including failed runs.
use super::{check_delayed_unknown_parents, failover, watchdog};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "scenario", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Case {
    ProtocolChecks {
        seed: u64,
    },
    LateBackup {
        seed: u64,
    },
    Interrupted {
        seed: u64,
        #[serde(default, skip_serializing_if = "is_default")]
        fork: bool,
        #[serde(default, skip_serializing_if = "is_default")]
        partition_secs: [u64; 2],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schedule: Option<failover::Schedule>,
    },
    Continuous {
        seed: u64,
        rounds_per_stage: usize,
        #[serde(default = "default_node_count")]
        nodes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schedule: Option<failover::Schedule>,
    },
    Failover {
        seed: u64,
        delay_ms: u64,
        drop_backup: bool,
        #[serde(default, skip_serializing_if = "is_default")]
        repeat_backup: bool,
        #[serde(default, skip_serializing_if = "is_default")]
        sync_first: bool,
    },
    UnknownParents {
        seed: u64,
        disconnect: bool,
        #[serde(default, skip_serializing_if = "is_default")]
        pressure: bool,
        #[serde(default, skip_serializing_if = "is_default")]
        reconnects: u8,
    },
}

impl Case {
    fn resolve(mut self) -> Self {
        match &mut self {
            Self::Continuous {
                seed,
                rounds_per_stage,
                nodes,
                schedule,
            } => {
                *schedule = Some(failover::Schedule::resolve(
                    schedule.take(),
                    *seed,
                    *rounds_per_stage,
                    *nodes,
                    false,
                ));
            }
            Self::Interrupted {
                seed,
                fork,
                partition_secs,
                schedule,
            } => {
                assert!(
                    partition_secs
                        .iter()
                        .all(|&secs| secs <= 1800 && (secs == 0 || *fork)),
                    "partitions require fork mode and at most 1800 seconds per stage"
                );
                *schedule = Some(failover::Schedule::resolve(
                    schedule.take(),
                    *seed,
                    RECOVERY_ROUNDS,
                    if *fork { 6 } else { 3 },
                    *fork,
                ));
            }
            _ => {}
        }
        self
    }
}

#[test]
#[should_panic(expected = "partitions require fork mode")]
fn rejects_partition_without_fork() {
    let case: Case =
        serde_json::from_str(r#"{"scenario":"interrupted","seed":7,"partition_secs":[1,0]}"#)
            .unwrap();
    case.resolve();
}

fn default_node_count() -> usize {
    3
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

fn generate(seed: u64) -> [Case; 2] {
    let mut rng = StdRng::seed_from_u64(seed);
    let drop_backup = rng.gen_bool(0.5);
    [
        Case::Failover {
            seed,
            delay_ms: rng.gen_range(0..=250),
            drop_backup,
            repeat_backup: drop_backup || rng.gen_bool(0.5),
            sync_first: rng.gen_bool(0.5),
        },
        Case::UnknownParents {
            seed,
            disconnect: true,
            reconnects: rng.gen_range(0..=5),
            pressure: rng.gen_bool(0.5),
        },
    ]
}

pub(super) const FAILOVER: [Case; 2] = [
    Case::Failover {
        seed: 7,
        delay_ms: 0,
        drop_backup: false,
        repeat_backup: false,
        sync_first: false,
    },
    Case::Failover {
        seed: 19,
        delay_ms: 100,
        drop_backup: false,
        repeat_backup: false,
        sync_first: false,
    },
];
pub(super) const UNKNOWN_PARENTS: [Case; 2] = [
    Case::UnknownParents {
        seed: 7,
        disconnect: false,
        pressure: false,
        reconnects: 0,
    },
    Case::UnknownParents {
        seed: 7,
        disconnect: true,
        pressure: false,
        reconnects: 0,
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

pub(super) struct Recovery {
    pub(super) path: PathBuf,
    pub(super) resume: bool,
    pub(super) partition_secs: [u64; 2],
}

#[test]
fn trace_worker() {
    let Ok(input) = env::var("CKB_DST_TRACE_WORKER") else {
        return;
    };
    match serde_json::from_str::<Case>(&input).unwrap().resolve() {
        Case::ProtocolChecks { seed } => check_protocol_states(seed),
        Case::LateBackup { seed } => failover::late_backup::run(seed),
        Case::Interrupted {
            seed,
            schedule,
            partition_secs,
            ..
        } => {
            let path = PathBuf::from(env::var_os("CKB_DST_RECOVERY_DB").unwrap());
            let resume = match env::var("CKB_DST_RECOVERY_PHASE").unwrap().as_str() {
                "interrupt" => false,
                "resume" => true,
                phase => panic!("invalid recovery phase {phase}"),
            };

            failover::run_continuous(
                seed,
                RECOVERY_ROUNDS,
                schedule.unwrap(),
                Some(Recovery {
                    path,
                    resume,
                    partition_secs,
                }),
            );
        }
        Case::Continuous {
            seed,
            rounds_per_stage,
            schedule,
            ..
        } => failover::run_continuous(seed, rounds_per_stage, schedule.unwrap(), None),
        Case::Failover {
            seed,
            delay_ms,
            drop_backup,
            sync_first,
            repeat_backup,
        } => failover::joint_worker(seed, delay_ms, drop_backup, sync_first, repeat_backup),
        Case::UnknownParents {
            seed,
            disconnect,
            reconnects,
            pressure,
        } => check_delayed_unknown_parents(seed, disconnect, reconnects, pressure),
    }
}

// Exercise the IBD protocol and two service boundaries in a fresh worker.
// Only record completed state changes, never worker timing.
fn check_protocol_states(seed: u64) {
    use super::{REPLAY_EPOCH_MS, build_fixture_chain, progress};
    use ckb_store::ChainStore;
    use ckb_types::core::tx_pool::Reject;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    progress(|| format!("seed={seed} protocol-checks"));
    super::check_ibd_failover(seed);
    progress(|| "ibd reassigned".into());

    let (_source_runtime, source_chain, source, dep) = build_fixture_chain(REPLAY_EPOCH_MS);
    let origin = source.shared().shared();
    let height = origin.consensus().finalization_delay_length() + 1;
    crate::tests::util::generate_blocks(origin, source_chain.chain_controller(), height);
    let block = |n| {
        let hash = origin.store().get_block_hash(n).unwrap();
        Arc::new(origin.store().get_block(&hash).unwrap())
    };
    let (_runtime, chain, relay, _) = build_fixture_chain(REPLAY_EPOCH_MS);
    let shared = relay.shared();
    let controller = chain.chain_controller();
    let child = block(2);
    let hash = child.hash();
    let (tx, rx) = std::sync::mpsc::channel();
    shared.accept_remote_block(
        controller,
        ckb_chain::RemoteBlock {
            block: child,
            verify_callback: Box::new(move |result| {
                tx.send(result).unwrap();
            }),
        },
    );
    let wait = |ready: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !ready() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "service checkpoint timed out"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait(&|| controller.get_orphan_block(shared.store(), &hash).is_some());
    assert_eq!(shared.active_chain().tip_number(), 0);
    progress(|| "orphan stored".into());
    assert!(controller.blocking_process_block(block(1)).unwrap());
    assert!(rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap());
    wait(&|| shared.active_chain().tip_hash() == hash);
    assert_eq!(controller.orphan_blocks_len(), 0);
    progress(|| "orphan connected".into());

    let pool = origin.tx_pool_controller();
    let tip = origin.snapshot().tip_header().hash();
    wait(&|| pool.get_tx_pool_info().unwrap().tip_hash == tip);
    let tx = super::super::helper::new_transaction(&source, 0, &dep);
    let hash = tx.hash();
    pool.submit_local_tx(tx.clone()).unwrap().unwrap();
    assert!(matches!(pool.submit_local_tx(tx).unwrap(), Err(Reject::Duplicated(id)) if id == hash));
    progress(|| "duplicate rejected".into());
}

fn check_continuous_milestones(lines: &[&str], rounds: usize, interrupted: bool) {
    let mut events = lines.iter().copied().skip(1).peekable();
    for index in 0..2 * rounds {
        if index == rounds {
            if interrupted {
                let attempt = events.next().unwrap();
                let interruption = events.next().unwrap();
                assert_eq!(events.next().unwrap(), lines[0]);
                let tip = events.next().unwrap().strip_prefix("reopened ").unwrap();
                assert_eq!(interruption, format!("interrupted round={index} tip={tip}"));
                assert_eq!(Some(&attempt), events.peek(), "retry inputs changed");
            } else {
                assert!(events.next().unwrap().starts_with("reopened "));
            }
        }
        assert!(
            events
                .next()
                .unwrap()
                .starts_with(&format!("round={index} "))
        );
        let verified = events.next().unwrap();
        assert!(
            verified.starts_with(&format!("verified round={index} ")),
            "wrong verified round {index}"
        );
        assert!(verified.ends_with(&format!(" pool={}", index % rounds + 1)));
    }
    assert!(events.next().unwrap().starts_with("complete "));
    assert!(events.next().is_none());
}

#[test]
#[should_panic(expected = "wrong verified round 1")]
fn continuous_trace_rejects_repeated_round_after_restart() {
    check_continuous_milestones(
        &[
            "seed=1 continuous",
            "round=0 source=0",
            "verified round=0 owner=A pool=1",
            "reopened tip",
            "round=1 source=1",
            "verified round=0 owner=A pool=1",
            "complete tip",
        ],
        1,
        false,
    );
}

#[test]
#[should_panic(expected = "retry inputs changed")]
fn interrupted_trace_rejects_changed_target() {
    check_continuous_milestones(
        &[
            "seed=7 continuous",
            "round=0 tip=A",
            "verified round=0 pool=1",
            "round=1 tip=B",
            "interrupted round=1 tip=A",
            "seed=7 continuous",
            "reopened A",
            "round=1 tip=C",
            "verified round=1 pool=1",
            "complete C",
        ],
        1,
        true,
    );
}

pub(super) const INTERRUPTED: i32 = 86;
const RECOVERY_ROUNDS: usize = 4;

fn launch(case: &Case, recovery: Option<(&Path, &str)>) -> (std::process::Output, String) {
    let (output, journal) = watchdog::run(
        "relayer::tests::turmoil::trace_case::trace_worker",
        watchdog::trace_timeout(),
        if matches!(recovery, Some((_, "interrupt"))) {
            INTERRUPTED
        } else {
            0
        },
        &format!("{case:?}"),
        |command| {
            if let Some((path, phase)) = recovery {
                command
                    .env("CKB_DST_RECOVERY_DB", path)
                    .env("CKB_DST_RECOVERY_PHASE", phase);
            }
            command.env("CKB_DST_TRACE_WORKER", serde_json::to_string(case).unwrap());
        },
    )
    .unwrap_or_else(|err| {
        if err.kind() == std::io::ErrorKind::TimedOut
            && let Some(dir) = env::var_os("CKB_DST_FAILURE_DIR")
        {
            let phase = recovery.map_or("single", |(_, phase)| phase);
            let message = err.to_string();
            let event = message
                .split_once("last event: ")
                .and_then(|(_, tail)| tail.lines().next())
                .unwrap_or("unknown");
            let checkpoint = event
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            let _ = fs::File::create_new(PathBuf::from(dir).join("timeout.txt"))
                .and_then(|mut file| writeln!(file, "{phase} {checkpoint}"));
        }
        panic!("{err}")
    });
    let journal = fs::read_to_string(journal.path()).unwrap();
    (output, journal)
}

fn observe(input: &Case) -> Observation {
    let (seed, markers): (_, &[&str]) = match *input {
        Case::ProtocolChecks { seed } => (
            seed,
            &[
                "ibd reassigned",
                "orphan stored",
                "orphan connected",
                "duplicate rejected",
            ],
        ),
        Case::LateBackup { seed } => (seed, &["stalled tip=0 ", "recovered tip="]),
        Case::Interrupted { seed, .. } => (
            seed,
            &[
                "verified round=0 ",
                "interrupted round=",
                "reopened ",
                "verified round=",
                "complete ",
            ],
        ),
        Case::Continuous {
            seed,
            rounds_per_stage,
            nodes,
            ..
        } => {
            assert!((3..=10).contains(&nodes));
            assert!((1..=16).contains(&rounds_per_stage));
            (
                seed,
                &[
                    "verified round=0 ",
                    "reopened ",
                    "verified round=",
                    "complete ",
                ],
            )
        }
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
        Case::UnknownParents {
            seed,
            disconnect,
            reconnects,
            ..
        } => {
            assert!(reconnects <= 8 && (disconnect || reconnects == 0));
            (
                seed,
                &[
                    "queue=1 requests=",
                    "queue=3 requests=",
                    "queue=2 requests=",
                    "queue=0 requests=",
                    "queue drained",
                ],
            )
        }
    };
    let (output, journal) = if matches!(input, Case::Interrupted { .. }) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chain");
        let (first, before) = launch(input, Some((&path, "interrupt")));
        if first.status.code() == Some(INTERRUPTED) {
            assert!(
                before
                    .lines()
                    .last()
                    .unwrap()
                    .starts_with("interrupted round=")
            );
            let (second, after) = launch(input, Some((&path, "resume")));
            (second, before + &after)
        } else {
            assert!(!first.status.success(), "worker missed the interruption");
            (first, before)
        }
    } else {
        launch(input, None)
    };
    assert!(
        journal.starts_with(&format!("seed={seed} ")),
        "worker did not start: {output:?}"
    );
    // Live pool and chain workers can finish at different virtual times.
    // Retain the raw watchdog log on failure, compare semantic milestones only.
    let journal = if matches!(input, Case::Continuous { .. } | Case::Interrupted { .. }) {
        let milestones = journal
            .lines()
            .filter(|line| {
                line.starts_with("seed=")
                    || line.starts_with("round=")
                    || line.starts_with("verified round=")
                    || line.starts_with("interrupted ")
                    || line.starts_with("reopened ")
                    || line.starts_with("complete ")
            })
            .collect::<Vec<_>>();
        if output.status.success() {
            if let Case::Continuous {
                rounds_per_stage, ..
            } = *input
            {
                check_continuous_milestones(&milestones, rounds_per_stage, false);
            } else {
                check_continuous_milestones(&milestones, RECOVERY_ROUNDS, true);
                if let Case::Interrupted {
                    fork: true,
                    partition_secs,
                    ..
                } = input
                {
                    let switches: Vec<_> = milestones
                        .iter()
                        .filter(|line| line.contains(" replaced="))
                        .collect();
                    assert_eq!(switches.len(), 2);
                    for (phase, line) in switches.iter().enumerate() {
                        let round = phase * RECOVERY_ROUNDS + 2;
                        assert!(line.starts_with(&format!("verified round={round} ")));
                        assert!(line.contains("synced=3 delivered=[0, 1, 2]"));
                        let duration = line
                            .split_whitespace()
                            .find_map(|f| f.strip_prefix("partition_secs="))
                            .map_or(0, |secs| secs.parse::<u64>().unwrap());
                        assert_eq!(duration, partition_secs[phase]);
                    }
                }
            }
        }
        milestones.join("\n")
    } else {
        journal
    };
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
    let case = case.resolve();
    Failure {
        attempts: [observe(&case), observe(&case)],
        case,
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
        write_new(&path.with_file_name("case.json"), &result.case);
        panic!("trace failure saved to {}: {a:?} vs {b:?}", path.display());
    }
    let [first, _] = result.attempts;
    first
}

fn require_failure(failure: &Failure) {
    let [a, b] = &failure.attempts;
    assert!(
        a.panic.is_some() || a != b,
        "input describes a successful run"
    );
}

fn reproduce(failure: &Failure) {
    require_failure(failure);
    assert_eq!(
        run(failure.case.clone()).attempts,
        failure.attempts,
        "failure changed"
    );
}

// Try smaller fault sets without changing the seed or scenario.
fn reductions(case: Case) -> Vec<Case> {
    let mut variants = Vec::new();
    match case {
        Case::ProtocolChecks { .. } | Case::LateBackup { .. } => {}
        Case::Interrupted {
            seed,
            fork,
            partition_secs,
            ref schedule,
        } => {
            if fork {
                variants.push(Case::Interrupted {
                    seed,
                    fork: false,
                    partition_secs: [0; 2],
                    schedule: schedule
                        .as_ref()
                        .map(failover::Schedule::without_fork_and_leaves),
                });
            }
            for phase in 0..2 {
                let mut shorter = partition_secs;
                for seconds in [0, 1] {
                    if seconds < partition_secs[phase] {
                        shorter[phase] = seconds;
                        variants.push(Case::Interrupted {
                            seed,
                            fork,
                            partition_secs: shorter,
                            schedule: schedule.clone(),
                        });
                    }
                }
            }
            if let Some(plan) = schedule {
                variants.extend(plan.simpler().into_iter().map(|s| Case::Interrupted {
                    seed,
                    fork,
                    partition_secs,
                    schedule: Some(s),
                }));
            }
        }
        Case::Continuous {
            seed,
            rounds_per_stage,
            nodes,
            ref schedule,
        } => {
            variants.extend((1..rounds_per_stage).map(|n| Case::Continuous {
                seed,
                rounds_per_stage: n,
                nodes,
                schedule: schedule.as_ref().map(|s| s.shortened(n)),
            }));
        }
        Case::Failover {
            seed,
            delay_ms,
            drop_backup,
            repeat_backup,
            sync_first,
        } => {
            let make = |delay_ms, drop_backup, repeat_backup, sync_first| Case::Failover {
                seed,
                delay_ms,
                drop_backup,
                repeat_backup,
                sync_first,
            };
            variants.extend([
                make(0, drop_backup, repeat_backup, sync_first),
                make(delay_ms, drop_backup, repeat_backup, false),
                make(delay_ms, false, repeat_backup, sync_first),
                make(delay_ms, drop_backup, false, sync_first),
            ]);
        }
        Case::UnknownParents {
            seed,
            disconnect,
            reconnects,
            pressure,
        } => {
            let make = |reconnects, pressure| Case::UnknownParents {
                seed,
                disconnect,
                reconnects,
                pressure,
            };
            variants.push(make(reconnects, false));
            variants.extend((0..reconnects).map(|n| make(n, pressure)));
        }
    }
    variants.retain(|other| *other != case);
    variants
}

// Only optional stimuli and timestamps can change. Preserve protocol observations.
fn checkpoints(o: &Observation) -> Vec<String> {
    o.journal
        .lines()
        .map(|line| {
            line.split_once(' ')
                .filter(|(time, _)| time.parse::<u64>().is_ok())
                .map_or(line, |(_, event)| event)
        })
        .filter(|event| {
            !event.starts_with("churn ")
                && !event.starts_with("pressure queue=")
                && !matches!(
                    *event,
                    "B repeated announcement"
                        | "Sync disconnected first"
                        | "dropped B announcement"
                )
        })
        .map(|event| {
            // Round plans are inputs. Keep the identity of the work and all
            // observed owners, deliveries, sessions, replacements and pool sizes.
            if event.starts_with("round=") {
                event
                    .split_whitespace()
                    .filter(|field| {
                        ["round=", "source=", "tip=", "tx=", "fork="]
                            .iter()
                            .any(|key| field.starts_with(key))
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            } else if event.starts_with("verified round=") {
                event
                    .split_whitespace()
                    .filter(|field| !field.starts_with("partition_secs="))
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                event.to_owned()
            }
        })
        .collect()
}

fn minimize(failure: Failure) -> Failure {
    reproduce(&failure);
    let reduced = reduce(failure, run);
    reproduce(&reduced);
    reduced
}

fn reduce(mut failure: Failure, evaluate: impl Fn(Case) -> Failure) -> Failure {
    let [a, b] = &failure.attempts;
    assert!(a == b && a.panic.is_some(), "requires a repeatable panic");
    loop {
        let original = &failure.attempts[0];
        let Some(next) = reductions(failure.case.clone())
            .into_iter()
            .map(&evaluate)
            .find(|candidate| {
                let [first, second] = &candidate.attempts;
                first == second
                    && first.panic == original.panic
                    && checkpoints(first) == checkpoints(original)
            })
        else {
            break;
        };
        failure = next;
    }
    failure
}

#[test]
fn reduction_preserves_the_failed_request_and_connection_state() {
    let case = |reconnects, pressure| Case::UnknownParents {
        seed: 7,
        disconnect: true,
        pressure,
        reconnects,
    };
    // Model a failure requiring two reconnects. Fewer sessions produce the
    // same panic text at a different request checkpoint.
    let evaluate = |case| {
        let Case::UnknownParents {
            reconnects,
            pressure,
            ..
        } = case
        else {
            unreachable!()
        };
        let observation = || {
            let mut journal = String::from("seed=7 UnknownParents disconnect=true\n");
            for i in 0..reconnects {
                journal.push_str(&format!("{i} churn {i}\n"));
            }
            if pressure {
                journal.push_str("8 pressure queue=32767\n");
            }
            let target = if reconnects >= 2 { "A" } else { "B" };
            journal.push_str(&format!("{} requests={target}", 10 + reconnects));
            Observation {
                journal,
                panic: Some("request failed".into()),
            }
        };
        Failure {
            case,
            attempts: [observation(), observation()],
        }
    };
    assert_eq!(
        reduce(evaluate(case(5, true)), evaluate).case,
        case(2, false)
    );
}

#[test]
fn generated_schedules_round_trip_and_keep_a_backup_announcement() {
    for seed in 0..64 {
        for case in generate(seed) {
            let saved = serde_json::to_vec(&case).unwrap();
            assert_eq!(serde_json::from_slice::<Case>(&saved).unwrap(), case);
            if let Case::Failover {
                drop_backup,
                repeat_backup,
                ..
            } = case
            {
                assert!(!drop_backup || repeat_backup);
            }
        }
    }
}

fn write_new(path: &Path, value: &impl Serialize) {
    fs::File::create_new(path)
        .unwrap()
        .write_all(&serde_json::to_vec_pretty(value).unwrap())
        .unwrap();
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recording {
    case: Case,
    expected: String,
}

impl Recording {
    fn replay(self) {
        assert!(
            matches!(
                &self.case,
                Case::ProtocolChecks { .. }
                    | Case::LateBackup { .. }
                    | Case::Continuous {
                        schedule: Some(_),
                        ..
                    }
                    | Case::Interrupted {
                        schedule: Some(_),
                        ..
                    }
            ),
            "recording needs an explicit schedule"
        );
        let actual = check_pair(run(self.case));
        assert_eq!(
            actual.journal, self.expected,
            "recorded checkpoints changed"
        );
    }
}

fn replay_cases(path: &Path) {
    if path.is_file() {
        let bytes = fs::read(path).unwrap();
        if let Ok(recording) = serde_json::from_slice::<Recording>(&bytes) {
            recording.replay();
        } else {
            let case = serde_json::from_slice(&bytes)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            check(case);
        }
        return;
    }
    let mut files: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|item| item.unwrap().path())
        .filter(|file| file.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "empty trace corpus");
    for file in files {
        assert!(file.is_file());
        replay_cases(&file);
    }
}

#[test]
fn regression_traces() {
    replay_cases(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/relayer/tests/fixtures/traces")
            .as_path(),
    );
}

#[test]
fn replay_saved_trace() {
    let Some(path) = env::var_os("CKB_DST_TRACE_INPUT") else {
        return;
    };
    let path = Path::new(&path);
    let failure = || serde_json::from_slice::<Failure>(&fs::read(path).unwrap()).unwrap();
    if let Some(out) = env::var_os("CKB_DST_TRACE_RECORD") {
        let input: Case = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert!(
            matches!(
                input,
                Case::Continuous { .. }
                    | Case::Interrupted { .. }
                    | Case::LateBackup { .. }
                    | Case::ProtocolChecks { .. }
            ),
            "unsupported recording scenario"
        );
        let pair = run(input);
        let case = pair.case.clone();
        let expected = check_pair(pair).journal;
        write_new(Path::new(&out), &Recording { case, expected });
    } else if let Some(out) = env::var_os("CKB_DST_TRACE_MINIMIZE") {
        write_new(Path::new(&out), &minimize(failure()));
    } else if let Some(out) = env::var_os("CKB_DST_TRACE_PROMOTE") {
        let old = failure();
        require_failure(&old);
        check(old.case.clone());
        write_new(Path::new(&out), &old.case);
    } else if env::var_os("CKB_DST_TRACE_REPRODUCE").is_some() {
        reproduce(&failure());
    } else {
        replay_cases(path);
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
                let mut baseline = observe(&case);
                for _ in 1..8 {
                    baseline = check_pair(Failure {
                        case: case.clone(),
                        attempts: [baseline, observe(&case)],
                    });
                }
                eprintln!("8 matching runs for {case:?}");
            });
        }
    });
}

#[test]
#[ignore = "repeat seeded protocol scenarios in fresh workers"]
fn seeded_protocol_soak() {
    let rounds = env::var("CKB_DST_TRACE_ROUNDS").map_or(16, |value| value.parse::<u64>().unwrap());
    assert!((1..=1024).contains(&rounds));
    let first = env::var("CKB_DST_TRACE_FIRST").map_or(7, |value| value.parse::<u64>().unwrap());
    let last = first.checked_add(rounds - 1).expect("trace seed overflow");
    for seed in first..=last {
        let cases = generate(seed);
        eprintln!("trace round {seed} {cases:?}");
        std::thread::scope(|workers| {
            for case in cases {
                workers.spawn(move || check(case));
            }
        });
    }
}

#[test]
fn interrupted_reduction_preserves_the_failing_recovery() {
    let original = Case::Interrupted {
        seed: 7,
        fork: true,
        partition_secs: [120, 600],
        schedule: None,
    }
    .resolve();
    // A one-second partition gives the same panic on a different session.
    // Removing the second partition altogether makes the failure disappear.
    let evaluate = |case: Case| {
        let Case::Interrupted {
            partition_secs: [first, second],
            ref schedule,
            ..
        } = case
        else {
            unreachable!()
        };
        let delay = serde_json::to_value(schedule).unwrap()["rounds"][0]["delay_ms"]
            .as_u64()
            .unwrap();
        let owner = if second == 1 { "A" } else { "B" };
        let observe = || Observation {
            journal: format!(
                "round=2 source=0 delay={delay} tip=X tx=Y\nverified round=2 owner={owner} partition_secs={first} pool=3\ninterrupted round=4 tip=X\nreopened X"
            ),
            panic: (second > 0).then(|| "recovery stalled".into()),
        };
        Failure {
            case,
            attempts: [observe(), observe()],
        }
    };
    let reduced = reduce(evaluate(original), evaluate);
    let Case::Interrupted {
        partition_secs,
        schedule: Some(plan),
        ..
    } = reduced.case
    else {
        unreachable!()
    };
    assert_eq!(partition_secs, [0, 600]);
    assert!(plan.simpler().is_empty());
}
