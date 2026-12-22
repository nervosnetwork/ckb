use super::*;
use std::sync::mpsc;
use tokio::sync::Semaphore;

impl ComputePool {
    pub(crate) fn capacity_epoch(&self) -> u64 {
        self.shared.capacity_epoch.load(Ordering::SeqCst)
    }

    pub(crate) fn set_spawn_hook(&self, hook: Option<SpawnHook>) {
        *self.spawn_hook.lock() = hook;
    }
}

impl VerificationControl {
    pub(crate) fn suspend(&self) -> Result<(), watch::error::SendError<ChunkCommand>> {
        self.set_paused(PauseScope::External, true)
    }

    pub(crate) fn resume(&self) -> Result<(), watch::error::SendError<ChunkCommand>> {
        self.set_paused(PauseScope::External, false)
    }
}

impl ComputePermit {
    pub(crate) fn run<T>(&self, operation: impl FnOnce() -> T) -> T {
        crate::util::block_offload(operation)
    }

    /// Canonical-verifier unit fixtures have no Pool, but still own CPU capacity.
    pub(crate) fn for_test() -> Self {
        Self::new(
            Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
            ComputePool::new(1).signal(),
        )
    }
}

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
) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let attempts = AtomicUsize::new(0);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    *pool.spawn_hook.lock() = Some(Arc::new(move |_id| {
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().recv_timeout(Duration::from_secs(10));
            Some(Err(std::io::Error::other(message)))
        } else {
            None
        }
    }));
    (entered_rx, release_tx)
}

#[test]
fn cold_start_failure_preserves_caller_identity_permits_and_recovers_on_both_queues() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()
        .unwrap();

    // 1. Local queue: concurrent B waits for A's failed spawn, recovers, and A's exact task returns untouched.
    {
        let pool = Arc::new(ComputePool::new(1));
        let permits = Arc::new(Semaphore::new(2));
        let (entered_rx, release_tx) = install_fail_first_spawn_hook(&pool, "local spawn fail");
        let (ran_a, ran_b) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (dropped_tx, dropped_rx) = mpsc::channel();
        let (reply_a_tx, reply_a_rx) = mpsc::channel();
        let (reply_b_tx, reply_b_rx) = mpsc::channel();
        let make = |id,
                    ran: Arc<AtomicUsize>,
                    permit,
                    reply_tx: mpsc::Sender<(usize, String)>|
         -> LocalTask {
            let mut state = Some((
                permit,
                reply_tx,
                DropWitness {
                    id,
                    dropped: dropped_tx.clone(),
                },
            ));
            Box::new(move || {
                if let Some((permit, reply_tx, witness)) = state.take() {
                    ran.fetch_add(1, Ordering::SeqCst);
                    let _ =
                        reply_tx.send((id, std::thread::current().name().unwrap_or("").to_owned()));
                    drop((permit, witness));
                }
                LocalStep::Finished
            })
        };
        let p1 = Arc::clone(&permits).try_acquire_owned().unwrap();
        let p2 = Arc::clone(&permits).try_acquire_owned().unwrap();
        let (pool_a, pool_b) = (Arc::clone(&pool), Arc::clone(&pool));
        let task_a = make(1, Arc::clone(&ran_a), p1, reply_a_tx);
        let thread_a = std::thread::spawn(move || pool_a.push_local(task_a));
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let (b_started_tx, b_started_rx) = mpsc::channel();
        let (b_ack_tx, b_ack_rx) = mpsc::channel();
        let task_b = make(2, Arc::clone(&ran_b), p2, reply_b_tx);
        let thread_b = std::thread::spawn(move || {
            let _ = b_started_tx.send(());
            let res = pool_b.push_local(task_b);
            let _ = b_ack_tx.send(res.is_ok());
            res
        });
        b_started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(b_ack_rx.recv_timeout(Duration::from_millis(50)).is_err());

        release_tx.send(()).unwrap();
        let (kind, returned_a) = thread_a.join().unwrap().expect_err("caller A fails");
        assert_eq!(kind, PushErrorKind::WorkerSpawnFailed);
        assert!(b_ack_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(thread_b.join().unwrap().is_ok());
        let (ran_id, worker_name) = reply_b_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ran_id, 2);
        assert!(worker_name.starts_with("TxPoolCpu-"));
        assert_eq!(dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
        assert_eq!(
            (ran_a.load(Ordering::SeqCst), ran_b.load(Ordering::SeqCst)),
            (0, 1)
        );
        assert_eq!(permits.available_permits(), 1);
        assert!(reply_a_rx.try_recv().is_err());

        drop(returned_a);
        assert_eq!(dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        assert_eq!(reply_a_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_eq!(permits.available_permits(), 2);
        let q = pool.shared.queue.lock();
        assert_eq!((q.live_workers, q.local.len()), (1, 0));
    }

    // 2. Permitted queue: concurrent B waits, recovers after A fails, and permits/witnesses drop cleanly.
    rt.block_on(async {
        let pool = Arc::new(ComputePool::new(1));
        let permits = Arc::new(Semaphore::new(2));
        let (entered_rx, release_tx) = install_fail_first_spawn_hook(&pool, "permitted spawn fail");
        let (ran_a, ran_b) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (dropped_tx, dropped_rx) = mpsc::channel();
        let (p1, p2) = (
            Arc::clone(&permits).try_acquire_owned().unwrap(),
            Arc::clone(&permits).try_acquire_owned().unwrap(),
        );
        let (pool_a, ran_a_c, w_a) = (
            Arc::clone(&pool),
            Arc::clone(&ran_a),
            DropWitness {
                id: 1,
                dropped: dropped_tx.clone(),
            },
        );
        let fut_a = tokio::spawn(async move {
            let _p = p1;
            pool_a
                .run_permitted(move || {
                    let _w = w_a;
                    ran_a_c.fetch_add(1, Ordering::SeqCst);
                    1usize
                })
                .await
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let (b_started_tx, b_started_rx) = mpsc::channel();
        let (pool_b, ran_b_c, w_b) = (
            Arc::clone(&pool),
            Arc::clone(&ran_b),
            DropWitness {
                id: 2,
                dropped: dropped_tx,
            },
        );
        let fut_b = tokio::spawn(async move {
            let _ = b_started_tx.send(());
            let _p = p2;
            pool_b
                .run_permitted(move || {
                    let _w = w_b;
                    ran_b_c.fetch_add(1, Ordering::SeqCst);
                    2usize
                })
                .await
        });
        b_started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!fut_b.is_finished());

        release_tx.send(()).unwrap();
        assert_eq!(fut_a.await.unwrap(), Err(ComputeError::WorkerSpawnFailed));
        assert_eq!(fut_b.await.unwrap().unwrap(), 2);
        let mut dropped = [
            dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ];
        dropped.sort_unstable();
        assert_eq!(dropped, [1, 2]);
        assert_eq!(
            (
                ran_a.load(Ordering::SeqCst),
                ran_b.load(Ordering::SeqCst),
                permits.available_permits()
            ),
            (0, 1, 2)
        );
        let q = pool.shared.queue.lock();
        assert_eq!((q.live_workers, q.permitted.len()), (1, 0));
    });

    // 3. No follow-up tasks on either queue shuts down with zero live workers or leaked permits.
    for is_permitted in [false, true] {
        let pool = ComputePool::new(2);
        *pool.spawn_hook.lock() = Some(Arc::new(|_| {
            Some(Err(std::io::Error::other("always fail")))
        }));
        let permits = Arc::new(Semaphore::new(1));
        let p = Arc::clone(&permits).try_acquire_owned().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let ran_c = Arc::clone(&ran);
        if is_permitted {
            let res = rt.block_on(pool.run_permitted(move || {
                let _p = p;
                ran_c.fetch_add(1, Ordering::SeqCst);
            }));
            assert_eq!(res, Err(ComputeError::WorkerSpawnFailed));
        } else {
            let mut p = Some(p);
            let err = pool
                .push_local(Box::new(move || {
                    drop(p.take());
                    ran_c.fetch_add(1, Ordering::SeqCst);
                    LocalStep::Finished
                }))
                .expect_err("spawn must fail");
            assert_eq!(err.0, PushErrorKind::WorkerSpawnFailed);
            drop(err.1);
        }
        assert_eq!(
            (ran.load(Ordering::SeqCst), permits.available_permits()),
            (0, 1)
        );
        let q = pool.shared.queue.lock();
        assert_eq!(
            (q.live_workers, q.local.len(), q.permitted.len()),
            (0, 0, 0)
        );
    }
}

#[test]
fn worker_spawn_failures_never_cause_live_workers_to_share_pause_slots() {
    let pool = Arc::new(ComputePool::new(2));
    *pool.spawn_hook.lock() = Some(Arc::new(|id| {
        (id == 2).then(|| Err(std::io::Error::other("simulated worker 2 failure")))
    }));

    let park_worker = || {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (pause_tx, pause_rx) = mpsc::channel();
        assert!(
            pool.push_permitted(Box::new(move || {
                let _ = pause_tx.send(current_worker_pause().expect("worker pause token"));
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }))
            .is_ok()
        );
        (entered_rx, release_tx, pause_rx)
    };

    let (w1_entered, w1_release, w1_pause_rx) = park_worker();
    w1_entered.recv_timeout(Duration::from_secs(5)).unwrap();

    // Task 2 triggers spawn id=2 (fails, returning slot 1); Task 3 triggers spawn id=3 (claims slot 1).
    let (t2_tx, t2_rx) = mpsc::channel();
    assert!(
        pool.push_permitted(Box::new(move || {
            let _ = t2_tx.send(());
        }))
        .is_ok()
    );
    let (w3_entered, w3_release, w3_pause_rx) = park_worker();

    t2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    w3_entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let w1_pause = w1_pause_rx.recv().unwrap();
    let mut w3_pause = w3_pause_rx.recv().unwrap();

    for pause in pool.worker_pauses().iter() {
        pause.interrupt();
    }
    assert!(w1_pause.has_interrupted() && w3_pause.has_interrupted());
    w3_pause.free();
    assert!(!w3_pause.has_interrupted());
    assert!(
        w1_pause.has_interrupted(),
        "freeing worker 3 must not clear worker 1"
    );

    let _ = w1_release.send(());
    let _ = w3_release.send(());
    let q = pool.shared.queue.lock();
    assert_eq!(q.live_workers, 2);
    assert!(q.free_pause_slots.is_empty());
}

#[test]
fn capacity_waiter_ignores_local_enqueues_and_wakes_on_permitted_or_capacity_signal() {
    let pool = Arc::new(ComputePool::new(1));
    let allow = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicUsize::new(0));
    let (parked_tx, parked_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    let allow_c = Arc::clone(&allow);
    let attempts_c = Arc::clone(&attempts);
    assert!(
        pool.push_local(Box::new(move || {
            let n = attempts_c.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                let _ = parked_tx.send(());
            }
            if allow_c.load(Ordering::SeqCst) {
                let _ = done_tx.send(n);
                LocalStep::Finished
            } else {
                LocalStep::RetryOnCapacity
            }
        }))
        .is_ok()
    );
    parked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Wait until the single worker is parked in `wait_for_capacity`.
    let deadline = Instant::now() + Duration::from_secs(5);
    while pool.shared.queue.lock().capacity_idle == 0 {
        assert!(
            Instant::now() < deadline,
            "worker failed to park on capacity"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // Ordinary local enqueues bump `activity_epoch` but MUST NOT wake or spin
    // the capacity-parked worker.
    let (extra_done_tx, extra_done_rx) = mpsc::channel();
    for i in 0..8usize {
        let tx = extra_done_tx.clone();
        assert!(
            pool.push_local(Box::new(move || {
                let _ = tx.send(i);
                LocalStep::Finished
            }))
            .is_ok()
        );
    }
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(pool.shared.queue.lock().capacity_idle, 1);

    // Permitted work wakes the capacity-parked worker immediately without
    // losing the queued local work; the local task then retries once and
    // re-parks until capacity is actually released.
    let (perm_tx, perm_rx) = mpsc::channel();
    assert!(
        pool.push_permitted(Box::new(move || {
            let _ = perm_tx.send(());
        }))
        .is_ok()
    );
    perm_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while pool.shared.queue.lock().capacity_idle == 0 {
        assert!(
            Instant::now() < deadline,
            "worker failed to re-park on capacity after permitted work"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    // Release capacity and verify the blocked local task wakes specifically
    // from `notify_capacity()` (3rd attempt), followed by all 8 queued tasks.
    allow.store(true, Ordering::SeqCst);
    pool.notify_capacity();
    let final_attempts = done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(final_attempts, 3);
    let mut drained = Vec::new();
    for _ in 0..8 {
        drained.push(extra_done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    }
    assert_eq!(drained, (0..8).collect::<Vec<_>>());
}
