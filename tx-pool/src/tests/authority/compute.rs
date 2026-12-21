use super::*;
use std::sync::mpsc;
use tokio::sync::Semaphore;

struct DropWitness {
    id: usize,
    dropped: mpsc::Sender<usize>,
}

impl Drop for DropWitness {
    fn drop(&mut self) {
        let _ = self.dropped.send(self.id);
    }
}

#[test]
fn completed_local_task_releases_its_captures_outside_the_queue() {
    struct CheckQueue(Arc<Shared>, mpsc::Sender<bool>);
    impl Drop for CheckQueue {
        fn drop(&mut self) {
            let _ = self.1.send(self.0.queue.try_lock().is_some());
        }
    }
    let pool = ComputePool::new(1);
    let (send, recv) = mpsc::channel();
    let witness = CheckQueue(Arc::clone(&pool.shared), send);
    assert!(
        pool.push_local(Box::new(move || {
            let _keep_alive = &witness;
            LocalStep::Finished
        }))
        .is_ok()
    );
    assert!(recv.recv_timeout(Duration::from_secs(5)).unwrap());
}

fn install_fail_first_spawn_hook(
    pool: &ComputePool,
    message: &'static str,
) -> (Arc<AtomicUsize>, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let hook_attempts = Arc::clone(&attempts);
    *pool.spawn_hook.lock() = Some(Arc::new(move |_id| {
        if hook_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().recv_timeout(Duration::from_secs(10));
            Some(Err(std::io::Error::other(message)))
        } else {
            None
        }
    }));
    (attempts, entered_rx, release_tx)
}

#[test]
fn cold_start_failure_on_local_queue_preserves_caller_identity_permits_and_recovers() {
    let pool = Arc::new(ComputePool::new(1));
    let permits = Arc::new(Semaphore::new(2));
    let (_attempts, entered_rx, release_tx) =
        install_fail_first_spawn_hook(&pool, "simulated cold-start local worker failure");

    let ran_a = Arc::new(AtomicUsize::new(0));
    let ran_b = Arc::new(AtomicUsize::new(0));
    let (dropped_tx, dropped_rx) = mpsc::channel();
    let (reply_a_tx, reply_a_rx) = mpsc::channel();
    let (reply_b_tx, reply_b_rx) = mpsc::channel();
    let make_task = |id: usize,
                     ran: Arc<AtomicUsize>,
                     permit: tokio::sync::OwnedSemaphorePermit,
                     reply_tx: mpsc::Sender<(usize, String)>|
     -> LocalTask {
        let witness = DropWitness {
            id,
            dropped: dropped_tx.clone(),
        };
        let mut state = Some((permit, reply_tx, witness));
        Box::new(move || {
            let Some((permit, reply_tx, witness)) = state.take() else {
                return LocalStep::Finished;
            };
            ran.fetch_add(1, Ordering::SeqCst);
            let worker = std::thread::current().name().unwrap_or("").to_owned();
            let _ = reply_tx.send((id, worker));
            drop(permit);
            drop(witness);
            LocalStep::Finished
        })
    };

    let p1 = Arc::clone(&permits).try_acquire_owned().unwrap();
    let p2 = Arc::clone(&permits).try_acquire_owned().unwrap();
    assert_eq!(permits.available_permits(), 0);

    let pool_a = Arc::clone(&pool);
    let task_a = make_task(1, Arc::clone(&ran_a), p1, reply_a_tx);
    let thread_a = std::thread::spawn(move || pool_a.push_local(task_a));

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("caller A entered cold-start spawn");

    let (b_started_tx, b_started_rx) = mpsc::channel();
    let (b_ack_tx, b_ack_rx) = mpsc::channel();
    let pool_b = Arc::clone(&pool);
    let task_b = make_task(2, Arc::clone(&ran_b), p2, reply_b_tx);
    let thread_b = std::thread::spawn(move || {
        let _ = b_started_tx.send(());
        let res = pool_b.push_local(task_b);
        let _ = b_ack_tx.send(res.is_ok());
        res
    });

    b_started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("caller B started");
    // Caller B must not be acknowledged before a live worker exists.
    assert!(
        b_ack_rx.recv_timeout(Duration::from_millis(50)).is_err(),
        "concurrent submission must wait until first worker startup settles"
    );

    release_tx.send(()).unwrap();

    let (kind, returned_a) = thread_a
        .join()
        .unwrap()
        .expect_err("caller A must fail when first worker creation fails");
    assert_eq!(kind, PushErrorKind::WorkerSpawnFailed);

    // Caller B must recover on the next spawn attempt and execute task 2 once.
    assert!(b_ack_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    assert!(thread_b.join().unwrap().is_ok());
    let (ran_id, worker_name) = reply_b_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(ran_id, 2);
    assert!(
        worker_name.starts_with("TxPoolCpu-"),
        "unexpected worker thread: {worker_name}"
    );
    assert_eq!(dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
    assert_eq!(ran_a.load(Ordering::SeqCst), 0);
    assert_eq!(ran_b.load(Ordering::SeqCst), 1);
    // Task 2 finished and released permit 2; permit 1 is still owned by returned_a.
    assert_eq!(permits.available_permits(), 1);
    assert!(reply_a_rx.try_recv().is_err());

    // Dropping returned_a proves it is caller A's exact task 1, never executed,
    // closes A's reply channel, and reclaims permit 1.
    drop(returned_a);
    assert_eq!(dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
    assert_eq!(reply_a_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert_eq!(ran_a.load(Ordering::SeqCst), 0);
    assert_eq!(ran_b.load(Ordering::SeqCst), 1);
    assert_eq!(permits.available_permits(), 2);

    {
        let q = pool.shared.queue.lock();
        assert_eq!(q.live_workers, 1);
        assert!(q.local.is_empty());
        assert_eq!(pool.shared.local_queued.load(Ordering::SeqCst), 0);
    }
    drop(pool);
}

#[test]
fn cold_start_failure_on_permitted_queue_preserves_caller_identity_permits_and_recovers() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let pool = Arc::new(ComputePool::new(1));
        let permits = Arc::new(Semaphore::new(2));
        let (_attempts, entered_rx, release_tx) =
            install_fail_first_spawn_hook(&pool, "simulated cold-start permitted worker failure");

        let ran_a = Arc::new(AtomicUsize::new(0));
        let ran_b = Arc::new(AtomicUsize::new(0));
        let (dropped_tx, dropped_rx) = mpsc::channel();

        let p1 = Arc::clone(&permits).try_acquire_owned().unwrap();
        let p2 = Arc::clone(&permits).try_acquire_owned().unwrap();
        assert_eq!(permits.available_permits(), 0);

        let pool_a = Arc::clone(&pool);
        let ran_a_clone = Arc::clone(&ran_a);
        let witness_a = DropWitness {
            id: 1,
            dropped: dropped_tx.clone(),
        };
        let fut_a = tokio::spawn(async move {
            let _permit = p1;
            pool_a
                .run_permitted(move || {
                    let _witness = witness_a;
                    ran_a_clone.fetch_add(1, Ordering::SeqCst);
                    1usize
                })
                .await
        });

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("caller A entered cold-start spawn");

        let (b_started_tx, b_started_rx) = mpsc::channel();
        let pool_b = Arc::clone(&pool);
        let ran_b_clone = Arc::clone(&ran_b);
        let witness_b = DropWitness {
            id: 2,
            dropped: dropped_tx.clone(),
        };
        let fut_b = tokio::spawn(async move {
            let _ = b_started_tx.send(());
            let _permit = p2;
            pool_b
                .run_permitted(move || {
                    let _witness = witness_b;
                    ran_b_clone.fetch_add(1, Ordering::SeqCst);
                    2usize
                })
                .await
        });

        b_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("caller B started");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !fut_b.is_finished(),
            "permitted caller B must not complete before first worker exists"
        );

        release_tx.send(()).unwrap();

        let res_a = fut_a.await.unwrap();
        assert!(
            matches!(res_a, Err(Error::Full(_))),
            "caller A should get worker startup error, got {res_a:?}"
        );
        let res_b = fut_b.await.unwrap();
        assert_eq!(res_b.unwrap(), 2);

        let mut dropped_ids = vec![
            dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ];
        dropped_ids.sort_unstable();
        assert_eq!(dropped_ids, vec![1, 2]);
        assert_eq!(ran_a.load(Ordering::SeqCst), 0);
        assert_eq!(ran_b.load(Ordering::SeqCst), 1);
        assert_eq!(permits.available_permits(), 2);
        {
            let q = pool.shared.queue.lock();
            assert_eq!(q.live_workers, 1);
            assert!(q.permitted.is_empty());
            assert_eq!(pool.shared.permitted_queued.load(Ordering::SeqCst), 0);
        }
        drop(pool);
    });
}

#[test]
fn cold_start_failure_without_followup_shuts_down_cleanly() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // 1. Local queue with no follow-up tasks.
    {
        let pool = ComputePool::new(2);
        *pool.spawn_hook.lock() = Some(Arc::new(|_| {
            Some(Err(std::io::Error::other("always fail")))
        }));
        let permits = Arc::new(Semaphore::new(1));
        let mut p = Some(Arc::clone(&permits).try_acquire_owned().unwrap());
        let ran = Arc::new(AtomicUsize::new(0));
        let ran_c = Arc::clone(&ran);
        let err = pool
            .push_local(Box::new(move || {
                drop(p.take());
                ran_c.fetch_add(1, Ordering::SeqCst);
                LocalStep::Finished
            }))
            .expect_err("spawn must fail");
        assert_eq!(err.0, PushErrorKind::WorkerSpawnFailed);
        drop(err.1);
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert_eq!(permits.available_permits(), 1);
        {
            let q = pool.shared.queue.lock();
            assert_eq!(q.live_workers, 0);
            assert!(q.local.is_empty());
            assert_eq!(pool.shared.local_queued.load(Ordering::SeqCst), 0);
        }
        drop(pool);
    }

    // 2. Permitted queue with no follow-up tasks.
    rt.block_on(async {
        let pool = ComputePool::new(2);
        *pool.spawn_hook.lock() = Some(Arc::new(|_| {
            Some(Err(std::io::Error::other("always fail")))
        }));
        let permits = Arc::new(Semaphore::new(1));
        let p = Arc::clone(&permits).try_acquire_owned().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let ran_c = Arc::clone(&ran);
        let res = pool
            .run_permitted(move || {
                let _p = p;
                ran_c.fetch_add(1, Ordering::SeqCst);
            })
            .await;
        assert!(matches!(res, Err(Error::Full(_))));
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert_eq!(permits.available_permits(), 1);
        {
            let q = pool.shared.queue.lock();
            assert_eq!(q.live_workers, 0);
            assert!(q.permitted.is_empty());
            assert_eq!(pool.shared.permitted_queued.load(Ordering::SeqCst), 0);
        }
        drop(pool);
    });
}

#[test]
fn worker_spawn_failures_never_cause_live_workers_to_share_pause_slots() {
    // `max_threads = 2`: Worker 1 succeeds, Worker 2 fails to spawn (returning
    // its reserved Pause slot), and Worker 3 succeeds. Workers 1 and 3 must own
    // distinct `Pause` instances so clearing one never clears the other.
    let pool = Arc::new(ComputePool::new(2));
    *pool.spawn_hook.lock() = Some(Arc::new(|id| {
        if id == 2 {
            Some(Err(std::io::Error::other("simulated worker 2 failure")))
        } else {
            None
        }
    }));

    let (w1_entered_tx, w1_entered_rx) = mpsc::channel();
    let (w1_release_tx, w1_release_rx) = mpsc::channel();
    let (w1_pause_tx, w1_pause_rx) = mpsc::channel();

    // Task 1 starts Worker 1 (slot 0) and holds it busy.
    assert!(
        pool.push_permitted(Box::new(move || {
            let pause = current_worker_pause().expect("worker 1 must have a Pause token");
            let _ = w1_pause_tx.send(pause);
            let _ = w1_entered_tx.send(());
            let _ = w1_release_rx.recv();
        }))
        .is_ok()
    );
    w1_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker 1 running");

    // Task 2 triggers extra-worker spawn id=2, which fails and returns slot 1.
    let (t2_tx, t2_rx) = mpsc::channel();
    assert!(
        pool.push_permitted(Box::new(move || {
            let _ = t2_tx.send(());
        }))
        .is_ok()
    );
    // Task 3 triggers extra-worker spawn id=3, which succeeds and claims slot 1.
    let (w3_entered_tx, w3_entered_rx) = mpsc::channel();
    let (w3_release_tx, w3_release_rx) = mpsc::channel();
    let (w3_pause_tx, w3_pause_rx) = mpsc::channel();
    assert!(
        pool.push_permitted(Box::new(move || {
            let pause = current_worker_pause().expect("worker 3 must have a Pause token");
            let _ = w3_pause_tx.send(pause);
            let _ = w3_entered_tx.send(());
            let _ = w3_release_rx.recv();
        }))
        .is_ok()
    );

    // Task 2 runs on Worker 3 first, then Task 3 enters Worker 3 (while Worker 1 is still parked).
    t2_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("task 2 executed on worker 3");
    w3_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker 3 running concurrently with worker 1");

    let w1_pause = w1_pause_rx.recv().unwrap();
    let mut w3_pause = w3_pause_rx.recv().unwrap();

    // Interrupt every pool pause slot (simulating `PauseScope::BlockScripts`).
    for pause in pool.worker_pauses().iter() {
        pause.interrupt();
    }
    assert!(w1_pause.has_interrupted());
    assert!(w3_pause.has_interrupted());

    // Worker 3 calling `pause.free()` (as in `try_verify_rtx_sync`) must NOT clear Worker 1!
    w3_pause.free();
    assert!(!w3_pause.has_interrupted());
    assert!(
        w1_pause.has_interrupted(),
        "worker 3 freeing its Pause must never clear worker 1's Pause"
    );

    let _ = w1_release_tx.send(());
    let _ = w3_release_tx.send(());
    {
        let q = pool.shared.queue.lock();
        assert_eq!(q.live_workers, 2);
        assert!(q.free_pause_slots.is_empty());
    }
    drop(pool);
}
