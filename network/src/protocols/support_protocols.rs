use crate::{
    ProtocolId,
    compress::{MAX_UNCOMPRESSED_LEN, clamp_decoded_payload_limit, default_decoded_payload_limit},
};
use ckb_chain_spec::consensus::Consensus;
use ckb_types::{packed, prelude::*};
use p2p::{
    builder::MetaBuilder,
    service::{ProtocolHandle, ProtocolMeta},
    traits::ServiceProtocol,
};
use tokio_util::codec::length_delimited;

pub const LASTEST_VERSION: &str = "3";

/// All supported protocols
///
/// The underlying network of CKB is flexible and complex. The flexibility lies in that it can support any number of protocols.
/// Therefore, it is also relatively complex. Now, CKB has a bunch of protocols open by default,
/// but not all protocols have to be open. In other words, if you want to interact with ckb nodes at the p2p layer,
/// you only need to implement a few core protocols.
///
/// Core protocol: identify/discovery/sync/relay
#[derive(Clone, Debug)]
pub enum SupportProtocols {
    /// Ping: as a health check for ping/pong
    Ping,
    /// Discovery: used to communicate with any node with any known node address,
    /// to build a robust network topology as much as possible.
    Discovery,
    /// Identify: the first protocol opened when the nodes are interconnected,
    /// used to obtain the features, versions, and observation addresses supported by the other node.
    ///
    /// [RFC](https://github.com/nervosnetwork/rfcs/blob/master/rfcs/0012-node-discovery/0012-node-discovery.md)
    Identify,
    /// Feeler: used to detect whether the address is valid.
    ///
    /// [RFC](https://github.com/nervosnetwork/rfcs/blob/master/rfcs/0007-scoring-system-and-network-security/0007-scoring-system-and-network-security.md#feeler-connection)
    /// [Eclipse Attacks on Bitcoin's Peer-to-Peer Network](https://cryptographylab.bitbucket.io/slides/Eclipse%20Attacks%20on%20Bitcoin%27s%20Peer-to-Peer%20Network.pdf)
    Feeler,
    /// Disconnect message: used to give the remote node a debug message when the node decides to disconnect.
    /// This message must be as quick as possible, otherwise the message may not be sent. So, use a separate protocol to support it.
    DisconnectMessage,
    /// Sync: ckb's main communication protocol for synchronize all blocks.
    ///
    /// [RFC](https://github.com/nervosnetwork/rfcs/blob/master/rfcs/0004-ckb-block-sync/0004-ckb-block-sync.md)
    Sync,
    /// Relay: ckb's main communication protocol for synchronizing latest transactions and blocks.
    /// [RFC](https://github.com/nervosnetwork/rfcs/blob/master/rfcs/0004-ckb-block-sync/0004-ckb-block-sync.md#new-block-announcement)
    RelayV3,
    /// Time: A protocol used for node pairing that warns if there is a large gap between the local time and the remote node.
    Time,
    /// LightClient: A protocol used for light client.
    LightClient,
    /// Filter: A protocol used for client side block data filtering.
    Filter,
    /// HolePunching: A protocol used to connect peers behind firewalls or NAT routers.
    HolePunching,
}

impl SupportProtocols {
    /// Protocol id
    pub fn protocol_id(&self) -> ProtocolId {
        match self {
            SupportProtocols::Ping => 0,
            SupportProtocols::Discovery => 1,
            SupportProtocols::Identify => 2,
            SupportProtocols::Feeler => 3,
            SupportProtocols::DisconnectMessage => 4,
            SupportProtocols::Sync => 100,
            SupportProtocols::RelayV3 => 101,
            SupportProtocols::Time => 102,
            SupportProtocols::LightClient => 120,
            SupportProtocols::Filter => 121,
            SupportProtocols::HolePunching => 130,
        }
        .into()
    }

    /// Protocol name
    pub fn name(&self) -> String {
        match self {
            SupportProtocols::Ping => "/ckb/ping",
            SupportProtocols::Discovery => "/ckb/discovery",
            SupportProtocols::Identify => "/ckb/identify",
            SupportProtocols::Feeler => "/ckb/flr",
            SupportProtocols::DisconnectMessage => "/ckb/disconnectmsg",
            SupportProtocols::Sync => "/ckb/syn",
            SupportProtocols::RelayV3 => "/ckb/relay3",
            SupportProtocols::Time => "/ckb/tim",
            SupportProtocols::LightClient => "/ckb/lightclient",
            SupportProtocols::Filter => "/ckb/filter",
            SupportProtocols::HolePunching => "/ckb/holepunching",
        }
        .to_owned()
    }

    /// Support versions
    pub fn support_versions(&self) -> Vec<String> {
        // Here you have to make sure that the list of supported versions is sorted from smallest to largest
        match self {
            SupportProtocols::Ping => vec![LASTEST_VERSION.to_owned()],
            SupportProtocols::Discovery => {
                vec![LASTEST_VERSION.to_owned()]
            }
            SupportProtocols::Identify => vec![LASTEST_VERSION.to_owned()],
            SupportProtocols::Feeler => vec![LASTEST_VERSION.to_owned()],
            SupportProtocols::DisconnectMessage => {
                vec![LASTEST_VERSION.to_owned()]
            }
            SupportProtocols::Sync => vec![LASTEST_VERSION.to_owned()],
            SupportProtocols::Time => vec![LASTEST_VERSION.to_owned()],
            SupportProtocols::RelayV3 => vec![LASTEST_VERSION.to_owned()],
            SupportProtocols::LightClient => vec![LASTEST_VERSION.to_owned()],
            SupportProtocols::Filter => vec![LASTEST_VERSION.to_owned()],
            SupportProtocols::HolePunching => vec![LASTEST_VERSION.to_owned()],
        }
    }

    /// Protocol message max length
    pub fn max_frame_length(&self) -> usize {
        match self {
            SupportProtocols::Ping => 1024,                   // 1   KB
            SupportProtocols::Discovery => 512 * 1024,        // 512 KB
            SupportProtocols::Identify => 2 * 1024,           // 2   KB
            SupportProtocols::Feeler => 1024,                 // 1   KB
            SupportProtocols::DisconnectMessage => 1024,      // 1   KB
            SupportProtocols::Sync => 2 * 1024 * 1024,        // 2   MB
            SupportProtocols::RelayV3 => 4 * 1024 * 1024,     // 4   MB
            SupportProtocols::Time => 1024,                   // 1   KB
            SupportProtocols::LightClient => 2 * 1024 * 1024, // 2 MB
            SupportProtocols::Filter => 2 * 1024 * 1024,      // 2   MB
            SupportProtocols::HolePunching => 512 * 1024,     // 512 KB
        }
    }

    /// Default maximum decompressed payload length for this protocol.
    ///
    /// Most protocols cap the decompressed payload at `max_frame_length - 1`
    /// (leaving room for the 1-byte compression flag). `LightClient` and
    /// `RelayV3` default to [`MAX_UNCOMPRESSED_LEN`] because legitimate proof
    /// replies and batched `RelayTransactions` / `BlockTransactions` replies
    /// can exceed their wire frame limits before compression.
    pub fn default_decoded_payload_limit(&self) -> usize {
        match self {
            SupportProtocols::LightClient | SupportProtocols::RelayV3 => MAX_UNCOMPRESSED_LEN,
            _ => default_decoded_payload_limit(self.max_frame_length()),
        }
    }

    /// Maximum decompressed payload length for this protocol under `consensus`.
    ///
    /// For `Sync`, raises the default limit when a consensus-valid `SendBlock`
    /// message (including uncle proposals) exceeds the wire-derived budget,
    /// capped at [`MAX_UNCOMPRESSED_LEN`]. All other protocols return
    /// [`Self::default_decoded_payload_limit`].
    pub fn decoded_payload_limit(&self, consensus: &Consensus) -> usize {
        let default = self.default_decoded_payload_limit();
        let consensus_limit = match self {
            SupportProtocols::Sync => max_send_block_payload(consensus),
            _ => default,
        };
        clamp_decoded_payload_limit(consensus_limit.max(default), self.max_frame_length())
    }

    /// Builder with service handle
    // a helper fn to build `ProtocolMeta`
    pub fn build_meta_with_service_handle<
        SH: FnOnce() -> ProtocolHandle<Box<dyn ServiceProtocol + Send + 'static + Unpin>>,
    >(
        self,
        service_handle: SH,
    ) -> ProtocolMeta {
        let meta_builder: MetaBuilder = self.into();
        meta_builder.service_handle(service_handle).build()
    }
}

impl From<SupportProtocols> for MetaBuilder {
    fn from(p: SupportProtocols) -> Self {
        let max_frame_length = p.max_frame_length();
        MetaBuilder::default()
            .id(p.protocol_id())
            .support_versions(p.support_versions())
            .name(move |_| p.name())
            .codec(move || {
                Box::new(
                    length_delimited::Builder::new()
                        .max_frame_length(max_frame_length)
                        .new_codec(),
                )
            })
    }
}

/// Upper bound for a serialized consensus-valid `packed::Block`, including
/// uncle proposal IDs which `Consensus::max_block_bytes` excludes.
fn max_block_serialized_bytes(consensus: &Consensus) -> u64 {
    let uncle_proposals = (consensus.max_uncles_num() as u64)
        .saturating_mul(consensus.max_block_proposals_limit())
        .saturating_mul(packed::ProposalShortId::serialized_size() as u64);
    consensus.max_block_bytes().saturating_add(uncle_proposals)
}

/// Upper bound for a serialized Sync `SendBlock` message carrying one valid block.
fn max_send_block_payload(consensus: &Consensus) -> usize {
    let block = packed::Block::default();
    let block_len = block.as_slice().len();
    let message = packed::SyncMessage::new_builder()
        .set(packed::SendBlock::new_builder().block(block).build())
        .build();
    let envelope = message.as_slice().len().saturating_sub(block_len);
    let limit = max_block_serialized_bytes(consensus).saturating_add(envelope as u64);
    usize::try_from(limit).unwrap_or(usize::MAX)
}
