pub mod entry;
pub mod tx_selector;

pub(crate) mod edges;
pub(crate) mod links;
pub(crate) mod orphan;
pub(crate) mod pool_map;
pub(crate) mod recent_reject;
pub(crate) mod sort_key;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod verify_queue;

pub use self::entry::TxEntry;

use ckb_network::PeerIndex;
use ckb_types::core::Cycle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RemoteTx {
    pub(crate) peer: PeerIndex,
    // Only RelayTransactions carries a cycle declaration.
    pub(crate) declared_cycles: Option<Cycle>,
}

impl RemoteTx {
    pub(crate) fn relay(peer: PeerIndex, cycles: Cycle) -> Self {
        Self {
            peer,
            declared_cycles: Some(cycles),
        }
    }
}
