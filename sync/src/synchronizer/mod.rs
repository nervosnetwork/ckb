//! CKB node has initial block download phase (IBD mode) like Bitcoin:
//! <https://btcinformation.org/en/glossary/initial-block-download>
//!
//! When CKB node is in IBD mode, it will respond `packed::InIBD` to `GetHeaders` and `GetBlocks` requests
//!
//! And CKB has a headers-first synchronization style like Bitcoin:
//! <https://btcinformation.org/en/glossary/headers-first-sync>
//!
mod block_fetcher;
mod block_process;
mod get_blocks_process;
mod get_headers_process;
mod headers_process;
mod in_ibd_process;

pub(crate) use self::block_fetcher::BlockFetcher;
pub(crate) use self::block_process::BlockProcess;
pub(crate) use self::get_blocks_process::GetBlocksProcess;
pub(crate) use self::get_headers_process::GetHeadersProcess;
pub(crate) use self::headers_process::HeadersProcess;
pub(crate) use self::in_ibd_process::InIBDProcess;

use crate::types::{HeadersSyncController, IBDState, Peers, SyncShared, post_sync_process};
use crate::utils::{MetricDirection, async_send_message_to, metric_ckb_message_bytes};
use crate::{Status, StatusCode};
use ckb_shared::block_status::BlockStatus;

use ckb_chain::{ChainController, RemoteBlock};
use ckb_channel as channel;
use ckb_channel::{Receiver, select};
use ckb_constant::sync::{
    BAD_MESSAGE_BAN_TIME, CHAIN_SYNC_TIMEOUT, EVICTION_HEADERS_RESPONSE_TIME,
    INIT_BLOCKS_IN_TRANSIT_PER_PEER, MAX_TIP_AGE,
};
use ckb_logger::{debug, error, info, trace, warn};
use ckb_metrics::HistogramTimer;
use ckb_network::{
    CKBProtocolContext, CKBProtocolHandler, PeerIndex, ServiceAsyncControl, ServiceControl,
    SupportProtocols, async_trait, bytes::Bytes, tokio,
};
use ckb_shared::types::HeaderIndexView;
use ckb_stop_handler::{new_crossbeam_exit_rx, register_thread};
use ckb_systemtime::unix_time_as_millis;

#[cfg(test)]
use ckb_types::core;
use ckb_types::{
    core::BlockNumber,
    packed::{self, Byte32},
    prelude::*,
};
use std::{
    collections::HashSet,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

pub const SEND_GET_HEADERS_TOKEN: u64 = 0;
pub const IBD_BLOCK_FETCH_TOKEN: u64 = 1;
pub const NOT_IBD_BLOCK_FETCH_TOKEN: u64 = 2;
pub const TIMEOUT_EVICTION_TOKEN: u64 = 3;
pub const NO_PEER_CHECK_TOKEN: u64 = 255;

const SYNC_NOTIFY_INTERVAL: Duration = Duration::from_secs(1);
const IBD_BLOCK_FETCH_INTERVAL: Duration = Duration::from_millis(40);
const NOT_IBD_BLOCK_FETCH_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Copy, Clone)]
enum CanStart {
    FetchToTarget(BlockNumber),
    Ready,
    MinWorkNotReach,
    AssumeValidNotFound,
}

struct FetchCMD {
    peers: Vec<PeerIndex>,
    ibd_state: IBDState,
}

const DOWNLOAD_THREAD: &str = "BlockDownload";

fn spawn_download_worker(
    run: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    let run = {
        use crate::types::DownloadClock;

        // Turmoil's Unix clock is host-local. Capture its epoch and runtime
        // before crossing the thread boundary, not a fixed timestamp per job.
        let clock = ckb_systemtime::simulation_clock_active()
            .then(|| DownloadClock::simulated(unix_time_as_millis()));
        move || {
            let Some(clock) = clock else { return run() };
            // Each dedicated worker owns one clock for its entire lifetime.
            thread_local! {
                static CLOCK: std::cell::OnceCell<DownloadClock> = const { std::cell::OnceCell::new() };
            }
            CLOCK.with(|slot| assert!(slot.set(clock).is_ok()));
            ckb_systemtime::with_simulation_clock(
                || CLOCK.with(|slot| slot.get().map(DownloadClock::now_millis)),
                run,
            )
        }
    };
    std::thread::Builder::new()
        .name(DOWNLOAD_THREAD.into())
        .spawn(run)
}

struct BlockFetchCMD {
    sync_shared: Arc<SyncShared>,
    p2p_control: ServiceControl,
    recv: channel::Receiver<FetchCMD>,
    can_start: CanStart,
    number: BlockNumber,
    start_timestamp: u64,
}

impl BlockFetchCMD {
    fn process_fetch_cmd(&mut self, cmd: FetchCMD) {
        let FetchCMD { peers, ibd_state }: FetchCMD = cmd;

        let decision = self.can_start.advance(&self.sync_shared);
        if let Some(fetch_end) = decision.fetch_end() {
            for peer in peers {
                if ckb_stop_handler::has_received_stop_signal() {
                    return;
                }

                if let Some(fetch) =
                    BlockFetcher::new(Arc::clone(&self.sync_shared), peer, ibd_state)
                        .fetch(fetch_end)
                {
                    for item in fetch {
                        if ckb_stop_handler::has_received_stop_signal() {
                            return;
                        }
                        let ctrl = self.p2p_control.clone();
                        let handle = self.sync_shared.shared().async_handle();
                        handle.spawn(BlockFetchCMD::send_getblocks(item, ctrl, peer));
                    }
                }
            }
            return;
        }
        match decision {
            CanStart::Ready | CanStart::FetchToTarget(_) => unreachable!(),
            CanStart::MinWorkNotReach => {
                let best_known = self.sync_shared.state().shared_best_header_ref();
                let number = best_known.number();
                if number != self.number && (number - self.number).is_multiple_of(10000) {
                    self.number = number;
                    info!(
                        "The current best known header number: {}, total difficulty: {:#x}. \
                                 Block download minimum requirements: header number: 500_000, total difficulty: {:#x}.",
                        number,
                        best_known.total_difficulty(),
                        self.sync_shared.state().min_chain_work()
                    );
                }
            }
            CanStart::AssumeValidNotFound => {
                let state = self.sync_shared.state();
                let shared = self.sync_shared.shared();
                let best_known = state.shared_best_header_ref();
                let number = best_known.number();
                let assume_valid_target: Byte32 = shared
                    .assume_valid_targets()
                    .as_ref()
                    .and_then(|targets| targets.first())
                    .map(Pack::pack)
                    .expect("assume valid target must exist");

                if number != self.number && (number - self.number).is_multiple_of(10000) {
                    self.number = number;
                    let remaining_headers_sync_log = self.reaming_headers_sync_log();

                    info!(
                        "best known header {}-{}, \
                                 CKB is syncing to latest Header to find the assume valid target: {}. \
                                 {}",
                        number,
                        best_known.hash(),
                        assume_valid_target,
                        remaining_headers_sync_log
                    );
                }
            }
        }
    }

    fn reaming_headers_sync_log(&self) -> String {
        match self.calc_time_need_to_reach_latest_tip_header() {
            Some(remaining) => {
                let secs = remaining.as_secs();
                match secs {
                    0 => "ETA: almost synced.".to_string(),
                    1..=59 => format!("ETA: {} seconds.", secs),
                    60..=3599 => format!("ETA: {} minutes.", secs / 60),
                    _ => {
                        let hours = secs / 3600;
                        let minutes = (secs % 3600) / 60;
                        format!("ETA: {} hours {} minutes.", hours, minutes)
                    }
                }
            }
            None => "".to_string(),
        }
    }

    // Timeline:
    //
    // |-------------------|--------------------------------|------------|---->
    // Genesis  (shared best timestamp)                     |           now
    // |                   |                                |            |
    // |             (Sync point)                  (CKB process start)   |
    // |                   |                                             |
    // |--Synced Part------|------------ Remain to Sync -----------------|
    // |                                                                 |
    // |------------------- CKB Chain Age -------------------------------|
    //
    fn calc_time_need_to_reach_latest_tip_header(&self) -> Option<Duration> {
        let genesis_timestamp = self
            .sync_shared
            .consensus()
            .genesis_block()
            .header()
            .timestamp();
        let shared_best_timestamp = self.sync_shared.state().shared_best_header().timestamp();

        let ckb_process_start_timestamp = self.start_timestamp;

        let now_timestamp = unix_time_as_millis();

        // Use floating point to avoid integer division precision loss
        let ckb_chain_age = now_timestamp.checked_sub(genesis_timestamp)? as f64;
        let ckb_process_age = now_timestamp.checked_sub(ckb_process_start_timestamp)? as f64;
        let has_synced_headers_age = shared_best_timestamp.checked_sub(genesis_timestamp)? as f64;

        if ckb_process_age <= 0.0 || has_synced_headers_age <= 0.0 {
            return None;
        }

        let ckb_sync_header_speed = has_synced_headers_age / ckb_process_age;
        let sync_all_headers_timecost = ckb_chain_age / ckb_sync_header_speed;
        let sync_remaining_headers_needed = sync_all_headers_timecost - ckb_process_age;

        if sync_remaining_headers_needed <= 0.0 {
            Some(Duration::from_millis(0))
        } else {
            Some(Duration::from_millis(sync_remaining_headers_needed as u64))
        }
    }

    fn run(&mut self, stop_signal: Receiver<()>) {
        loop {
            select! {
                recv(self.recv) -> msg => match msg {
                    Ok(cmd) => self.process_fetch_cmd(cmd),
                    Err(_) => return,
                },
                recv(stop_signal) -> _ => {
                    info!("BlockDownload received exit signal, exit now");
                    return;
                }
            }
        }
    }
}

// Keep download eligibility and the assume-valid boundary identical for the
// dedicated worker and inline simulations across successive fetch ticks.
impl CanStart {
    fn advance(&mut self, sync_shared: &SyncShared) -> Self {
        if matches!(self, Self::Ready) {
            return *self;
        }

        let shared = sync_shared.shared();
        let state = sync_shared.state();
        if matches!(self, Self::MinWorkNotReach) {
            if !state.min_chain_work_ready() {
                return *self;
            }
            *self = Self::AssumeValidNotFound;
        }

        let assume_valid_target_find = |flag: &mut CanStart| {
            let mut assume_valid_targets = shared.assume_valid_targets();
            if let Some(ref targets) = *assume_valid_targets {
                if targets.is_empty() {
                    assume_valid_targets.take();
                    *flag = CanStart::Ready;
                    return;
                }
                let first_target = targets
                    .first()
                    .expect("has checked targets is not empty, assume valid target must exist");
                match shared.header_map().get(&first_target.into()) {
                    Some(header) => {
                        if matches!(*flag, CanStart::FetchToTarget(fetch_target) if fetch_target == header.number())
                        {
                            // BlockFetchCMD has set the fetch target, no need to set it again
                        } else {
                            *flag = CanStart::FetchToTarget(header.number());
                            info!(
                                "assume valid target found in header_map; CKB will start fetch blocks to {:?} now",
                                header.number_and_hash()
                            );
                        }
                        // Blocks that are no longer in the scope of ibd must be forced to verify
                        if unix_time_as_millis().saturating_sub(header.timestamp()) < MAX_TIP_AGE {
                            assume_valid_targets.take();
                            warn!(
                                "the duration gap between 'assume valid target' and 'now' is less than 24h; CKB will ignore the specified assume valid target and do full verification from now on"
                            );
                        }
                    }
                    None => {
                        // Best known already not in the scope of ibd, it means target is invalid
                        if unix_time_as_millis()
                            .saturating_sub(state.shared_best_header_ref().timestamp())
                            < MAX_TIP_AGE
                        {
                            warn!(
                                "the duration gap between 'shared_best_header' and 'now' is less than 24h, but CKB haven't found the assume valid target in header_map; CKB will ignore the specified assume valid target and do full verification from now on"
                            );
                            *flag = CanStart::Ready;
                            assume_valid_targets.take();
                        }
                    }
                }
            } else {
                *flag = CanStart::Ready;
            }
        };

        assume_valid_target_find(self);
        *self
    }

    fn fetch_end(self) -> Option<BlockNumber> {
        match self {
            Self::FetchToTarget(0) | Self::Ready => Some(BlockNumber::MAX),
            Self::FetchToTarget(height) => Some(height),
            Self::MinWorkNotReach | Self::AssumeValidNotFound => None,
        }
    }
}

impl BlockFetchCMD {
    async fn send_getblocks(v_fetch: Vec<packed::Byte32>, nc: ServiceControl, peer: PeerIndex) {
        let content = packed::GetBlocks::new_builder()
            .block_hashes(v_fetch.clone())
            .build();
        let message = packed::SyncMessage::new_builder().set(content).build();

        debug!("send_getblocks len={:?} to peer={}", v_fetch.len(), peer);
        if let Err(err) = Into::<ServiceAsyncControl>::into(nc)
            .send_message_to(
                peer,
                SupportProtocols::Sync.protocol_id(),
                message.as_bytes(),
            )
            .await
        {
            debug!("synchronizer sending GetBlocks error: {:?}", err);
        }
    }
}

/// Sync protocol handle
pub struct Synchronizer {
    pub(crate) chain: ChainController,
    /// Sync shared state
    pub shared: Arc<SyncShared>,
    fetch_channel: Option<channel::Sender<FetchCMD>>,
    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    inline_blocking_for_simulation: bool,
    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    simulation_use_download_worker: bool,
    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    inline_download: CanStart,
}

impl Synchronizer {
    /// Init sync protocol handle
    ///
    /// This is a runtime sync protocol shared state, and any Sync protocol messages will be processed and forwarded by it
    pub fn new(chain: ChainController, shared: Arc<SyncShared>) -> Synchronizer {
        Synchronizer {
            chain,
            shared,
            fetch_channel: None,
            #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
            inline_blocking_for_simulation: false,
            #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
            simulation_use_download_worker: false,
            #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
            inline_download: CanStart::MinWorkNotReach,
        }
    }

    /// Get shared state
    pub fn shared(&self) -> &Arc<SyncShared> {
        &self.shared
    }

    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    /// Run synchronous work and block fetching inline on a simulated host.
    /// This changes scheduling and must not be used with a production runtime.
    pub fn inline_blocking_for_simulation(&mut self) {
        // Turmoil uses a current-thread runtime, where block_in_place panics.
        // Simulation runs synchronous protocol handlers inline instead.
        self.inline_blocking_for_simulation = true;
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn use_download_worker_for_simulation(&mut self) {
        self.simulation_use_download_worker = true;
    }

    fn run_blocking<T>(&self, f: impl FnOnce() -> T) -> T {
        #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
        if self.inline_blocking_for_simulation {
            return f();
        }
        tokio::task::block_in_place(f)
    }

    async fn try_process(
        &self,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
        message: packed::SyncMessageUnionReader<'_>,
    ) -> Status {
        let _trace_timecost: Option<HistogramTimer> = {
            ckb_metrics::handle().map(|handle| {
                handle
                    .ckb_sync_msg_process_duration
                    .with_label_values(&[message.item_name()])
                    .start_timer()
            })
        };

        match message {
            packed::SyncMessageUnionReader::GetHeaders(reader) => {
                self.run_blocking(|| GetHeadersProcess::new(reader, self, peer, &nc).execute())
            }
            packed::SyncMessageUnionReader::SendHeaders(reader) => {
                self.run_blocking(|| HeadersProcess::new(reader, self, peer, &nc).execute())
            }
            packed::SyncMessageUnionReader::GetBlocks(reader) => {
                self.run_blocking(|| GetBlocksProcess::new(reader, self, peer, &nc).execute())
            }
            packed::SyncMessageUnionReader::SendBlock(reader) => {
                if reader.check_data() {
                    BlockProcess::new(reader, self, peer, nc).execute()
                } else {
                    StatusCode::ProtocolMessageIsMalformed.with_context("SendBlock is invalid")
                }
            }
            packed::SyncMessageUnionReader::InIBD(_) => {
                InIBDProcess::new(self, peer, &nc).execute().await
            }
        }
    }

    async fn process(
        &self,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
        message: packed::SyncMessageUnionReader<'_>,
    ) {
        let item_name = message.item_name();
        let item_bytes = message.as_slice().len() as u64;
        let status = self.try_process(Arc::clone(&nc), peer, message).await;

        metric_ckb_message_bytes(
            MetricDirection::In,
            &SupportProtocols::Sync.name(),
            item_name,
            Some(status.code()),
            item_bytes,
        );

        post_sync_process(nc.as_ref(), peer, item_name, status);
    }

    /// Get peers info
    pub fn peers(&self) -> &Peers {
        self.shared().state().peers()
    }

    fn better_tip_header(&self) -> HeaderIndexView {
        let (header, total_difficulty) = {
            let active_chain = self.shared.active_chain();
            (
                active_chain.tip_header(),
                active_chain.total_difficulty().to_owned(),
            )
        };
        let best_known = self.shared.state().shared_best_header();
        // is_better_chain
        if total_difficulty > *best_known.total_difficulty() {
            (header, total_difficulty).into()
        } else {
            best_known
        }
    }

    /// Process a new block sync from other peer
    //TODO: process block which we don't request
    pub fn asynchronous_process_remote_block(&self, remote_block: RemoteBlock) {
        let block_hash = remote_block.block.hash();
        let status = self.shared.active_chain().get_block_status(&block_hash);
        // NOTE: Filtering `BLOCK_STORED` but not `BLOCK_RECEIVED`, is for avoiding
        // stopping synchronization even when orphan_pool maintains dirty items by bugs.
        if status.contains(BlockStatus::BLOCK_STORED) {
            error!("Block {} already stored", block_hash);
        } else if status.contains(BlockStatus::HEADER_VALID) {
            self.shared.accept_remote_block(&self.chain, remote_block);
        } else {
            debug!(
                "Synchronizer process_new_block unexpected status {:?} {}",
                status, block_hash,
            );
            // TODO which error should we return?
        }
    }

    /// Process new block in blocking way
    #[cfg(test)]
    pub fn blocking_process_new_block(
        &self,
        block: core::BlockView,
        _peer_id: PeerIndex,
    ) -> Result<bool, ckb_error::Error> {
        let block_hash = block.hash();
        let status = self.shared.active_chain().get_block_status(&block_hash);
        // NOTE: Filtering `BLOCK_STORED` but not `BLOCK_RECEIVED`, is for avoiding
        // stopping synchronization even when orphan_pool maintains dirty items by bugs.
        if status.contains(BlockStatus::BLOCK_STORED) {
            error!("block {} already stored", block_hash);
            Ok(false)
        } else if status.contains(BlockStatus::HEADER_VALID) {
            self.chain.blocking_process_block(Arc::new(block))
        } else {
            debug!(
                "Synchronizer process_new_block unexpected status {:?} {}",
                status, block_hash,
            );
            // TODO while error should we return?
            Ok(false)
        }
    }

    /// Get blocks to fetch
    pub fn get_blocks_to_fetch(
        &self,
        peer: PeerIndex,
        ibd: IBDState,
    ) -> Option<Vec<Vec<packed::Byte32>>> {
        BlockFetcher::new(Arc::clone(&self.shared), peer, ibd).fetch(BlockNumber::MAX)
    }

    pub(crate) fn on_connected(&self, nc: &dyn CKBProtocolContext, peer: PeerIndex) {
        let pid = SupportProtocols::Sync.protocol_id();
        let (is_outbound, is_whitelist, is_2023edition) = nc
            .get_peer(peer)
            .map(|peer| {
                (
                    peer.is_outbound(),
                    peer.is_whitelist,
                    peer.protocols.get(&pid).map(|v| v == "3").unwrap_or(false),
                )
            })
            .unwrap_or((false, false, false));

        self.peers()
            .sync_connected(peer, is_outbound, is_whitelist, is_2023edition);
    }

    /// Regularly check and eject some nodes that do not respond in time
    //   - If at timeout their best known block now has more work than our tip
    //     when the timeout was set, then either reset the timeout or clear it
    //     (after comparing against our current tip's work)
    //   - If at timeout their best known block still has less work than our
    //     tip did when the timeout was set, then send a getheaders message,
    //     and set a shorter timeout, HEADERS_RESPONSE_TIME seconds in future.
    //     If their best known block is still behind when that new timeout is
    //     reached, disconnect.
    pub fn eviction(&self, nc: &Arc<dyn CKBProtocolContext + Sync>) {
        let active_chain = self.shared.active_chain();
        let mut eviction = Vec::new();
        let better_tip_header = self.better_tip_header();
        for mut kv_pair in self.peers().state.iter_mut() {
            let (peer, state) = kv_pair.pair_mut();
            let now = unix_time_as_millis();

            if let Some(ref mut controller) = state.headers_sync_controller {
                let better_tip_ts = better_tip_header.timestamp();
                if let Some(is_timeout) = controller.is_timeout(better_tip_ts, now) {
                    if is_timeout {
                        eviction.push(*peer);
                        continue;
                    }
                } else {
                    active_chain.send_getheaders_to_peer(
                        nc,
                        *peer,
                        better_tip_header.number_and_hash(),
                    );
                }
            }

            // On ibd, node should only have one peer to sync headers, and it's state can control by
            // headers_sync_controller.
            //
            // The header sync of other nodes does not matter in the ibd phase, and parallel synchronization
            // can be enabled by unknown list, so there is no need to repeatedly download headers with
            // multiple nodes at the same time.
            if active_chain.is_initial_block_download() {
                continue;
            }
            if state.peer_flags.is_outbound {
                let best_known_header = state.best_known_header.as_ref();
                let (tip_header, local_total_difficulty) = {
                    (
                        active_chain.tip_header().to_owned(),
                        active_chain.total_difficulty().to_owned(),
                    )
                };
                if best_known_header
                    .map(|header_index| header_index.total_difficulty().clone())
                    .unwrap_or_default()
                    >= local_total_difficulty
                {
                    if state.chain_sync.timeout != 0 {
                        state.chain_sync.timeout = 0;
                        state.chain_sync.work_header = None;
                        state.chain_sync.total_difficulty = None;
                        state.chain_sync.sent_getheaders = false;
                    }
                } else if state.chain_sync.timeout == 0
                    || (best_known_header.is_some()
                        && best_known_header
                            .map(|header_index| header_index.total_difficulty().clone())
                            >= state.chain_sync.total_difficulty)
                {
                    // Our best block known by this peer is behind our tip, and we're either noticing
                    // that for the first time, OR this peer was able to catch up to some earlier point
                    // where we checked against our tip.
                    // Either way, set a new timeout based on current tip.
                    state.chain_sync.timeout = now.saturating_add(CHAIN_SYNC_TIMEOUT);
                    state.chain_sync.work_header = Some(tip_header);
                    state.chain_sync.total_difficulty = Some(local_total_difficulty);
                    state.chain_sync.sent_getheaders = false;
                } else if state.chain_sync.timeout > 0 && now > state.chain_sync.timeout {
                    // No evidence yet that our peer has synced to a chain with work equal to that
                    // of our tip, when we first detected it was behind. Send a single getheaders
                    // message to give the peer a chance to update us.
                    if state.chain_sync.sent_getheaders {
                        if state.peer_flags.is_protect || state.peer_flags.is_whitelist {
                            if state.sync_started() {
                                self.shared().state().suspend_sync(state);
                            }
                        } else {
                            eviction.push(*peer);
                        }
                    } else {
                        state.chain_sync.sent_getheaders = true;
                        state.chain_sync.timeout =
                            now.saturating_add(EVICTION_HEADERS_RESPONSE_TIME);
                        active_chain.send_getheaders_to_peer(
                            nc,
                            *peer,
                            state
                                .chain_sync
                                .work_header
                                .as_ref()
                                .expect("work_header be assigned")
                                .into(),
                        );
                    }
                }
            }
        }
        for peer in eviction {
            info!("Timeout eviction peer={}", peer);
            if let Err(err) = nc.disconnect(peer, "sync timeout eviction") {
                debug!("synchronizer disconnect error: {:?}", err);
            }
        }
    }

    // DashMap iteration varies across processes. In simulation the first
    // eligible IBD peer and ties in the stable download sort must be repeatable.
    fn order_simulated_peers(&self, _peers: &mut [PeerIndex]) {
        #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
        if self.shared.state().simulation_clock_active() {
            _peers.sort_unstable();
        }
    }

    fn start_sync_headers(&self, nc: &Arc<dyn CKBProtocolContext + Sync>) {
        let now = unix_time_as_millis();
        let active_chain = self.shared.active_chain();
        let ibd = active_chain.is_initial_block_download();
        let mut peers: Vec<PeerIndex> = self
            .peers()
            .state
            .iter()
            .filter(|kv_pair| kv_pair.value().can_start_sync(now, ibd))
            .map(|kv_pair| *kv_pair.key())
            .collect();

        if peers.is_empty() {
            return;
        }

        self.order_simulated_peers(&mut peers);
        let tip = self.better_tip_header();

        for peer in peers {
            // Only sync with 1 peer if we're in IBD
            if self
                .shared()
                .state()
                .n_sync_started()
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |x| {
                    if ibd && x != 0 { None } else { Some(x + 1) }
                })
                .is_err()
            {
                break;
            }
            {
                if let Some(mut peer_state) = self.peers().state.get_mut(&peer) {
                    peer_state.start_sync(HeadersSyncController::from_header(&tip));
                }
            }

            debug!("Start sync peer={}", peer);
            active_chain.send_getheaders_to_peer(nc, peer, tip.number_and_hash());
        }
    }

    fn get_peers_to_fetch(
        &self,
        ibd: IBDState,
        disconnect_list: &HashSet<PeerIndex>,
    ) -> Vec<PeerIndex> {
        trace!("Poll find_blocks_to_fetch selecting peers");
        let state = &self
            .shared
            .state()
            .read_inflight_blocks()
            .download_schedulers;
        let mut peers: Vec<PeerIndex> = self
            .peers()
            .state
            .iter()
            .filter(|kv_pair| {
                let (id, state) = kv_pair.pair();
                if disconnect_list.contains(id) {
                    return false;
                };
                match ibd {
                    IBDState::In => {
                        state.peer_flags.is_outbound
                            || state.peer_flags.is_whitelist
                            || state.peer_flags.is_protect
                    }
                    IBDState::Out => state.started_or_tip_synced(),
                }
            })
            .map(|kv_pair| *kv_pair.key())
            .collect();
        self.order_simulated_peers(&mut peers);
        peers.sort_by_key(|id| {
            ::std::cmp::Reverse(
                state
                    .get(id)
                    .map_or(INIT_BLOCKS_IN_TRANSIT_PER_PEER, |d| d.task_count()),
            )
        });
        peers
    }

    async fn find_blocks_to_fetch(
        &mut self,
        nc: &Arc<dyn CKBProtocolContext + Sync>,
        ibd: IBDState,
    ) {
        if self.chain.is_verifying_unverified_blocks_on_startup() {
            trace!(
                "skip find_blocks_to_fetch, ckb_chain is verifying unverified blocks on startup"
            );
            return;
        }

        if ckb_stop_handler::has_received_stop_signal() {
            info!("received stop signal, stop find_blocks_to_fetch");
            return;
        }

        let unverified_tip = self.shared.active_chain().unverified_tip_number();

        let disconnect_list = {
            let mut list = self
                .shared()
                .state()
                .write_inflight_blocks()
                .prune(unverified_tip);
            if let IBDState::In = ibd {
                // best known < tip and in IBD state, and unknown list is empty,
                // these node can be disconnect
                list.extend(
                    self.shared
                        .state()
                        .peers()
                        .get_best_known_less_than_tip_and_unknown_empty(unverified_tip),
                )
            };
            list
        };

        for peer in disconnect_list.iter() {
            // It is not forbidden to evict protected nodes:
            // - First of all, this node is not designated by the user for protection,
            //   but is connected randomly. It does not represent the will of the user
            // - Secondly, in the synchronization phase, the nodes with zero download tasks are
            //   retained, apart from reducing the download efficiency, there is no benefit.
            if self
                .peers()
                .get_flag(*peer)
                .map(|flag| flag.is_whitelist)
                .unwrap_or(false)
            {
                continue;
            }
            let nc = Arc::clone(nc);
            let peer = *peer;
            self.shared.shared().async_handle().spawn(async move {
                let _status = nc.async_disconnect(peer, "sync disconnect").await;
            });
        }

        // fetch use a lot of cpu time, especially in ibd state
        // so, the fetch function use another thread
        #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
        let raw_control =
            if self.inline_blocking_for_simulation && !self.simulation_use_download_worker {
                None
            } else {
                nc.p2p_control()
            };
        #[cfg(not(all(any(test, feature = "simulation"), not(target_family = "wasm"))))]
        let raw_control = nc.p2p_control();
        match raw_control {
            Some(raw) => match self.fetch_channel {
                Some(ref sender) => {
                    if !sender.is_full() {
                        let peers = self.get_peers_to_fetch(ibd, &disconnect_list);
                        let _ignore = sender.try_send(FetchCMD {
                            peers,
                            ibd_state: ibd,
                        });
                    }
                }
                None => {
                    let p2p_control = raw.clone();
                    let (sender, recv) = channel::bounded(2);
                    let peers = self.get_peers_to_fetch(ibd, &disconnect_list);
                    sender
                        .send(FetchCMD {
                            peers,
                            ibd_state: ibd,
                        })
                        .unwrap();
                    self.fetch_channel = Some(sender);
                    let number = self.shared.state().shared_best_header_ref().number();
                    let sync_shared: Arc<SyncShared> = Arc::to_owned(self.shared());
                    let blockdownload_jh = spawn_download_worker(move || {
                        let stop_signal = new_crossbeam_exit_rx();
                        BlockFetchCMD {
                            sync_shared,
                            p2p_control,
                            recv,
                            number,
                            can_start: CanStart::MinWorkNotReach,
                            start_timestamp: unix_time_as_millis(),
                        }
                        .run(stop_signal);
                    })
                    .expect("download thread can't start");
                    register_thread(DOWNLOAD_THREAD, blockdownload_jh);
                }
            },
            None => {
                #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
                let limit = if self.inline_blocking_for_simulation {
                    let Some(end) = self.inline_download.advance(&self.shared).fetch_end() else {
                        return;
                    };
                    Some(end)
                } else {
                    None
                };
                for peer in self.get_peers_to_fetch(ibd, &disconnect_list) {
                    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
                    let fetch = if let Some(end) = limit {
                        BlockFetcher::new(Arc::clone(&self.shared), peer, ibd)
                            .fetch_for_simulation(end)
                            .await
                    } else {
                        self.run_blocking(|| self.get_blocks_to_fetch(peer, ibd))
                    };
                    #[cfg(not(all(
                        any(test, feature = "simulation"),
                        not(target_family = "wasm")
                    )))]
                    let fetch = self.run_blocking(|| self.get_blocks_to_fetch(peer, ibd));
                    if let Some(fetch) = fetch {
                        for item in fetch {
                            self.send_getblocks(item, nc, peer);
                        }
                    }
                }
            }
        }
    }

    fn send_getblocks(
        &self,
        v_fetch: Vec<packed::Byte32>,
        nc: &Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
    ) {
        let content = packed::GetBlocks::new_builder()
            .block_hashes(v_fetch.clone())
            .build();
        let message = packed::SyncMessage::new_builder().set(content).build();

        debug!("send_getblocks len={:?} to peer={}", v_fetch.len(), peer);
        let nc = Arc::clone(nc);
        self.shared.shared().async_handle().spawn(async move {
            let _status = async_send_message_to(&nc, peer, &message).await;
        });
    }
}

#[async_trait]
impl CKBProtocolHandler for Synchronizer {
    async fn init(&mut self, nc: Arc<dyn CKBProtocolContext + Sync>) {
        // NOTE: 100ms is what bitcoin use.
        nc.set_notify(SYNC_NOTIFY_INTERVAL, SEND_GET_HEADERS_TOKEN)
            .await
            .expect("set_notify at init is ok");
        nc.set_notify(SYNC_NOTIFY_INTERVAL, TIMEOUT_EVICTION_TOKEN)
            .await
            .expect("set_notify at init is ok");
        nc.set_notify(IBD_BLOCK_FETCH_INTERVAL, IBD_BLOCK_FETCH_TOKEN)
            .await
            .expect("set_notify at init is ok");
        nc.set_notify(NOT_IBD_BLOCK_FETCH_INTERVAL, NOT_IBD_BLOCK_FETCH_TOKEN)
            .await
            .expect("set_notify at init is ok");
        nc.set_notify(Duration::from_secs(2), NO_PEER_CHECK_TOKEN)
            .await
            .expect("set_notify at init is ok");
    }

    async fn received(
        &mut self,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer_index: PeerIndex,
        data: Bytes,
    ) {
        let msg = match packed::SyncMessageReader::from_compatible_slice(&data) {
            Ok(msg) => {
                let item = msg.to_enum();
                if let packed::SyncMessageUnionReader::SendBlock(ref reader) = item {
                    if reader.has_extra_fields() || reader.block().count_extra_fields() > 1 {
                        info!(
                            "A malformed message from peer {}: \
                             excessive fields detected in SendBlock",
                            peer_index
                        );
                        nc.ban_peer(
                            peer_index,
                            BAD_MESSAGE_BAN_TIME,
                            String::from(
                                "send us a malformed message: \
                                 too many fields in SendBlock",
                            ),
                        );
                        return;
                    } else {
                        item
                    }
                } else {
                    match packed::SyncMessageReader::from_slice(&data) {
                        Ok(msg) => msg.to_enum(),
                        _ => {
                            info!(
                                "A malformed message from peer {}: \
                                 excessive fields",
                                peer_index
                            );
                            nc.ban_peer(
                                peer_index,
                                BAD_MESSAGE_BAN_TIME,
                                String::from(
                                    "send us a malformed message: \
                                     too many fields",
                                ),
                            );
                            return;
                        }
                    }
                }
            }
            _ => {
                info!("A malformed message from peer {}", peer_index);
                nc.ban_peer(
                    peer_index,
                    BAD_MESSAGE_BAN_TIME,
                    String::from("send us a malformed message"),
                );
                return;
            }
        };

        debug!("Received msg {} from {}", msg.item_name(), peer_index);
        #[cfg(feature = "with_sentry")]
        {
            let sentry_hub = sentry::Hub::current();
            let _scope_guard = sentry_hub.push_scope();
            sentry_hub.configure_scope(|scope| {
                scope.set_tag("p2p.protocol", "synchronizer");
                scope.set_tag("p2p.message", msg.item_name());
            });
        }

        let start_time = Instant::now();
        self.process(nc, peer_index, msg).await;
        debug!(
            "Process message={}, peer={}, cost={:?}",
            msg.item_name(),
            peer_index,
            Instant::now().saturating_duration_since(start_time),
        );
    }

    async fn connected(
        &mut self,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer_index: PeerIndex,
        _version: &str,
    ) {
        info!("SyncProtocol.connected peer={}", peer_index);
        self.on_connected(nc.as_ref(), peer_index);
    }

    async fn disconnected(
        &mut self,
        _nc: Arc<dyn CKBProtocolContext + Sync>,
        peer_index: PeerIndex,
    ) {
        let sync_state = self.shared().state();
        sync_state.disconnected(peer_index);
        info!("SyncProtocol.disconnected peer={}", peer_index);
    }

    async fn notify(&mut self, nc: Arc<dyn CKBProtocolContext + Sync>, token: u64) {
        if !self.peers().state.is_empty() {
            let start_time = Instant::now();
            trace!("Start notify token={}", token);
            match token {
                SEND_GET_HEADERS_TOKEN => {
                    self.start_sync_headers(&nc);
                }
                IBD_BLOCK_FETCH_TOKEN => {
                    if self.shared.active_chain().is_initial_block_download() {
                        self.find_blocks_to_fetch(&nc, IBDState::In).await;
                    } else {
                        {
                            self.shared.state().write_inflight_blocks().adjustment = false;
                        }
                        self.shared.state().peers().clear_unknown_list();
                        if nc.remove_notify(IBD_BLOCK_FETCH_TOKEN).await.is_err() {
                            trace!("Ibd block fetch token removal failed");
                        }
                    }
                }
                NOT_IBD_BLOCK_FETCH_TOKEN
                    if !self.shared.active_chain().is_initial_block_download() =>
                {
                    self.find_blocks_to_fetch(&nc, IBDState::Out).await;
                }
                TIMEOUT_EVICTION_TOKEN => {
                    self.eviction(&nc);
                }
                // Here is just for NO_PEER_CHECK_TOKEN token, only handle it when there is no peer.
                _ => {}
            }

            trace!(
                "Finished notify token={} cost={:?}",
                token,
                Instant::now().saturating_duration_since(start_time)
            );
        } else if token == NO_PEER_CHECK_TOKEN {
            debug!("No peers connected");
        }
    }
}

#[cfg(test)]
mod block_fetch_cmd_tests {
    use super::*;
    use crate::tests::util::build_chain;

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn download_worker_respects_compact_block_grace_period() {
        let (shared, _chain) = build_chain(0);
        let mut sim = turmoil::Builder::new()
            .epoch(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .build();
        sim.client("sync", async move {
            let hash = Byte32::zero();
            let sent = unix_time_as_millis();
            shared
                .state()
                .pending_compact_blocks()
                .await
                .insert(hash.clone(), (Default::default(), Default::default(), sent));
            let (tick, ticks) = channel::bounded(1);
            let (reply, replies) = channel::bounded(1);
            let worker = spawn_download_worker(move || {
                while ticks.recv().is_ok() {
                    let now = unix_time_as_millis();
                    let ready = shared.state().compare_with_pending_compact(&hash, now);
                    reply.send((now, ready)).unwrap();
                }
            })?;
            for (delay, elapsed, ready) in [(0, 0, false), (2000, 2000, false), (1, 2001, true)] {
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                tick.send(()).unwrap();
                assert_eq!(
                    replies.recv_timeout(Duration::from_secs(5)).unwrap(),
                    (sent + elapsed, ready)
                );
            }
            drop(tick);
            worker.join().unwrap();
            Ok(())
        });
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| time.as_millis() as u64),
            || sim.run(),
        )
        .unwrap();
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn simulated_fetch_breaks_ties_by_peer_index() {
        let (shared, chain) = build_chain(0);
        shared.state().use_simulation_clock();
        let sync = Synchronizer::new(chain.chain_controller().clone(), Arc::new(shared));
        let peers: Vec<_> = (0..8).map(PeerIndex::from).collect();
        for &peer in peers.iter().rev() {
            sync.peers().sync_connected(peer, false, true, true);
        }
        let excluded = HashSet::from([peers[0]]);
        assert_eq!(sync.get_peers_to_fetch(IBDState::In, &excluded), peers[1..]);

        // A fast response increases capacity, which takes precedence over peer ID.
        ckb_systemtime::with_simulation_clock(
            || Some(1_000),
            || {
                let mut inflight = sync.shared.state().write_inflight_blocks();
                let block = ckb_types::BlockNumberAndHash::from((1, Byte32::zero()));
                assert!(inflight.insert(peers[7], block.clone()));
                assert!(inflight.remove_by_block(block));
            },
        );
        let mut expected = peers[1..].to_vec();
        expected.rotate_right(1);
        assert_eq!(sync.get_peers_to_fetch(IBDState::In, &excluded), expected);
    }

    #[test]
    fn block_download_worker_releases_sync_state_when_channel_closes() {
        let (shared, _chain) = build_chain(0);
        let shared = Arc::new(shared);
        let weak = Arc::downgrade(&shared);
        let service =
            ckb_network::ServiceBuilder::<ckb_network::secio::NoopKeyProvider>::default().build(());
        let (sender, recv) = channel::bounded(2);
        let (stop_sender, stop_signal) = channel::bounded(1);
        let (started_sender, started) = channel::bounded(1);
        let (done_sender, done) = channel::bounded(1);
        let mut worker = BlockFetchCMD {
            sync_shared: shared,
            p2p_control: service.control().clone().into(),
            recv,
            can_start: CanStart::Ready,
            number: 0,
            start_timestamp: unix_time_as_millis(),
        };
        sender
            .send(FetchCMD {
                peers: vec![],
                ibd_state: IBDState::Out,
            })
            .unwrap();
        let handle = spawn_download_worker(move || {
            let _ = started_sender.send(());
            worker.run(stop_signal);
            drop(worker);
            let _ = done_sender.send(());
        })
        .unwrap();
        if started.recv_timeout(Duration::from_secs(30)).is_err() {
            let _ = stop_sender.try_send(());
            panic!("worker did not start in time");
        }
        drop(sender);
        let result = done.recv_timeout(Duration::from_secs(30));
        if result.is_err() {
            let _ = stop_sender.try_send(());
            // Do not block indefinitely on a worker stuck for another reason.
            if done.recv_timeout(Duration::from_secs(5)).is_ok() {
                handle.join().unwrap();
            }
            panic!("worker did not exit after its queue closed");
        }
        handle.join().unwrap();
        assert!(weak.upgrade().is_none(), "worker retained sync state");
    }
}
