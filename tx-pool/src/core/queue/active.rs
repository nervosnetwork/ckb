//! Active off-lock job slot reservations (`ActiveBudget` and `ActivePermit`).

use crate::{
    core::{
        entry::{Error, FullReason, Source},
        limits::Limits,
    },
    util::CapacityWake,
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
pub(in crate::core) struct Active {
    pub(in crate::core) total: usize,
    pub(in crate::core) remote: usize,
    pub(in crate::core) peers: BTreeMap<PeerIndex, usize>,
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
pub(crate) struct ActivePermit {
    budget: Arc<ActiveBudget>,
    peer: Option<PeerIndex>,
}

impl Drop for ActivePermit {
    fn drop(&mut self) {
        if self.budget.active.lock().release(self.peer).is_none() {
            self.budget.faulted.store(true, Ordering::SeqCst);
        }
        self.budget.active_changed.notify_waiters();
        if let Some(wake) = self.budget.capacity_wake.get() {
            wake();
        }
    }
}

pub(crate) struct ActiveBudget {
    pub(crate) limits: Limits,
    pub(in crate::core) active: Mutex<Active>,
    faulted: Arc<AtomicBool>,
    pub(crate) active_changed: Notify,
    capacity_wake: OnceLock<CapacityWake>,
}

impl ActiveBudget {
    pub(in crate::core) fn new(limits: Limits, faulted: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            limits,
            active: Mutex::new(Active::default()),
            faulted,
            active_changed: Notify::new(),
            capacity_wake: OnceLock::new(),
        })
    }

    pub(crate) fn attach_capacity_wake(&self, wake: CapacityWake) -> Result<(), Error> {
        self.capacity_wake
            .set(wake)
            .map_err(|_| Error::Fault("capacity signal already attached"))
    }

    pub(crate) fn faulted(&self) -> bool {
        self.faulted.load(Ordering::SeqCst)
    }

    pub(crate) fn active_total(&self) -> usize {
        self.active.lock().total
    }

    /// Reserve both resources or neither. The CPU probe must be nonblocking.
    /// Refunding a partial reservation would wake this same waiting worker.
    pub(crate) fn try_local_with<T>(
        self: &Arc<Self>,
        try_cpu: impl FnOnce() -> Option<T>,
    ) -> Result<(T, ActivePermit), Error> {
        if self.faulted() {
            return Err(Error::Fault("quota counter"));
        }
        let mut active = self.active.lock();
        let total = active.next_total(&self.limits)?;
        let cpu = try_cpu().ok_or(Error::Full("active computation".into()))?;
        active.total = total;
        Ok((
            cpu,
            ActivePermit {
                budget: Arc::clone(self),
                peer: None,
            },
        ))
    }

    pub(crate) fn active(self: &Arc<Self>, source: Source) -> Result<ActivePermit, Error> {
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
}
