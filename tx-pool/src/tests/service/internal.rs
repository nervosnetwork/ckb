//! Cross-crate `feature = "internal"` and test-only service hooks isolated
//! outside production source files.

use crate::TxPoolNetwork;
use crate::service::{RequestGate, TxPoolServiceBuilder};
use std::sync::atomic::Ordering;

#[cfg(feature = "internal")]
use crate::{
    PlugTarget,
    component::entry::TxEntry,
    service::{
        AdmissionLane, TxPoolController,
        controller::{reject_callback_mutation, upgrade_pool},
    },
};
#[cfg(feature = "internal")]
use ckb_error::AnyError;

impl RequestGate {
    pub(crate) fn inflight(&self) -> usize {
        self.inflight.load(Ordering::SeqCst)
    }
}

impl TxPoolServiceBuilder {
    pub(crate) fn start_with_handle<N: TxPoolNetwork>(
        self,
        network: N,
    ) -> tokio::task::JoinHandle<()> {
        self.start_inner(network)
    }
}

#[cfg(feature = "internal")]
impl TxPoolController {
    /// Plug tx-pool entry to tx-pool, skip verification. only for test
    pub fn plug_entry(&self, entries: Vec<TxEntry>, target: PlugTarget) -> Result<(), AnyError> {
        reject_callback_mutation("plug_entry")?;
        self.run_blocking_async(AdmissionLane::Ordinary, false, move |pool| async move {
            pool.plug(entries, target).await
        })
    }

    /// Package txs with specified bytes_limit. for test
    pub fn package_txs(&self, bytes_limit: Option<u64>) -> Result<Vec<TxEntry>, AnyError> {
        let callback = crate::callback::in_callback();
        self.run_blocking_async(
            AdmissionLane::for_ordinary(callback),
            callback,
            move |pool| async move { pool.package_transactions(bytes_limit).await },
        )
    }

    /// Install or clear a verification observer hook for cross-crate ordering tests.
    pub fn set_verify_observer(
        &self,
        hook: Option<crate::authority::service::VerifyObserverHook>,
    ) -> Result<(), AnyError> {
        let pool = upgrade_pool(&self.pool)?;
        pool.set_verify_observer(hook);
        Ok(())
    }

    /// Observe current in-flight ordinary requests admitted through `RequestGate`.
    pub fn inflight_requests(&self) -> usize {
        self.gate.inflight()
    }
}
