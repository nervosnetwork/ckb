//! Mine competing branches on the live sources while the backup is isolated.
use super::{
    NodeConfig, Shared, SyncHandle, WalletRequest, call_remote_rpc, checkpoint, make_candidate,
};
use anyhow::{Context, Result, ensure};
use ckb_store::ChainStore;
use ckb_sync::SyncShared;
use ckb_types::{
    core::{BlockView, HeaderView, TransactionView},
    packed::Byte32,
    prelude::Unpack,
};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

pub(super) const SCENARIO: &str = "multi-peer-growing-forks";
pub(super) const CONVERGENCE: &str = "multi-peer-fork-convergence";

pub(super) const POOL_REORG: &str = "multi-peer-fork-tx-pool";
pub(super) const COMMON: usize = 13;
const PROPOSE: u64 = COMMON as u64 + 1;
const COMMIT: u64 = PROPOSE + 2;

pub(super) struct Spends {
    primary: [TransactionView; 2],
    pub(super) backup: [TransactionView; 1],
}

impl Spends {
    pub(super) fn new(
        blocks: &[BlockView],
        consensus: &ckb_chain_spec::consensus::Consensus,
    ) -> Result<Self> {
        let spend =
            |height: usize, capacity| super::spend_reward(&blocks[height - 1], consensus, capacity);
        // Both branches spend #13 differently. Only the primary spends #12.
        Ok(Self {
            primary: [spend(12, 500)?, spend(13, 500)?],
            backup: [spend(13, 501)?],
        })
    }

    fn committed(node: &SyncShared, expected: &[TransactionView]) -> Result<()> {
        let snapshot = node.shared().snapshot();
        let hash = snapshot
            .get_block_hash(COMMIT)
            .context("missing commit height")?;
        let block = snapshot.get_block(&hash).context("missing commit block")?;
        ensure!(
            block.transactions().iter().skip(1).eq(expected),
            "unexpected fork transactions"
        );
        Ok(())
    }

    async fn check_pool(&self, name: &str, node: &SyncShared, after_reorg: bool) -> Result<()> {
        let hashes: HashSet<_> = self
            .primary
            .iter()
            .chain(&self.backup)
            .map(TransactionView::hash)
            .collect();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let present = node
                    .shared()
                    .tx_pool_controller()
                    .fetch_txs_with_cycles(hashes.clone())
                    .await
                    .map_err(|e| anyhow::anyhow!("fetch {name} pool: {e}"))?;
                if !after_reorg {
                    ensure!(
                        present.is_empty(),
                        "{name} already has a fork transaction in its pool before reorganization"
                    );
                    return Ok(());
                }
                if !present.is_empty() {
                    ensure!(
                        present.len() == 1 && present[0].0 == self.primary[0],
                        "{name} retained a conflicting or committed transaction"
                    );
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .with_context(|| format!("{name} pool check timed out (after_reorg={after_reorg})"))?
    }
}

pub(super) fn candidate(
    shared: &Shared,
    parent: &HeaderView,
    step: u64,
    spends: &[TransactionView],
) -> Result<BlockView> {
    match parent.number() + 1 {
        PROPOSE => make_candidate(shared, parent, step, spends, &[]),
        COMMIT => make_candidate(shared, parent, step, &[], spends),
        _ => make_candidate(shared, parent, step, &[], &[]),
    }
}

pub(super) struct Miners {
    spends: Option<Spends>,
    primary: SyncHandle,
    backup: SyncHandle,
    wallet: tokio::sync::mpsc::Sender<WalletRequest>,
    tips: Arc<Mutex<HashSet<Byte32>>>,
}

impl Miners {
    pub(super) fn new(primary: &NodeConfig, backup: &NodeConfig, spends: Option<Spends>) -> Self {
        Self {
            spends,
            primary: Arc::clone(&primary.node_sync),
            backup: Arc::clone(&backup.node_sync),
            wallet: primary.wallet.clone(),
            tips: Arc::clone(&primary.known_tips),
        }
    }

    async fn source(handle: &SyncHandle) -> Result<Arc<SyncShared>> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(shared) = handle.lock().unwrap().as_ref().and_then(Weak::upgrade) {
                    return shared;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("partition miner did not start")
    }

    async fn extend(
        &self,
        source: &SyncShared,
        node: u8,
        height: u64,
        step: u64,
    ) -> Result<Byte32> {
        let parent = source.active_chain().tip_header().clone();
        let spends = self.spends.as_ref().map_or(&[][..], |s| {
            if node == 1 {
                &s.primary[..]
            } else {
                &s.backup[..]
            }
        });
        let block = candidate(source.shared(), &parent, step, spends)?;
        ensure!(
            block.number() == height,
            "unexpected candidate height on node {node}"
        );
        let hash = block.hash();
        let json: ckb_jsonrpc_types::Block = block.data().into();
        let request =
            serde_json::json!({"jsonrpc":"2.0","id":3,"method":"submit_block","params":["0",json]})
                .to_string();
        self.tips.lock().unwrap().insert(hash.clone());
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            call_remote_rpc(&self.wallet, node, request),
        )
        .await??;
        let submitted: ckb_types::H256 = serde_json::from_value(response["result"].clone())
            .with_context(|| format!("node {node} rejected block: {response}"))?;
        let expected: ckb_types::H256 = hash.unpack();
        ensure!(
            submitted == expected && source.active_chain().tip_header().hash() == hash,
            "node {node} did not adopt its submitted block"
        );
        Ok(hash)
    }

    pub(super) async fn check_commits(&self, follower: &SyncShared) -> Result<()> {
        if let Some(spends) = &self.spends {
            let primary = Self::source(&self.primary).await?;
            let backup = Self::source(&self.backup).await?;
            Spends::committed(&primary, &spends.primary)?;
            Spends::committed(follower, &spends.primary)?;
            Spends::committed(&backup, &spends.backup)?;
            // An unchanged pool must not count as successful reinsertion.
            spends.check_pool("primary", &primary, false).await?;
            spends.check_pool("follower", follower, false).await?;
            checkpoint(
                "fork-commits",
                format_args!("primary=2 follower=2 backup=1"),
            );
        }
        Ok(())
    }

    pub(super) async fn check_isolated(&self, short: &Byte32, follower: &SyncShared) -> Result<()> {
        let primary = Self::source(&self.primary).await?;
        ensure!(
            primary.active_chain().tip_header().hash() == *short,
            "primary left its short fork before reconnect"
        );
        if let Some(spends) = &self.spends {
            spends.check_pool("follower", follower, true).await?;
            checkpoint("follower-pool", format_args!("restored=1 conflicts=0"));
        }
        checkpoint("primary-isolated", format_args!("on_short_fork=true"));
        Ok(())
    }

    pub(super) async fn check_convergence(
        &self,
        follower: &SyncShared,
        target: &Byte32,
        fork_height: u64,
        canonical: &Byte32,
    ) -> Result<()> {
        let primary = Self::source(&self.primary).await?;
        let backup = Self::source(&self.backup).await?;
        let nodes = [
            ("primary", primary.as_ref()),
            ("follower", follower),
            ("backup", backup.as_ref()),
        ];
        // A tip change can precede the final download bookkeeping.
        tokio::time::timeout(Duration::from_secs(30), async {
            while !nodes.iter().all(|(_, node)| {
                node.active_chain().tip_header().hash() == *target
                    && node.state().read_inflight_blocks().total_inflight_count() == 0
            }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("nodes did not converge and clear outstanding downloads after reconnect")?;
        for (name, node) in nodes {
            let chain = node.active_chain();
            ensure!(
                chain.tip_header().hash() == *target
                    && chain.get_block_hash(fork_height).as_ref() == Some(canonical),
                "{name} has the wrong tip or fork block after reconnect"
            );
        }
        if let Some(spends) = &self.spends {
            for (_, node) in nodes {
                Spends::committed(node, &spends.backup)?;
            }
            spends.check_pool("primary", &primary, true).await?;
            spends.check_pool("follower", follower, true).await?;
            checkpoint("pool-reorg", format_args!("restored=2 conflicts=0"));
        }
        Ok(())
    }

    pub(super) async fn grow(
        &self,
        height: u64,
        common: &Byte32,
        target: &Byte32,
    ) -> Result<Byte32> {
        let primary = Self::source(&self.primary).await?;
        let backup = Self::source(&self.backup).await?;
        for source in [&primary, &backup] {
            ensure!(
                source.active_chain().tip_header().hash() == *common,
                "miner did not start at the common tip"
            );
        }
        let mut short = common.clone();
        for number in primary.active_chain().tip_header().number() + 1..height {
            short = self.extend(&primary, 1, number, 3).await?;
            let other = self.extend(&backup, 3, number, 1).await?;
            ensure!(
                short != other,
                "branches did not diverge at height {number}"
            );
            checkpoint(
                "fork-round",
                format_args!("height={number} primary={short:#x} backup={other:#x}"),
            );
        }
        let long = self.extend(&backup, 3, height, 1).await?;
        ensure!(
            long == *target,
            "mined backup tip differs from the reference chain"
        );
        checkpoint("backup-ahead", format_args!("tip={long:#x}"));
        Ok(short)
    }
}
