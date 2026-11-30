use super::RemoteTx;
use ckb_chain_spec::consensus::MAX_BLOCK_INTERVAL;
use ckb_logger::trace;
use ckb_types::{
    core::TransactionView,
    packed::{Byte32, OutPoint, ProposalShortId},
};
use multi_index_map::MultiIndexMap;

/// 100 max block interval
pub(crate) const ORPHAN_TX_EXPIRE_TIME: u64 = 100 * MAX_BLOCK_INTERVAL;
pub(crate) const DEFAULT_MAX_ORPHAN_TRANSACTIONS: usize = 100;

#[derive(MultiIndexMap)]
pub(crate) struct Entry {
    #[multi_index(hashed_unique)]
    id: ProposalShortId,
    // None means the dependency arrived and the transaction is waiting for a queue slot.
    #[multi_index(hashed_non_unique)]
    pub(crate) missing: Option<OutPoint>,
    pub(crate) tx: TransactionView,
    pub(crate) remote: RemoteTx,
    expires_at: u64,
}

#[derive(Default)]
pub(crate) struct OrphanPool {
    entries: MultiIndexEntryMap,
}

impl OrphanPool {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&self, id: &ProposalShortId) -> Option<&Entry> {
        self.entries.get_by_id(id)
    }

    pub fn get_by_tx_hash(&self, hash: &Byte32) -> Option<&Entry> {
        self.get(&ProposalShortId::from_tx_hash(hash))
            .filter(|entry| entry.tx.hash() == *hash)
    }

    pub fn remove_orphan_tx(&mut self, id: &ProposalShortId) -> Option<Entry> {
        self.entries.remove_by_id(id)
    }

    pub fn remove_orphan_tx_by_hash(&mut self, hash: &Byte32) -> Option<Entry> {
        let id = self.get_by_tx_hash(hash)?.id.clone();
        self.remove_orphan_tx(&id)
    }

    pub fn add_orphan_tx(
        &mut self,
        tx: TransactionView,
        remote: RemoteTx,
        missing: OutPoint,
    ) -> Vec<Byte32> {
        let id = tx.proposal_short_id();
        if self.get(&id).is_some() {
            return Vec::new();
        }
        let now = ckb_systemtime::unix_time().as_secs();
        self.entries.insert(Entry {
            id,
            tx,
            remote,
            missing: Some(missing),
            expires_at: now.saturating_add(ORPHAN_TX_EXPIRE_TIME),
        });

        let mut evict: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(_, entry)| entry.id.clone())
            .collect();
        if evict.is_empty() && self.len() > DEFAULT_MAX_ORPHAN_TRANSACTIONS {
            evict.extend(
                self.entries
                    .iter_by_id()
                    .next()
                    .map(|entry| entry.id.clone()),
            );
        }
        if !evict.is_empty() {
            trace!("Evicted {} orphan transactions", evict.len());
        }
        evict
            .into_iter()
            .filter_map(|id| self.remove_orphan_tx(&id).map(|entry| entry.tx.hash()))
            .collect()
    }

    pub fn dependents(&self, parent: &TransactionView) -> Vec<(ProposalShortId, OutPoint)> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        parent
            .output_pts_iter()
            .flat_map(|out_point| {
                self.entries
                    .get_by_missing(&Some(out_point.clone()))
                    .into_iter()
                    .map(move |entry| (entry.id.clone(), out_point.clone()))
            })
            .collect()
    }

    pub fn waiting_on(&self, missing: Option<OutPoint>) -> Vec<ProposalShortId> {
        self.entries
            .get_by_missing(&missing)
            .into_iter()
            .map(|entry| entry.id.clone())
            .collect()
    }

    pub fn remove_ready(&mut self, from: Option<ckb_network::PeerIndex>) -> Vec<Byte32> {
        let ids: Vec<_> = self
            .entries
            .get_by_missing(&None)
            .into_iter()
            .filter(|entry| from.is_none_or(|peer| peer == entry.remote.peer))
            .map(|entry| entry.id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| self.remove_orphan_tx(&id).map(|entry| entry.tx.hash()))
            .collect()
    }

    pub fn remove_by_peer(&mut self, peer: ckb_network::PeerIndex) -> Vec<Byte32> {
        let ids: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.remote.peer == peer)
            .map(|(_, entry)| entry.id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| self.remove_orphan_tx(&id).map(|entry| entry.tx.hash()))
            .collect()
    }

    pub fn mark_ready(&mut self, id: &ProposalShortId) {
        self.entries.modify_by_id(id, |entry| entry.missing = None);
    }
}
