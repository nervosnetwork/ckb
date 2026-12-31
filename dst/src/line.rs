//! Observe the source (1) -> bridge (3) -> follower (2) path at handler entry.
use super::{SyncHandle, checkpoint};
use anyhow::{Context, Result, ensure};
use ckb_network::PeerIndex;
use ckb_types::{
    packed::{self, Byte32},
    prelude::*,
};
use std::{collections::HashMap, sync::Weak, time::Duration};

pub const SCENARIO: &str = "multi-peer-line";

pub struct Route {
    tip: Byte32,
    tx: Byte32,
    sessions: HashMap<(u8, bool), PeerIndex>,
    events: Vec<(u8, &'static str)>,
}

impl Route {
    pub fn new(tip: Byte32, tx: Byte32) -> Self {
        Self {
            tip,
            tx,
            sessions: HashMap::new(),
            events: vec![],
        }
    }

    pub fn observe(
        &mut self,
        node: u8,
        outbound: bool,
        peer: PeerIndex,
        protocol: &str,
        data: &[u8],
    ) {
        use packed::{RelayMessageUnionReader as R, SyncMessageUnionReader as S};
        let kind = if protocol == "sync" {
            let Ok(msg) = packed::SyncMessageReader::from_compatible_slice(data) else {
                return;
            };
            match msg.to_enum() {
                S::GetHeaders(_) if !outbound => "GetHeaders",
                S::SendHeaders(reply)
                    if outbound
                        && reply
                            .headers()
                            .iter()
                            .any(|h| h.calc_header_hash() == self.tip) =>
                {
                    "SendHeaders"
                }
                S::GetBlocks(req)
                    if !outbound
                        && req.block_hashes().iter().any(|h| h.to_entity() == self.tip) =>
                {
                    "GetBlocks"
                }
                S::SendBlock(reply)
                    if outbound && reply.block().header().calc_header_hash() == self.tip =>
                {
                    "SendBlock"
                }
                _ => return,
            }
        } else {
            let Ok(msg) = packed::RelayMessageReader::from_compatible_slice(data) else {
                return;
            };
            match msg.to_enum() {
                R::RelayTransactionHashes(batch)
                    if outbound && batch.tx_hashes().iter().any(|h| h.to_entity() == self.tx) =>
                {
                    "RelayTransactionHashes"
                }
                R::GetRelayTransactions(batch)
                    if !outbound && batch.tx_hashes().iter().any(|h| h.to_entity() == self.tx) =>
                {
                    "GetRelayTransactions"
                }
                R::RelayTransactions(batch)
                    if outbound
                        && batch
                            .transactions()
                            .iter()
                            .any(|item| item.transaction().calc_tx_hash() == self.tx) =>
                {
                    "RelayTransactions"
                }
                _ => return,
            }
        };
        assert_eq!(
            *self.sessions.entry((node, outbound)).or_insert(peer),
            peer,
            "line session changed"
        );
        // Ignore subsequent locator probes once the first one has been observed.
        if kind == "GetHeaders" && self.events.contains(&(node, kind)) {
            return;
        }
        self.events.push((node, kind));
        if matches!(kind, "SendBlock" | "RelayTransactions") {
            let digest = ckb_types::H256::from(ckb_hash::blake2b_256(data));
            checkpoint(
                "line",
                format_args!("node={node} message={kind} digest={digest:#x}"),
            );
        } else {
            checkpoint("line", format_args!("node={node} message={kind}"));
        }
    }

    pub fn verify(&self) -> Result<()> {
        let edges = [(1, 3), (3, 2)];
        let mut expected = Vec::new();
        for (source, sink) in edges {
            expected.extend([
                (source, "GetHeaders"),
                (sink, "SendHeaders"),
                (source, "GetBlocks"),
                (sink, "SendBlock"),
            ]);
        }
        for (source, sink) in edges {
            expected.extend([
                (sink, "RelayTransactionHashes"),
                (source, "GetRelayTransactions"),
                (sink, "RelayTransactions"),
            ]);
        }
        ensure!(
            self.events == expected,
            "unexpected line protocol events: {:?}",
            self.events
        );
        Ok(())
    }
}

pub async fn wait_for_bridge(handle: &SyncHandle, target: &Byte32) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let node = handle.lock().unwrap().as_ref().and_then(Weak::upgrade);
            if let Some(node) = node
                && node.active_chain().tip_header().hash() == *target
                && node.state().read_inflight_blocks().total_inflight_count() == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("bridge did not sync from source")?;
    checkpoint("bridge-ready", format_args!("tip={target:#x}"));
    Ok(())
}
