//! Layer 3 async `runtime::pool::Pool` test harnesses, deterministic async
//! probes, and concurrency rendezvous helpers (zero `service::` dependency).

use super::{
    policy::{accept_live, bounded},
    store::{CommitPause, Gate, store, store_with_pipeline_limit},
    txs::{chain_snapshot, config, funded_parent, funded_tx, out},
};
use crate::{
    callback::Callbacks,
    core::{
        entry::{Entry, Error, Status},
        outbox::{RelaySink, TxVerificationResult},
        store::{Store, VerifyObserverHook},
    },
    error::Reject,
    runtime::{
        pool::{BackgroundHandles, Pool},
        publisher::Endpoints,
        relay::RelayDrain,
    },
    test_support::DummyTxPoolNetwork,
};
use ckb_app_config::TxPoolConfig;
use ckb_async_runtime::Handle;
use ckb_fee_estimator::FeeEstimator;
use ckb_network::PeerIndex;
use ckb_types::{core::TransactionView, packed::Byte32};
use ckb_util::Mutex;
use ckb_verification::cache::init_cache;
use std::{
    collections::HashSet,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::RwLock,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

pub(crate) async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("bounded event completion")
}

pub(crate) async fn wait_until(mut ready: impl FnMut() -> bool) {
    within(async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    within(tokio::task::spawn_blocking(f)).await.unwrap()
}

pub(crate) fn endpoints(sink: RelaySink, callbacks: Callbacks) -> Endpoints {
    Endpoints::new(
        Arc::new(DummyTxPoolNetwork),
        sink,
        Arc::new(callbacks),
        None,
        FeeEstimator::new_dummy(),
    )
}

pub(crate) fn pool_with_store(
    configuration: TxPoolConfig,
    store: Arc<Store>,
) -> (Arc<Pool>, RelaySink, RelayDrain, Handle) {
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (pool, sink, drain) = Pool::with_store(
        configuration,
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    (pool, sink, drain, handle)
}

pub(crate) fn pool_with_config(
    configuration: TxPoolConfig,
) -> (Arc<Pool>, RelaySink, RelayDrain, Handle) {
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 64_000_000);
    pool_with_store(configuration, store)
}

pub(crate) fn pool_fixture() -> (Arc<Pool>, RelaySink, RelayDrain, Handle) {
    pool_with_config(config())
}

pub(crate) fn pool_with_pipeline(
    configuration: TxPoolConfig,
    pipeline: usize,
) -> (Arc<Pool>, RelaySink, RelayDrain, Handle) {
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, pipeline);
    pool_with_store(configuration, store)
}

pub(crate) fn sync_pool_parts() -> (Arc<Pool>, RelaySink, RelayDrain) {
    Pool::with_store(
        config(),
        store(),
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap()
}

pub(crate) fn spawn_publisher(
    pool: &Pool,
    sink: RelaySink,
    callbacks: Callbacks,
) -> JoinHandle<Result<(), Error>> {
    tokio::spawn(
        Arc::clone(&pool.publisher).run(endpoints(sink, callbacks), CancellationToken::new()),
    )
}

pub(crate) type BgHandles = (JoinSet<Result<(), Error>>, JoinHandle<Result<(), Error>>);

pub(crate) fn start_bg(
    pool: &Arc<Pool>,
    handle: &Handle,
    sink: RelaySink,
    callbacks: Callbacks,
) -> BgHandles {
    let BackgroundHandles {
        workers, publisher, ..
    } = pool.start_background(
        handle,
        endpoints(sink, callbacks),
        &CancellationToken::new(),
    );
    (workers, publisher)
}

pub(crate) async fn shutdown_pool(
    pool: &Pool,
    mut tasks: JoinSet<Result<(), Error>>,
    publisher: JoinHandle<Result<(), Error>>,
) {
    pool.stop();
    within(async {
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }
    })
    .await;
    pool.close_outbox();
    within(publisher).await.unwrap().unwrap();
    assert!(pool.persistence_eligible());
}

pub(crate) async fn wait_active_settled(pool: &Pool, removed: Option<&Byte32>) {
    within(async {
        loop {
            let changed = pool.store.budget.active_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if removed.is_none_or(|h| pool.store.owner_of(h).is_none())
                && pool.store.budget.active_is_empty_for_test()
            {
                break;
            }
            assert!(!pool.is_faulted());
            changed.await;
        }
    })
    .await;
}

pub(crate) fn install_fail_first_spawn(pool: &Pool) -> std::sync::mpsc::Receiver<()> {
    let attempts = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = std::sync::mpsc::channel();
    pool.set_compute_spawn_hook(Some(Arc::new(move |_| {
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = tx.send(());
            Some(Err(std::io::Error::other(
                "injected first compute thread failure",
            )))
        } else {
            None
        }
    })));
    rx
}

/// Deterministic blocking callback gate: signals once entered and blocks until `release()`.
pub(crate) struct CallbackGate(Gate<()>);

impl CallbackGate {
    pub(crate) fn on_pending(callbacks: &mut Callbacks) -> Self {
        Self::on_pending_when(callbacks, |_| true)
    }

    pub(crate) fn on_pending_when(
        callbacks: &mut Callbacks,
        pred: impl Fn(&crate::component::entry::TxEntrySnapshot) -> bool + Send + Sync + 'static,
    ) -> Self {
        let (gate, arrive) = Gate::pair();
        callbacks.register_pending(Box::new(move |entry| {
            if pred(entry) {
                arrive(());
            }
        }));
        Self(gate)
    }

    pub(crate) fn on_reject(callbacks: &mut Callbacks) -> Self {
        let (gate, arrive) = Gate::pair();
        callbacks.register_reject(Box::new(move |_, _| arrive(())));
        Self(gate)
    }

    pub(crate) fn wait_entered(&self) {
        self.0.wait("callback gate entered");
    }

    pub(crate) fn release(&self) {
        self.0.release();
    }
}

impl CommitPause {
    pub(crate) fn first_on_pool(pool: &Pool) -> Self {
        Self::on_hit(&pool.store, 1)
    }
}

pub(crate) fn sync_pool(store: Arc<Store>) -> Arc<Pool> {
    Pool::with_store(
        config(),
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap()
    .0
}

/// Blocking rendezvous installed on a `verify_observer` / `preview_observer` hook.
pub(crate) struct ObserverRendezvous(Gate<Byte32>);

impl ObserverRendezvous {
    pub(crate) fn install(
        slot: &Mutex<Option<VerifyObserverHook>>,
        targets: impl IntoIterator<Item = Byte32>,
    ) -> Self {
        let targets: HashSet<Byte32> = targets.into_iter().collect();
        let (gate, arrive) = Gate::pair();
        *slot.lock() = Some(Arc::new(move |hash: &Byte32| {
            if targets.is_empty() || targets.contains(hash) {
                arrive(hash.clone());
            }
        }));
        Self(gate)
    }

    pub(crate) fn wait_count(&self, count: usize) -> Vec<Byte32> {
        (0..count)
            .map(|_| self.0.wait("observer rendezvous reached"))
            .collect()
    }

    pub(crate) fn release(&self) {
        self.0.release();
    }
}

pub(crate) fn arm_once_before_commit(
    pool: &Arc<Pool>,
    f: impl Fn(&Arc<Pool>) + Send + Sync + 'static,
) {
    let weak = Arc::downgrade(pool);
    *pool.store.before_commit.lock() = Some(Arc::new(move || {
        let p = weak.upgrade().unwrap();
        p.store.before_commit.lock().take();
        f(&p);
    }));
}

pub(crate) fn fund(pool: &Pool, nonce: u32) -> TransactionView {
    let parent = funded_parent(nonce, 20_000_000_000);
    accept_live(&pool.store, parent.clone(), 1, 1, Status::Pending);
    funded_tx(out(&parent.hash()), 19_999_999_000)
}

pub(crate) fn drain_relay(drain: &RelayDrain) -> Vec<TxVerificationResult> {
    std::iter::from_fn(|| drain.try_recv()).collect()
}

pub(crate) async fn drain_outbox(pool: &Pool, sink: RelaySink) {
    pool.close_outbox();
    within(
        Arc::clone(&pool.publisher)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    )
    .await
    .unwrap();
}

pub(crate) async fn observe(pool: &Pool, hash: &Byte32, check: impl Fn(&Entry) -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let changed = pool.store.changed.notified();
            let accepted = pool.store.template_changed.notified();
            let completed = pool.store.budget.active_changed.notified();
            tokio::pin!(changed, accepted, completed);
            changed.as_mut().enable();
            accepted.as_mut().enable();
            if pool.store.point(hash).1.as_deref().is_some_and(&check) {
                break;
            }
            assert!(!pool.is_faulted());
            tokio::select! { _ = changed => {}, _ = accepted => {}, _ = completed => {} }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out observing {hash:x}: owner={:?}, queued={}, active_empty={}, faulted={}",
            pool.store.point(hash).1.map(|e| e.source),
            pool.store.has_queued_work(),
            pool.store.budget.active_is_empty_for_test(),
            pool.is_faulted(),
        );
    });
}

pub(crate) async fn observe_absent(pool: &Pool, hash: &Byte32) {
    within(async {
        loop {
            let changed = pool.store.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if pool.store.point(hash).1.is_none() {
                break;
            }
            assert!(!pool.is_faulted());
            changed.await;
        }
    })
    .await;
}

impl Pool {
    pub(crate) async fn local_ok(
        &self,
        tx: TransactionView,
    ) -> ckb_types::core::tx_pool::EntryCompleted {
        within(self.submit_local(bounded(tx)))
            .await
            .unwrap()
            .unwrap()
    }

    pub(crate) async fn local_err(&self, tx: TransactionView) -> Reject {
        within(self.submit_local(bounded(tx)))
            .await
            .unwrap()
            .unwrap_err()
    }

    pub(crate) async fn preview_ok(
        &self,
        tx: TransactionView,
    ) -> ckb_types::core::tx_pool::EntryCompleted {
        within(self.test_accept(bounded(tx)))
            .await
            .unwrap()
            .unwrap()
    }

    pub(crate) async fn preview_err(&self, tx: TransactionView) -> Reject {
        within(self.test_accept(bounded(tx)))
            .await
            .unwrap()
            .unwrap_err()
    }

    pub(crate) async fn remote_ok(
        &self,
        tx: TransactionView,
        cycles: ckb_types::core::Cycle,
        peer: usize,
    ) {
        within(self.submit_remote(bounded(tx), cycles, PeerIndex::from(peer)))
            .await
            .unwrap();
    }

    pub(crate) async fn observe_accepted(&self, hash: &Byte32) {
        observe(self, hash, |entry| entry.accepted().is_some()).await;
    }
}
