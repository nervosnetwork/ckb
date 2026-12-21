//! On-disk pool snapshot capture, persistence write serialization, and startup replay.

use super::{
    super::{
        model::{Entry, Phase, Source},
        packing::Selection,
        store::Captured,
    },
    Error, Pool,
};
use crate::{
    persisted::{PersistenceSnapshot, PreparedReplay, write_snapshot},
    service::BoundedTransaction,
    util::block_offload,
};
use ckb_error::AnyError;
use ckb_snapshot::Snapshot;
use ckb_store::ChainStore;
use ckb_types::core::TransactionView;
use std::{collections::HashMap, sync::Arc};

impl Pool {
    pub(crate) fn current_snapshot(&self) -> Arc<Snapshot> {
        self.store.snapshot().1
    }

    pub(crate) async fn save(&self) -> Result<(), AnyError> {
        let save_guard = Arc::clone(&self.save_gate).lock_owned().await;
        if self.store.is_faulted() {
            return Err(Error::Fault("persistence generation").into());
        }
        let captured = block_offload(|| self.store.capture_all());
        if self.store.is_faulted() {
            return Err(Error::Fault("persistence generation").into());
        }
        let base = self.config.persisted_data.clone();
        let max_ancestors = self.config.max_ancestors_count;
        tokio::task::spawn_blocking(move || {
            let _save_guard = save_guard;
            let saved = persistence_snapshot(captured, max_ancestors)?;
            write_snapshot(&base, saved)
        })
        .await??;
        Ok(())
    }

    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Loaded and rejected counts partition the bounded input vector."
    )]
    pub(crate) async fn replay(
        &self,
        transactions: PreparedReplay,
    ) -> Result<(usize, usize), AnyError> {
        let mut loaded = 0;
        let mut rejected = 0;
        for transaction in transactions {
            if self.is_stopped() {
                break;
            }
            let transaction = match BoundedTransaction::try_new(transaction) {
                Ok(transaction) => transaction,
                Err(_) => {
                    rejected += 1;
                    continue;
                }
            };
            match self.submit_local(transaction).await? {
                Ok(_) => loaded += 1,
                Err(_) => rejected += 1,
            }
        }
        Ok((loaded, rejected))
    }
}

/// Both partitions come from one cut. Drop the owners and chain snapshot
/// before writing the file. The live pool keeps its history across reorgs.
pub(super) fn persistence_snapshot(
    captured: Captured,
    max_ancestors: usize,
) -> Result<PersistenceSnapshot, Error> {
    let Captured {
        owners,
        snapshot,
        dependencies,
        ..
    } = captured;
    let accepted = Selection::new_with_facts(&owners, &snapshot, max_ancestors, dependencies)?
        .replay_transactions()?;
    let recovery = recovery_transactions(owners, &snapshot);
    Ok(PersistenceSnapshot::new(accepted, recovery))
}

/// A confirmed spend invalidates optional history and anything that needs
/// its unavailable outputs. Active recovery is always replayed.
fn recovery_transactions(mut owners: Vec<Arc<Entry>>, snapshot: &Snapshot) -> Vec<TransactionView> {
    owners.retain(|entry| entry.source == Source::Recovery && entry.accepted().is_none());

    // Raw transaction order cannot express expanded dep-group members.
    // Index their consumers alongside direct inputs and dependencies.
    let history = owners.iter().filter_map(|entry| match &entry.phase {
        Phase::Replaced(triggers) => Some((entry.transaction.as_ref(), triggers.keys())),
        _ => None,
    });
    let mut dependents: HashMap<_, Vec<_>> = history
        .clone()
        .map(|(tx, _)| (tx.hash_ref(), Vec::new()))
        .collect();
    let mut lost = Vec::new();
    for (tx, keys) in history {
        let declared = tx
            .input_pts_iter()
            .chain(tx.cell_deps_iter().map(|dep| dep.out_point()))
            .filter(|point| !keys.contains(point));
        for point in keys.iter().cloned().chain(declared) {
            if snapshot.have_cell(&point) {
                continue;
            }
            let producer = point.tx_hash();
            if snapshot.transaction_exists(&producer) {
                lost.push(tx.hash_ref());
                break;
            }
            // An unknown producer may still arrive after restart.
            if let Some(children) = dependents.get_mut(&producer) {
                children.push(tx.hash_ref());
            }
        }
    }

    // Removing each producer once also bounds propagation through shared descendants.
    while let Some(hash) = lost.pop() {
        if let Some(children) = dependents.remove(hash) {
            lost.extend(children);
        }
    }
    owners
        .iter()
        .filter(|entry| {
            entry.preaccepted() || dependents.contains_key(entry.transaction.hash_ref())
        })
        .map(|entry| entry.transaction.as_ref().clone())
        .collect()
}
