use super::*;
use crate::runtime::compute::{ComputePermit, PermitLease};
use crate::runtime::verification::tests::test_compute_pool;
use ckb_snapshot::Snapshot;
use ckb_store::data_loader_wrapper::DataLoaderWrapper;
use futures_util::poll;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use tokio::sync::{Semaphore, mpsc as async_mpsc, oneshot};

const TEST_TIMEOUT: Duration = Duration::from_secs(3);

struct Invocation {
    pause: Pause,
    finish: mpsc::Sender<Result<TerminatedResult, Error>>,
}

fn controlled_vm() -> (
    impl FnMut(Pause) -> Result<TerminatedResult, Error> + Send,
    async_mpsc::UnboundedReceiver<Invocation>,
    oneshot::Receiver<()>,
) {
    let (started, invocations) = async_mpsc::unbounded_channel();
    let (dropped, finished) = oneshot::channel();
    let mut dropped = Some(dropped);
    let lifetime = crate::util::OnDrop::new(move || {
        let _ = dropped.take().unwrap().send(());
    });
    let execute = move |pause| {
        let _ = &lifetime;
        let (finish, result) = mpsc::channel();
        started.send(Invocation { pause, finish }).unwrap();
        result
            .recv_timeout(TEST_TIMEOUT)
            .expect("test must release VM")
    };
    (execute, invocations, finished)
}

fn success() -> TerminatedResult {
    TerminatedResult {
        exit_code: 0,
        consumed_cycles: 42,
    }
}

fn consume_cpu(duration: Duration) {
    let start = CpuTime::now().unwrap();
    while start.elapsed().unwrap() < duration {
        std::hint::spin_loop();
    }
}

fn runner_with<'a>(
    command: &'a mut watch::Receiver<ChunkCommand>,
    remaining: Option<Duration>,
) -> VmRunner<'a> {
    VmRunner {
        command,
        remaining,
        compute: test_compute_pool(),
        permit: None,
    }
}

#[test]
fn failed_measurement_cannot_accept_or_resume_but_preserves_vm_failures() {
    for result in [Ok(success()), Err(Error::Pause)] {
        assert_eq!(
            unmeasured_result(result, io::Error::other("clock failed")).unwrap_err(),
            Error::External("stopped".into())
        );
    }
    for error in [
        Error::CyclesExceeded,
        Error::Unexpected("ordinary VM error".into()),
    ] {
        assert_eq!(
            unmeasured_result(Err(error.clone()), io::Error::other("clock failed")).unwrap_err(),
            error
        );
    }
    let failed = TerminatedResult {
        exit_code: 1,
        consumed_cycles: 42,
    };
    let res = unmeasured_result(Ok(failed), io::Error::other("clock failed")).unwrap();
    assert_eq!((res.exit_code, res.consumed_cycles), (1, 42));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_pause_wins_late_monitor_failure_while_running_monitor_failure_stops() {
    // 1. Late monitor failure after completed pause preserves Pause + Resume.
    {
        let (_cmd, mut rx) = watch::channel(ChunkCommand::Resume);
        let (release, released) = mpsc::channel();
        let (done_tx, done_rx) = oneshot::channel();
        let completed = tokio::spawn(async move {
            released.recv_timeout(TEST_TIMEOUT).unwrap();
            let _ = done_tx.send(Ok((
                Err::<TerminatedResult, _>(Error::Pause),
                Duration::from_millis(1),
            )));
        })
        .abort_handle();
        let child = VmTask {
            pause: Pause::new(),
            handle: PermittedTask::from_receiver(done_rx),
        };
        let mut desired = ChunkCommand::Resume;
        let (res, receipt) = child
            .join(&mut rx, &mut desired, async move {
                release.send(()).unwrap();
                let t0 = std::time::Instant::now();
                while !completed.is_finished() {
                    assert!(t0.elapsed() < TEST_TIMEOUT);
                    std::thread::yield_now();
                }
                Err(io::Error::other("old thread exited"))
            })
            .await
            .unwrap();
        assert_eq!(
            (res.unwrap_err(), receipt, desired),
            (Error::Pause, Duration::from_millis(1), ChunkCommand::Resume)
        );
    }

    // 2. Active monitor failure interrupts and joins before returning Stop.
    {
        let (cmd, mut rx) = watch::channel(ChunkCommand::Resume);
        let (release, released) = oneshot::channel();
        let pause = Pause::new();
        let (done_tx, done_rx) = oneshot::channel();
        tokio::spawn(async move {
            released.await.unwrap();
            let _ = done_tx.send(Ok(Err::<TerminatedResult, _>(Error::Pause)));
        });
        let child = VmTask {
            pause: pause.clone(),
            handle: PermittedTask::from_receiver(done_rx),
        };
        let mut desired = ChunkCommand::Resume;
        let mut joined = Box::pin(child.join(&mut rx, &mut desired, async {
            Err(io::Error::other("clock unavailable"))
        }));
        assert!(poll!(&mut joined).is_pending() && pause.has_interrupted());
        cmd.send(ChunkCommand::Resume).unwrap();
        assert!(poll!(&mut joined).is_pending());
        release.send(()).unwrap();
        assert_eq!(
            (joined.await.unwrap().unwrap_err(), desired),
            (Error::Pause, ChunkCommand::Stop)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn cpu_monitor_requires_progress_bounds_polling_and_surfaces_read_errors() {
    use std::cell::Cell;
    let limit = Duration::from_millis(100);

    // 1. Repeated wall intervals without CPU progress do not expire budget.
    let (cpu, samples) = (Cell::new(Duration::ZERO), Cell::new(0));
    let wait = wait_for_cpu_budget(limit, || {
        samples.set(samples.get() + 1);
        Ok(cpu.get())
    });
    tokio::pin!(wait);
    assert!(poll!(&mut wait).is_pending());
    for count in 2..=4 {
        tokio::time::advance(limit * 2).await;
        assert!(poll!(&mut wait).is_pending() && samples.get() == count);
    }
    cpu.set(limit);
    tokio::time::advance(limit * 2).await;
    assert!(matches!(poll!(&mut wait), std::task::Poll::Ready(Ok(()))));

    // 2. Near-exhausted budget bounds poll rate.
    let (cpu, samples) = (Cell::new(limit - Duration::from_nanos(1)), Cell::new(0));
    let wait = wait_for_cpu_budget(limit, || {
        samples.set(samples.get() + 1);
        Ok(cpu.get())
    });
    tokio::pin!(wait);
    assert!(poll!(&mut wait).is_pending());
    for step in 1..=20 {
        tokio::time::advance(Duration::from_micros(100)).await;
        assert!(poll!(&mut wait).is_pending() && samples.get() <= 1 + step / 10);
    }
    assert!(samples.get() > 1);
    cpu.set(limit);
    tokio::time::advance(Duration::from_millis(2)).await;
    assert!(matches!(poll!(&mut wait), std::task::Poll::Ready(Ok(()))));

    // 3. Clock read failure surfaces as an IO error on first or later read.
    for fail_first in [true, false] {
        let mut fail = fail_first;
        let wait = wait_for_cpu_budget(limit, || {
            if fail {
                Err(io::Error::other("clock unavailable"))
            } else {
                fail = true;
                Ok(Duration::ZERO)
            }
        });
        tokio::pin!(wait);
        if !fail_first {
            assert!(poll!(&mut wait).is_pending());
            tokio::time::advance(limit * 2).await;
        }
        let err = wait.await.unwrap_err();
        assert_eq!(
            (err.kind(), err.to_string()),
            (io::ErrorKind::Other, "clock unavailable".to_owned())
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn resume_and_suspension_honor_slice_completion_and_preserve_budget() {
    // 1. Resume waits for the interrupted slice to return before launching the next slice.
    {
        let (cmd, mut rx) = watch::channel(ChunkCommand::Resume);
        let (execute, mut inv, dropped) = controlled_vm();
        let mut runner = runner_with(&mut rx, Some(TEST_TIMEOUT));
        let mut fut = Box::pin(runner.run_vm(execute));
        assert!(poll!(&mut fut).is_pending());
        let first = inv.recv().await.unwrap();
        cmd.send(ChunkCommand::Suspend).unwrap();
        assert!(poll!(&mut fut).is_pending() && first.pause.has_interrupted());
        cmd.send(ChunkCommand::Resume).unwrap();
        assert!(
            poll!(&mut fut).is_pending()
                && first.pause.has_interrupted()
                && inv.try_recv().is_err()
        );
        first.finish.send(Err(Error::Pause)).unwrap();
        let next = tokio::select! {
            r = &mut fut => panic!("ended before resuming: {r:?}"),
            i = inv.recv() => i.unwrap(),
        };
        assert!(!next.pause.has_interrupted());
        next.finish.send(Ok(success())).unwrap();
        assert_eq!(fut.await.unwrap().unwrap().consumed_cycles, 42);
        dropped.await.unwrap();
    }

    // 2. Suspension longer than remaining budget does not spend CPU budget.
    {
        let (cmd, mut rx) = watch::channel(ChunkCommand::Resume);
        let (execute, mut inv, dropped) = controlled_vm();
        let mut runner = runner_with(&mut rx, Some(Duration::from_millis(250)));
        let mut fut = Box::pin(runner.run_vm(execute));
        assert!(poll!(&mut fut).is_pending());
        let first = inv.recv().await.unwrap();
        cmd.send(ChunkCommand::Suspend).unwrap();
        assert!(poll!(&mut fut).is_pending() && first.pause.has_interrupted());
        first.finish.send(Err(Error::Pause)).unwrap();
        tokio::select! {
            r = &mut fut => panic!("suspension spent budget: {r:?}"),
            _ = tokio::time::sleep(Duration::from_millis(350)) => {}
        }
        cmd.send(ChunkCommand::Resume).unwrap();
        let resumed = tokio::select! {
            r = &mut fut => panic!("ended before resuming: {r:?}"),
            i = inv.recv() => i.unwrap(),
        };
        resumed.finish.send(Ok(success())).unwrap();
        assert_eq!(fut.await.unwrap().unwrap().consumed_cycles, 42);
        dropped.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn off_cpu_wait_does_not_interrupt_or_exhaust_execution() {
    for suspend_before_completion in [false, true] {
        let (cmd, mut rx) = watch::channel(ChunkCommand::Resume);
        let (execute, mut inv, dropped) = controlled_vm();
        let mut runner = runner_with(&mut rx, Some(Duration::from_millis(100)));
        let mut fut = Box::pin(runner.run_vm(execute));
        assert!(poll!(&mut fut).is_pending());
        let running = inv.recv().await.unwrap();
        let mut interrupted = false;
        for _ in 0..3 {
            tokio::select! {
                r = &mut fut => panic!("child not returned: {r:?}"),
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            assert!(poll!(&mut fut).is_pending() && inv.try_recv().is_err());
            interrupted |= running.pause.has_interrupted();
        }
        if suspend_before_completion {
            cmd.send(ChunkCommand::Suspend).unwrap();
            assert!(poll!(&mut fut).is_pending() && running.pause.has_interrupted());
            cmd.send(ChunkCommand::Resume).unwrap();
            assert!(poll!(&mut fut).is_pending());
            running.finish.send(Err(Error::Pause)).unwrap();
            let resumed = tokio::select! {
                r = &mut fut => panic!("off-CPU exhausted budget: {r:?}"),
                i = inv.recv() => i.unwrap(),
            };
            assert!(!resumed.pause.has_interrupted());
            resumed.finish.send(Ok(success())).unwrap();
        } else {
            running.finish.send(Ok(success())).unwrap();
        }
        assert!(!interrupted && fut.await.unwrap().unwrap().consumed_cycles == 42);
        assert!(!runner.remaining.unwrap().is_zero());
        dropped.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stop_cancel_and_closed_control_join_or_release_running_and_suspended_work() {
    // 1. Suspended start: Stop, closed channel, and Drop release without entering scheduler.
    for mode in ["stop", "close", "cancel"] {
        let (cmd, mut rx) = watch::channel(ChunkCommand::Suspend);
        let (execute, mut inv, dropped) = controlled_vm();
        let mut runner = runner_with(&mut rx, Some(TEST_TIMEOUT));
        let mut fut = Box::pin(runner.run_vm(execute));
        assert!(poll!(&mut fut).is_pending());
        match mode {
            "stop" => {
                cmd.send(ChunkCommand::Stop).unwrap();
                assert_eq!(fut.await.unwrap_err(), Error::External("stopped".into()));
            }
            "close" => {
                drop(cmd);
                assert_eq!(fut.await.unwrap_err(), Error::External("stopped".into()));
            }
            _ => drop(fut),
        }
        tokio::time::timeout(TEST_TIMEOUT, dropped)
            .await
            .unwrap()
            .unwrap();
        assert!(inv.recv().await.is_none());
    }

    // 2. Running slice: Stop (+ late Resume), closed channel, and Drop interrupt and join.
    for mode in ["stop", "close", "cancel"] {
        let (cmd, mut rx) = watch::channel(ChunkCommand::Resume);
        let (execute, mut inv, dropped) = controlled_vm();
        let mut runner = runner_with(&mut rx, Some(TEST_TIMEOUT));
        let mut fut = Box::pin(runner.run_vm(execute));
        assert!(poll!(&mut fut).is_pending());
        let running = inv.recv().await.unwrap();
        match mode {
            "stop" => {
                cmd.send(ChunkCommand::Stop).unwrap();
                assert!(poll!(&mut fut).is_pending());
                cmd.send(ChunkCommand::Resume).unwrap();
                assert!(poll!(&mut fut).is_pending() && running.pause.has_interrupted());
                running.finish.send(Err(Error::Pause)).unwrap();
                assert_eq!(fut.await.unwrap_err(), Error::External("stopped".into()));
            }
            "close" => {
                drop(cmd);
                assert!(poll!(&mut fut).is_pending() && running.pause.has_interrupted());
                running.finish.send(Err(Error::Pause)).unwrap();
                assert_eq!(fut.await.unwrap_err(), Error::External("stopped".into()));
            }
            _ => {
                drop(fut);
                assert!(running.pause.has_interrupted());
                running.finish.send(Err(Error::Pause)).unwrap();
            }
        }
        tokio::time::timeout(TEST_TIMEOUT, dropped)
            .await
            .unwrap()
            .unwrap();
        assert!(inv.recv().await.is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cpu_limit_survives_resume_flood_and_joins_vm_on_a_single_worker() {
    cpu_limit_under_resume_flood().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cpu_monitor_keeps_progress_from_a_local_set() {
    tokio::task::LocalSet::new()
        .run_until(cpu_limit_under_resume_flood())
        .await;
}

async fn cpu_limit_under_resume_flood() {
    let (cmd, mut rx) = watch::channel(ChunkCommand::Resume);
    let (started, start) = mpsc::channel::<Pause>();
    let (stop_wd, stopped) = mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        if let Ok(pause) = start.recv_timeout(TEST_TIMEOUT)
            && stopped.recv_timeout(TEST_TIMEOUT).is_err()
        {
            pause.interrupt();
            return false;
        }
        true
    });
    let (dropped, finished) = oneshot::channel();
    let mut dropped = Some(dropped);
    let lifetime = crate::util::OnDrop::new(move || {
        let _ = dropped.take().unwrap().send(());
    });
    let mut runner = runner_with(&mut rx, Some(Duration::from_millis(10)));
    let verification = runner.run_vm(move |pause: Pause| {
        let _ = &lifetime;
        let _ = started.send(pause.clone());
        while !pause.has_interrupted() {
            std::hint::spin_loop();
        }
        Err(Error::Pause)
    });
    tokio::pin!(verification);
    let result = loop {
        tokio::select! {
            biased;
            r = &mut verification => break r,
            _ = tokio::task::yield_now() => { cmd.send(ChunkCommand::Resume).unwrap(); }
        }
    };
    let _ = stop_wd.send(());
    assert!(watchdog.join().unwrap() && result.unwrap().is_none() && finished.await.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn budget_accounting_shares_across_groups_resumes_and_preserves_determined_failures() {
    let (_cmd, mut rx) = watch::channel(ChunkCommand::Resume);
    let mut runner = runner_with(&mut rx, Some(TEST_TIMEOUT));

    // 1. Groups share budget; exceeding remaining budget refuses normal completion & next group.
    assert!(
        runner
            .run_vm(|_| {
                consume_cpu(Duration::from_millis(2));
                Ok(success())
            })
            .await
            .unwrap()
            .is_some()
    );
    assert!(runner.remaining.unwrap() < TEST_TIMEOUT);
    runner.remaining = Some(Duration::from_nanos(1));
    assert!(
        runner
            .run_vm(|_| {
                consume_cpu(Duration::from_millis(2));
                Ok(success())
            })
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(runner.remaining, Some(Duration::ZERO));
    assert!(
        runner
            .run_vm(|_| panic!("shared budget exhausted"))
            .await
            .unwrap()
            .is_none()
    );

    // 2. Nonzero script exit & consensus VM errors take precedence over simultaneous budget exhaustion.
    runner.remaining = Some(Duration::from_nanos(1));
    let failed = runner
        .run_vm(|_| {
            consume_cpu(Duration::from_millis(2));
            Ok(TerminatedResult {
                exit_code: -1,
                consumed_cycles: 77,
            })
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (failed.exit_code, failed.consumed_cycles, runner.remaining),
        (-1, 77, Some(Duration::ZERO))
    );

    runner.remaining = Some(Duration::from_nanos(1));
    let err = runner
        .run_vm(|_| {
            consume_cpu(Duration::from_millis(2));
            Err(Error::CyclesExceeded)
        })
        .await
        .unwrap_err();
    assert_eq!(
        (err, runner.remaining),
        (Error::CyclesExceeded, Some(Duration::ZERO))
    );

    // 3. Resumed slices spend one cumulative CPU budget without replenishing.
    let attempts = Arc::new(AtomicUsize::new(0));
    let obs = Arc::clone(&attempts);
    runner.remaining = Some(Duration::from_millis(120));
    let res = runner
        .run_vm(move |_| {
            let n = obs.fetch_add(1, Ordering::SeqCst);
            consume_cpu(Duration::from_millis(50));
            if n < 2 {
                Err(Error::Pause)
            } else {
                Ok(success())
            }
        })
        .await
        .unwrap();
    assert!(
        res.is_none()
            && (2..=3).contains(&attempts.load(Ordering::SeqCst))
            && runner.remaining == Some(Duration::ZERO)
    );

    // 4. Clearing Pause after CPU interrupt does not rearm the completed monitor.
    let (mut execute, mut inv, dropped) = controlled_vm();
    runner.remaining = Some(Duration::from_millis(10));
    let mut fut = Box::pin(runner.run_vm(move |pause: Pause| {
        while !pause.has_interrupted() {
            std::hint::spin_loop();
        }
        execute(pause)
    }));
    assert!(poll!(&mut fut).is_pending());
    let mut running = tokio::select! {
        r = &mut fut => panic!("slice not returned: {r:?}"),
        i = inv.recv() => i.unwrap(),
    };
    assert!(running.pause.has_interrupted());
    running.pause.free();
    assert!(poll!(&mut fut).is_pending() && !running.pause.has_interrupted());
    running.finish.send(Err(Error::Pause)).unwrap();
    assert!(fut.await.unwrap().is_none());
    dropped.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn joined_receipt_excludes_post_completion_and_runtime_queue_delays() {
    let (_cmd, mut rx) = watch::channel(ChunkCommand::Resume);
    let (done_tx, done_rx) = oneshot::channel();
    let completed = tokio::spawn(async move {
        let start = CpuTime::now().unwrap();
        consume_cpu(Duration::from_millis(2));
        let _ = done_tx.send(Ok(start.elapsed().unwrap()));
    })
    .abort_handle();
    let child = VmTask {
        pause: Pause::new(),
        handle: PermittedTask::from_receiver(done_rx),
    };
    tokio::time::timeout(TEST_TIMEOUT, async {
        while !completed.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let limit = Duration::from_millis(250);
    tokio::time::sleep(limit + Duration::from_millis(100)).await;
    let mut desired = ChunkCommand::Resume;
    let elapsed = child
        .join(&mut rx, &mut desired, async {
            Err(io::Error::other("old thread unavailable"))
        })
        .await
        .unwrap();
    assert!(
        elapsed >= Duration::from_millis(2) && elapsed < limit && desired == ChunkCommand::Resume
    );
}

#[test]
fn waiting_for_a_runtime_worker_does_not_spend_vm_time() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (occupied, worker_occupied) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let blocker = runtime.spawn(async move {
        occupied.send(()).unwrap();
        released.recv_timeout(TEST_TIMEOUT).unwrap();
    });
    worker_occupied.recv_timeout(TEST_TIMEOUT).unwrap();
    runtime.block_on(async {
        let (_cmd, mut rx) = watch::channel(ChunkCommand::Resume);
        let mut runner = runner_with(&mut rx, Some(Duration::from_millis(250)));
        let mut fut = Box::pin(runner.run_vm(|_| Ok(success())));
        assert!(poll!(&mut fut).is_pending());
        std::thread::sleep(Duration::from_millis(350));
        release.send(()).unwrap();
        blocker.await.unwrap();
        assert_eq!(fut.await.unwrap().unwrap().consumed_cycles, 42);
    });
}

fn dev_script_verifier(
    dev_hardforks: bool,
    version: ckb_script::ScriptVersion,
    programs: &[&'static [u8]],
) -> ckb_script::TransactionScriptsVerifier<
    ckb_store::data_loader_wrapper::DataLoaderWrapper<ckb_snapshot::Snapshot>,
> {
    use super::super::tests::{program_transaction, snapshot};
    use ckb_chain_spec::consensus::ConsensusBuilder;
    use ckb_store::data_loader_wrapper::AsDataLoader;
    use ckb_types::core::hardfork::HardForks;
    use ckb_verification::TxVerifyEnv;

    let mut builder = ConsensusBuilder::default();
    if dev_hardforks {
        builder = builder.hardfork_switch(HardForks::new_dev());
    }
    let snap = snapshot(Arc::new(builder.build()));
    let env = Arc::new(TxVerifyEnv::new_submit(snap.tip_header()));
    ckb_script::TransactionScriptsVerifier::new(
        program_transaction(version, programs),
        snap.as_data_loader(),
        snap.cloned_consensus(),
        env,
    )
}

fn scheduler_programs(version: ckb_script::ScriptVersion) -> &'static [&'static [u8]] {
    if version == ckb_script::ScriptVersion::V2 {
        &[
            include_bytes!("../../../../script/testdata/spawn_caller_exec"),
            include_bytes!("../../../../script/testdata/current_cycles"),
        ]
    } else {
        &[include_bytes!("../../../../script/testdata/debugger")]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn scheduler_state_cycles_and_clock_attribution_survive_pauses() {
    use ckb_script::ScriptVersion;

    // 1. Joined pauses preserve exit_code and consumed_cycles across V0/V1/V2.
    for version in [ScriptVersion::V0, ScriptVersion::V1, ScriptVersion::V2] {
        let verifier = dev_script_verifier(true, version, scheduler_programs(version));
        let (_, group) = verifier.groups().next().unwrap();
        let expected = verifier.detailed_run(group, u64::MAX).unwrap();
        let mut scheduler = verifier.create_scheduler(group).unwrap();
        let (_cmd, mut rx) = watch::channel(ChunkCommand::Resume);
        let mut runner = runner_with(&mut rx, Some(TEST_TIMEOUT));
        let mut attempts = 0;
        let actual = runner
            .run_vm(move |pause| {
                if attempts < 3 {
                    if version == ScriptVersion::V2 && attempts == 0 {
                        scheduler.iterate()?;
                    }
                    pause.interrupt();
                    attempts += 1;
                    let res = scheduler.run(RunMode::Pause(pause, u64::MAX));
                    assert!(matches!(res, Err(Error::Pause)));
                    res
                } else {
                    scheduler.run(RunMode::Pause(pause, u64::MAX))
                }
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (actual.exit_code, actual.consumed_cycles),
            (expected.exit_code, expected.consumed_cycles)
        );
    }

    // 2. Resuming a partially/fully run scheduler cannot regrant consumed cycles.
    for version in [ScriptVersion::V0, ScriptVersion::V2] {
        let verifier = dev_script_verifier(true, version, scheduler_programs(version));
        let (_, group) = verifier.groups().next().unwrap();
        let expected = verifier.detailed_run(group, u64::MAX).unwrap();
        for max_cycles in [expected.consumed_cycles - 1, expected.consumed_cycles] {
            let mut scheduler = verifier.create_scheduler(group).unwrap();
            scheduler.iterate().unwrap();
            let consumed = scheduler.consumed_cycles();
            assert!(consumed > 0);
            if version == ScriptVersion::V2 {
                assert!(!scheduler.terminated() && consumed < max_cycles);
            } else {
                assert!(scheduler.terminated() && consumed == expected.consumed_cycles);
            }
            let (_cmd, mut rx) = watch::channel(ChunkCommand::Resume);
            let mut runner = runner_with(&mut rx, Some(TEST_TIMEOUT));
            let res = runner.run(scheduler, max_cycles).await;
            if max_cycles < expected.consumed_cycles {
                assert!(matches!(res, Err(Error::CyclesExceeded)));
            } else {
                let actual = res.unwrap().unwrap();
                assert_eq!(
                    (actual.exit_code, actual.consumed_cycles),
                    (expected.exit_code, expected.consumed_cycles)
                );
            }
        }
    }

    // 3. Failed CPU receipt still preserves canonical nonzero exit attribution.
    struct FailedReceipt;
    impl SchedulerRunner<Scheduler<DataLoaderWrapper<Snapshot>, DebugPrinter, Machine>>
        for FailedReceipt
    {
        async fn run(
            &mut self,
            mut scheduler: Scheduler<DataLoaderWrapper<Snapshot>, DebugPrinter, Machine>,
            max_cycles: Cycle,
        ) -> Result<Option<TerminatedResult>, Error> {
            let res = scheduler.run(RunMode::Pause(Pause::new(), max_cycles));
            assert_ne!(res.as_ref().unwrap().exit_code, 0);
            unmeasured_result(res, io::Error::other("CPU receipt failed")).map(Some)
        }
    }
    let verifier = dev_script_verifier(
        false,
        ScriptVersion::V0,
        &[include_bytes!("../../../../script/testdata/always_failure")],
    );
    ckb_error::assert_error_eq!(
        verifier
            .verify_with_runner(u64::MAX, &mut FailedReceipt)
            .await
            .unwrap_err(),
        verifier.verify(u64::MAX).unwrap_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn compute_pool_runner_executes_on_dedicated_worker_and_enforces_budget() {
    let pool = ComputePool::new(2);
    let (_cmd, mut rx) = watch::channel(ChunkCommand::Resume);
    let (thread_tx, thread_rx) = mpsc::channel();
    let mut runner = VmRunner {
        command: &mut rx,
        remaining: Some(TEST_TIMEOUT),
        compute: &pool,
        permit: None,
    };
    let res = runner
        .run_vm(move |_| {
            let _ = thread_tx.send(std::thread::current().name().unwrap_or("").to_owned());
            consume_cpu(Duration::from_millis(2));
            Ok(success())
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(res.consumed_cycles, 42);
    assert!(
        thread_rx
            .recv_timeout(TEST_TIMEOUT)
            .unwrap()
            .starts_with("TxPoolCpu-")
    );
    assert!(runner.remaining.unwrap() < TEST_TIMEOUT);

    runner.remaining = Some(Duration::from_millis(10));
    assert!(
        runner
            .run_vm(|pause| {
                while !pause.has_interrupted() {
                    std::hint::spin_loop();
                }
                Err(Error::Pause)
            })
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(runner.remaining, Some(Duration::ZERO));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn uncapped_runner_suspend_coalesced_resume_stop_and_cancel_preserve_cpu_permit() {
    let pool = ComputePool::new(2);
    let semaphore = Arc::new(Semaphore::new(1));

    // Exercise: (a) stop after resume, (b) stop while awaiting permit after coalesced Suspend->Resume,
    // (c) drop while awaiting permit, and (d) repeated coalesced Suspend->Resume then completion.
    for mode in [
        "stop_running",
        "stop_waiting",
        "cancel_waiting",
        "coalesced_ok",
        "coalesced_ok",
    ] {
        let mut held = Some(ComputePermit::new(
            Arc::clone(&semaphore).try_acquire_owned().unwrap(),
            pool.signal(),
        ));
        let (cmd, mut rx) = watch::channel(ChunkCommand::Resume);
        let (execute, mut inv, dropped) = controlled_vm();
        let mut runner = VmRunner {
            command: &mut rx,
            remaining: None,
            compute: &pool,
            permit: Some(PermitLease::new(&mut held, &semaphore, pool.signal())),
        };
        let mut fut = Box::pin(runner.run_vm(execute));
        assert!(poll!(&mut fut).is_pending());
        let first = inv.recv().await.unwrap();
        assert_eq!(semaphore.available_permits(), 0);

        cmd.send(ChunkCommand::Suspend).unwrap();
        assert!(poll!(&mut fut).is_pending() && first.pause.has_interrupted());
        first.finish.send(Err(Error::Pause)).unwrap();
        tokio::time::timeout(TEST_TIMEOUT, async {
            while semaphore.available_permits() == 0 {
                assert!(poll!(&mut fut).is_pending());
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("suspended runner releases permit");

        // External task holds the sole permit; Resume + coalesced Suspend->Resume must never enter run_slice.
        let external = Arc::clone(&semaphore).try_acquire_owned().unwrap();
        cmd.send(ChunkCommand::Resume).unwrap();
        assert!(poll!(&mut fut).is_pending() && inv.try_recv().is_err());
        if mode != "stop_running" {
            cmd.send(ChunkCommand::Suspend).unwrap();
            cmd.send(ChunkCommand::Resume).unwrap();
            assert!(poll!(&mut fut).is_pending());
            tokio::task::yield_now().await;
            assert!(inv.try_recv().is_err() && semaphore.available_permits() == 0);
        }

        match mode {
            "stop_waiting" => {
                cmd.send(ChunkCommand::Stop).unwrap();
                assert_eq!(fut.await.unwrap_err(), Error::External("stopped".into()));
                drop(external);
            }
            "cancel_waiting" => {
                drop(fut);
                drop(runner);
                assert!(held.is_none() && semaphore.available_permits() == 0);
                drop(external);
            }
            "stop_running" => {
                drop(external);
                let resumed = tokio::select! { r = &mut fut => panic!("{r:?}"), i = inv.recv() => i.unwrap() };
                assert_eq!(semaphore.available_permits(), 0);
                cmd.send(ChunkCommand::Stop).unwrap();
                assert!(poll!(&mut fut).is_pending() && resumed.pause.has_interrupted());
                resumed.finish.send(Err(Error::Pause)).unwrap();
                assert_eq!(fut.await.unwrap_err(), Error::External("stopped".into()));
                drop(runner);
                drop(held);
            }
            _ => {
                drop(external);
                let resumed = tokio::select! { r = &mut fut => panic!("{r:?}"), i = inv.recv() => i.unwrap() };
                assert_eq!(semaphore.available_permits(), 0);
                resumed.finish.send(Ok(success())).unwrap();
                assert_eq!(fut.await.unwrap().unwrap().consumed_cycles, 42);
                drop(runner);
                drop(held);
            }
        }
        assert_eq!(semaphore.available_permits(), 1);
        dropped.await.unwrap();
    }
}
