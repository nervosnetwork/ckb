//! Pure `core::store` test inspection helpers (no `policy`, `runtime`, or `service` coupling).

use super::*;

impl WakePageSnapshot {
    pub(crate) fn key(&self) -> OutPointKey {
        self.key
    }

    pub(crate) fn pass(&self) -> u64 {
        self.pass
    }

    pub(crate) fn hashes(&self) -> Vec<[u8; 32]> {
        self.entries
            .iter()
            .map(|entry| entry.hash_bytes())
            .collect()
    }
}

impl Store {
    pub(crate) fn new(snapshot: Arc<Snapshot>, config: &TxPoolConfig) -> Result<Arc<Self>, Error> {
        Self::with_runtime_workers(snapshot, config, None)
    }

    pub(crate) fn reorg_pending(&self) -> bool {
        self.reorg.pending.load(Ordering::SeqCst) > 0
    }

    pub(crate) fn reorg_parked(&self) -> usize {
        self.reorg.parked.load(Ordering::SeqCst)
    }

    pub(crate) fn state_write(
        &self,
    ) -> ckb_util::parking_lot::RwLockWriteGuard<'_, AuthorityState> {
        self.state.write()
    }

    pub(crate) fn record_budget_cooldown(&self, tx_hash: [u8; 32], witness_hash: [u8; 32]) {
        if let Some(deadline) = Instant::now().checked_add(BUDGET_COOLDOWN_TTL) {
            self.budget_cooldown
                .record((tx_hash, witness_hash), deadline);
        }
    }

    pub(crate) fn is_budget_cooled_down(
        &self,
        tx_hash: [u8; 32],
        witness_hash: [u8; 32],
        now: Instant,
    ) -> bool {
        self.budget_cooldown
            .is_active(&(tx_hash, witness_hash), now)
    }

    pub(crate) fn point(&self, hash: &Byte32) -> (Arc<Snapshot>, Option<Arc<Entry>>) {
        let state = self.state.read();
        (
            Arc::clone(&state.snapshot),
            state.owners.get(&hash_key(hash)).cloned(),
        )
    }

    pub(crate) fn owner_usage(&self) -> crate::core::limits::OwnerUsage {
        self.state.read().usage.to_owner_usage()
    }

    pub(crate) fn accepted_usage(&self) -> crate::core::entry::Amount {
        self.state.read().usage.accepted
    }

    pub(crate) fn peer_banned(&self, peer: PeerIndex) -> bool {
        self.state.read().is_peer_banned(peer, Instant::now())
    }

    pub(crate) fn set_arrival_for_test(&self, value: u64) {
        self.arrival.store(value, Ordering::SeqCst);
    }

    pub(crate) fn queues_for_test(&self) -> &Queues {
        &self.queues
    }

    pub(crate) fn spender(
        &self,
        point: &OutPoint,
        premises: &mut Premises,
    ) -> Result<Option<Byte32>, Error> {
        let key = OutPointKey::from_out_point(point);
        let spender = self.state.read().spenders.get(&key).copied();
        premises.observe_spender_key(key, spender)?;
        Ok(spender.map(Byte32::new))
    }
}
