//! Active off-lock job slot reservations (`ActiveBudget` and `ActivePermit`).

use super::Limits;
use crate::authority::{
    model::{Error, FullReason, Source},
    service::CapacitySignal,
};
use ckb_network::PeerIndex;
use ckb_util::parking_lot::Mutex;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Notify;

// Every active permit reserves the same immutable per_job envelope. Counts
// therefore bound items, bytes and edges together; owner quotas live in AuthorityState.
#[derive(Default)]
struct Active {
    total: usize,
    remote: usize,
    peers: BTreeMap<PeerIndex, usize>,
}

impl Active {
    fn next_total(&self, limits: &Limits) -> Result<usize, Error> {
        self.total
            .checked_add(1)
            .filter(|total| *total <= limits.concurrency.active_jobs)
            .ok_or(Error::Full(FullReason::Active))
    }

    fn reserve(&mut self, peer: Option<PeerIndex>, limits: &Limits) -> Result<(), Error> {
        let total = self.next_total(limits)?;
        if let Some(peer) = peer {
            let remote = self
                .remote
                .checked_add(1)
                .filter(|remote| *remote <= limits.concurrency.remote_active_jobs)
                .ok_or(Error::Full(FullReason::Other("remote active work")))?;
            let count = self
                .peers
                .get(&peer)
                .copied()
                .unwrap_or(0)
                .checked_add(1)
                .filter(|count| *count <= limits.peer_active_jobs)
                .ok_or(Error::Full(FullReason::Other("peer active work")))?;
            self.peers.insert(peer, count);
            self.remote = remote;
        }
        self.total = total;
        Ok(())
    }

    fn release(&mut self, peer: Option<PeerIndex>) -> Option<()> {
        let total = self.total.checked_sub(1)?;
        if let Some(peer) = peer {
            let remote = self.remote.checked_sub(1)?;
            let count = self.peers.get(&peer)?.checked_sub(1)?;
            if count == 0 {
                self.peers.remove(&peer);
            } else {
                self.peers.insert(peer, count);
            }
            self.remote = remote;
        }
        self.total = total;
        Some(())
    }
}

/// One non-Clone activity envelope, held through computation and settlement.
/// Its original peer identity stays fixed even if the owner is superseded.
pub(in crate::authority) struct ActivePermit {
    budget: Arc<ActiveBudget>,
    peer: Option<PeerIndex>,
}

impl Drop for ActivePermit {
    fn drop(&mut self) {
        if self.budget.active.lock().release(self.peer).is_none() {
            self.budget.faulted.store(true, Ordering::SeqCst);
        }
        self.budget.active_changed.notify_waiters();
        if let Some(signal) = self.budget.capacity_signal.get() {
            signal.notify();
        }
    }
}

pub(in crate::authority) struct ActiveBudget {
    pub(in crate::authority) limits: Limits,
    active: Mutex<Active>,
    faulted: Arc<AtomicBool>,
    pub(in crate::authority) active_changed: Notify,
    capacity_signal: OnceLock<CapacitySignal>,
}

impl ActiveBudget {
    pub(in crate::authority) fn new(limits: Limits, faulted: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            limits,
            active: Mutex::new(Active::default()),
            faulted,
            active_changed: Notify::new(),
            capacity_signal: OnceLock::new(),
        })
    }

    pub(in crate::authority) fn attach_capacity_signal(&self, signal: CapacitySignal) {
        let _ = self.capacity_signal.set(signal);
    }

    pub(in crate::authority) fn faulted(&self) -> bool {
        self.faulted.load(Ordering::SeqCst)
    }

    pub(in crate::authority) fn active_total(&self) -> usize {
        self.active.lock().total
    }

    /// Reserve both resources or neither. The CPU probe must be nonblocking.
    /// Refunding a partial reservation would wake this same waiting worker.
    pub(in crate::authority) fn try_local_with<T>(
        self: &Arc<Self>,
        try_cpu: impl FnOnce() -> Option<T>,
    ) -> Result<(T, ActivePermit), Error> {
        if self.faulted() {
            return Err(Error::Fault("quota counter"));
        }
        let mut active = self.active.lock();
        let total = active.next_total(&self.limits)?;
        let cpu = try_cpu().ok_or(Error::Full(FullReason::Active))?;
        active.total = total;
        Ok((
            cpu,
            ActivePermit {
                budget: Arc::clone(self),
                peer: None,
            },
        ))
    }

    pub(in crate::authority) fn active(
        self: &Arc<Self>,
        source: Source,
    ) -> Result<ActivePermit, Error> {
        if self.faulted() {
            return Err(Error::Fault("quota counter"));
        }
        let peer = source.compute_peer();
        self.active.lock().reserve(peer, &self.limits)?;
        Ok(ActivePermit {
            budget: Arc::clone(self),
            peer,
        })
    }

    #[cfg(test)]
    pub(in crate::authority) fn active_is_empty_for_test(&self) -> bool {
        let active = self.active.lock();
        active.total == 0 && active.remote == 0 && active.peers.is_empty()
    }
}
