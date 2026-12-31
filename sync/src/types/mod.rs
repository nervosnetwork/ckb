use crate::{
    FAST_INDEX, LOW_INDEX, NORMAL_INDEX, Status, StatusCode, TIME_TRACE_SIZE,
    utils::async_send_message,
};
use ckb_app_config::SyncConfig;
#[cfg(test)]
use ckb_chain::VerifyResult;
use ckb_chain::{ChainController, RemoteBlock};
use ckb_chain_spec::consensus::{Consensus, MAX_BLOCK_INTERVAL, MIN_BLOCK_INTERVAL};
use ckb_channel::Receiver;
use ckb_constant::sync::{
    BLOCK_DOWNLOAD_TIMEOUT, HEADERS_DOWNLOAD_HEADERS_PER_SECOND, HEADERS_DOWNLOAD_INSPECT_WINDOW,
    HEADERS_DOWNLOAD_TOLERABLE_BIAS_FOR_SINGLE_SAMPLE, INIT_BLOCKS_IN_TRANSIT_PER_PEER,
    MAX_BLOCKS_IN_TRANSIT_PER_PEER, MAX_HEADERS_LEN, MAX_OUTBOUND_PEERS_TO_PROTECT_FROM_DISCONNECT,
    MAX_UNKNOWN_TX_HASHES_SIZE, MAX_UNKNOWN_TX_HASHES_SIZE_PER_PEER, POW_INTERVAL,
    RETRY_ASK_TX_TIMEOUT_INCREASE, SUSPEND_SYNC_TIME,
};
use ckb_logger::{debug, error, info, trace, warn};
use ckb_network::{CKBProtocolContext, PeerIndex, SupportProtocols};
use ckb_shared::{
    Snapshot,
    block_status::BlockStatus,
    shared::Shared,
    types::{HeaderIndex, HeaderIndexView, SHRINK_THRESHOLD},
};
use ckb_store::{ChainDB, ChainStore};
use ckb_systemtime::unix_time_as_millis;
use ckb_traits::{HeaderFields, HeaderFieldsProvider};
use ckb_tx_pool::service::TxVerificationResult;
use ckb_types::BlockNumberAndHash;
use ckb_types::{
    U256,
    core::{self, BlockNumber, EpochExt},
    packed::{self, Byte32},
    prelude::*,
};
use ckb_util::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, shrink_to_fit};
use dashmap::{self, DashMap};
use keyed_priority_queue::{self, KeyedPriorityQueue};
use lru::LruCache;
use std::collections::{BTreeMap, HashMap, HashSet, btree_map::Entry};
use std::hash::Hash;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::{cmp, fmt, iter};

#[cfg(test)]
mod tests;

const PENDING_COMPACT_BYTES: usize = 64 * 1024 * 1024;
const PENDING_COMPACT_BYTES_PER_PEER: usize = PENDING_COMPACT_BYTES / 8;
const GET_HEADERS_CACHE_SIZE: usize = 10000;

/// Upper bound on the number of parent headers walked when locating the common
/// ancestor from a stored side-chain locator entry. Without a budget, a peer
/// that has built a deep side chain can make every GetHeaders request walk it.
const MAX_LOCATOR_WALK_STEPS: usize = 10_000;
// TODO: Need discussed
const GET_HEADERS_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum GetHeadersRequestKind {
    Regular,
    MissingAncestor,
}

const FILTER_SIZE: usize = 50000;
// 2 ** 13 < 6 * 1800 < 2 ** 14
const ONE_DAY_BLOCK_NUMBER: u64 = 8192;
pub(crate) const FILTER_TTL: u64 = 4 * 60 * 60;

// State used to enforce CHAIN_SYNC_TIMEOUT
// Only in effect for connections that are outbound, non-manual,
// non-protected and non-whitelist.
// Algorithm: if a peer's best known block has less work than our tip,
// set a timeout CHAIN_SYNC_TIMEOUT seconds in the future:
//   - If at timeout their best known block now has more work than our tip
//     when the timeout was set, then either reset the timeout or clear it
//     (after comparing against our current tip's work)
//   - If at timeout their best known block still has less work than our
//     tip did when the timeout was set, then send a getheaders message,
//     and set a shorter timeout, HEADERS_RESPONSE_TIME seconds in future.
//     If their best known block is still behind when that new timeout is
//     reached, disconnect.

#[derive(Clone, Debug, Default)]
pub struct ChainSyncState {
    pub timeout: u64,
    pub work_header: Option<core::HeaderView>,
    pub total_difficulty: Option<U256>,
    pub sent_getheaders: bool,
    headers_sync_state: HeadersSyncState,
}

impl ChainSyncState {
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn header_phase(&self) -> (&'static str, Option<u64>) {
        match self.headers_sync_state {
            HeadersSyncState::Initialized => ("initialized", None),
            HeadersSyncState::SyncProtocolConnected => ("connected", None),
            HeadersSyncState::Started => ("started", None),
            HeadersSyncState::Suspend(until) => ("suspended", Some(until)),
            HeadersSyncState::TipSynced(until) => ("tip_synced", Some(until)),
        }
    }

    fn can_start_sync(&self, now: u64) -> bool {
        match self.headers_sync_state {
            HeadersSyncState::Initialized => false,
            HeadersSyncState::SyncProtocolConnected => true,
            HeadersSyncState::Started => false,
            HeadersSyncState::Suspend(until) | HeadersSyncState::TipSynced(until) => until < now,
        }
    }

    fn connected(&mut self) {
        self.headers_sync_state = HeadersSyncState::SyncProtocolConnected;
    }

    fn start(&mut self) {
        self.headers_sync_state = HeadersSyncState::Started
    }

    fn suspend(&mut self, until: u64) {
        self.headers_sync_state = HeadersSyncState::Suspend(until)
    }

    fn tip_synced(&mut self) {
        let now = unix_time_as_millis();
        let avg_interval = (MAX_BLOCK_INTERVAL + MIN_BLOCK_INTERVAL) / 2;
        self.headers_sync_state =
            HeadersSyncState::TipSynced(now.saturating_add(avg_interval.saturating_mul(1000)));
    }

    fn started(&self) -> bool {
        matches!(self.headers_sync_state, HeadersSyncState::Started)
    }

    fn started_or_tip_synced(&self) -> bool {
        matches!(
            self.headers_sync_state,
            HeadersSyncState::Started | HeadersSyncState::TipSynced(_)
        )
    }
}

#[derive(Default, Clone, Debug)]
enum HeadersSyncState {
    #[default]
    Initialized,
    SyncProtocolConnected,
    Started,
    Suspend(u64), // suspend headers sync until this timestamp (milliseconds since unix epoch)
    TipSynced(u64), // already synced to the end, not as the sync target for the time being, until the pause time is exceeded
}

#[derive(Clone, Default, Debug, Copy)]
pub struct PeerFlags {
    pub is_outbound: bool,
    pub is_protect: bool,
    pub is_whitelist: bool,
    pub is_2023edition: bool,
}

#[derive(Clone, Default, Debug, Copy)]
pub struct HeadersSyncController {
    // The timestamp when sync started
    pub(crate) started_ts: u64,
    // The timestamp of better tip header when sync started
    pub(crate) started_tip_ts: u64,

    // The timestamp when the process last updated
    pub(crate) last_updated_ts: u64,
    // The timestamp of better tip header when the process last updated
    pub(crate) last_updated_tip_ts: u64,

    pub(crate) is_close_to_the_end: bool,
}

impl HeadersSyncController {
    #[cfg(test)]
    pub(crate) fn new(
        started_ts: u64,
        started_tip_ts: u64,
        last_updated_ts: u64,
        last_updated_tip_ts: u64,
        is_close_to_the_end: bool,
    ) -> Self {
        Self {
            started_ts,
            started_tip_ts,
            last_updated_ts,
            last_updated_tip_ts,
            is_close_to_the_end,
        }
    }

    pub(crate) fn from_header(better_tip_header: &HeaderIndexView) -> Self {
        let started_ts = unix_time_as_millis();
        let started_tip_ts = better_tip_header.timestamp();
        Self {
            started_ts,
            started_tip_ts,
            last_updated_ts: started_ts,
            last_updated_tip_ts: started_tip_ts,
            is_close_to_the_end: false,
        }
    }

    // https://github.com/rust-lang/rust-clippy/pull/8738
    // wrong_self_convention allows is_* to take &mut self
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn is_timeout(&mut self, now_tip_ts: u64, now: u64) -> Option<bool> {
        let inspect_window = HEADERS_DOWNLOAD_INSPECT_WINDOW;
        let expected_headers_per_sec = HEADERS_DOWNLOAD_HEADERS_PER_SECOND;
        let tolerable_bias = HEADERS_DOWNLOAD_TOLERABLE_BIAS_FOR_SINGLE_SAMPLE;

        let expected_before_finished = now.saturating_sub(now_tip_ts);

        trace!("headers-sync: better tip ts {}; now {}", now_tip_ts, now);

        if self.is_close_to_the_end {
            let expected_in_base_time =
                expected_headers_per_sec * inspect_window * POW_INTERVAL / 1000;
            if expected_before_finished > expected_in_base_time {
                self.started_ts = now;
                self.started_tip_ts = now_tip_ts;
                self.last_updated_ts = now;
                self.last_updated_tip_ts = now_tip_ts;
                self.is_close_to_the_end = false;
                // if the node is behind the estimated tip header too much, sync again;
                trace!(
                    "headers-sync: send GetHeaders again since we are significantly behind the tip"
                );
                None
            } else {
                // ignore timeout because the tip already almost reach the real time;
                // we can sync to the estimated tip in 1 inspect window by the slowest speed that we can accept.
                Some(false)
            }
        } else if expected_before_finished < inspect_window {
            self.is_close_to_the_end = true;
            trace!("headers-sync: ignore timeout because the tip almost reaches the real time");
            Some(false)
        } else {
            let spent_since_last_updated = now.saturating_sub(self.last_updated_ts);

            if spent_since_last_updated < inspect_window {
                // ignore timeout because the time spent since last updated is not enough as a sample
                Some(false)
            } else {
                let synced_since_last_updated = now_tip_ts.saturating_sub(self.last_updated_tip_ts);
                let expected_since_last_updated =
                    expected_headers_per_sec * spent_since_last_updated * POW_INTERVAL / 1000;

                if synced_since_last_updated < expected_since_last_updated / tolerable_bias {
                    // if instantaneous speed is too slow, we don't care the global average speed
                    trace!("headers-sync: the instantaneous speed is too slow");
                    Some(true)
                } else {
                    self.last_updated_ts = now;
                    self.last_updated_tip_ts = now_tip_ts;

                    if synced_since_last_updated > expected_since_last_updated {
                        trace!("headers-sync: the instantaneous speed is acceptable");
                        Some(false)
                    } else {
                        // tolerate more bias for instantaneous speed, we will check the global average speed
                        let spent_since_started = now.saturating_sub(self.started_ts);
                        let synced_since_started = now_tip_ts.saturating_sub(self.started_tip_ts);

                        let expected_since_started =
                            expected_headers_per_sec * spent_since_started * POW_INTERVAL / 1000;

                        if synced_since_started < expected_since_started {
                            // the global average speed is too slow
                            trace!(
                                "headers-sync: both the global average speed and the instantaneous speed \
                                are slower than expected"
                            );
                            Some(true)
                        } else {
                            trace!("headers-sync: the global average speed is acceptable");
                            Some(false)
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, Default, Debug)]
pub struct PeerState {
    pub headers_sync_controller: Option<HeadersSyncController>,
    pub peer_flags: PeerFlags,
    pub chain_sync: ChainSyncState,
    // The best known block we know this peer has announced
    pub best_known_header: Option<HeaderIndex>,
    // The last block we both stored
    pub last_common_header: Option<BlockNumberAndHash>,
    // use on ibd concurrent block download
    // save `get_headers` locator hashes here
    pub unknown_header_list: Vec<Byte32>,
}

impl PeerState {
    pub fn new(peer_flags: PeerFlags) -> PeerState {
        PeerState {
            headers_sync_controller: None,
            peer_flags,
            chain_sync: ChainSyncState::default(),
            best_known_header: None,
            last_common_header: None,
            unknown_header_list: Vec::new(),
        }
    }

    pub fn can_start_sync(&self, now: u64, ibd: bool) -> bool {
        // only sync with protect/whitelist peer in IBD
        ((self.peer_flags.is_protect || self.peer_flags.is_whitelist) || !ibd)
            && self.chain_sync.can_start_sync(now)
    }

    pub fn start_sync(&mut self, headers_sync_controller: HeadersSyncController) {
        self.chain_sync.start();
        self.headers_sync_controller = Some(headers_sync_controller);
    }

    fn suspend_sync(&mut self, suspend_time: u64) {
        let now = unix_time_as_millis();
        self.chain_sync.suspend(now.saturating_add(suspend_time));
        self.headers_sync_controller = None;
    }

    fn tip_synced(&mut self) {
        self.chain_sync.tip_synced();
        self.headers_sync_controller = None;
    }

    pub(crate) fn sync_started(&self) -> bool {
        self.chain_sync.started()
    }

    pub(crate) fn started_or_tip_synced(&self) -> bool {
        self.chain_sync.started_or_tip_synced()
    }

    pub(crate) fn sync_connected(&mut self) {
        self.chain_sync.connected()
    }
}

pub struct TtlFilter<T> {
    inner: LruCache<T, u64>,
    ttl: u64,
}

impl<T: Eq + Hash + Clone> Default for TtlFilter<T> {
    fn default() -> Self {
        TtlFilter::new(FILTER_SIZE, FILTER_TTL)
    }
}

impl<T: Eq + Hash + Clone> TtlFilter<T> {
    pub fn new(size: usize, ttl: u64) -> Self {
        Self {
            inner: LruCache::new(size),
            ttl,
        }
    }

    pub fn contains(&self, item: &T) -> bool {
        self.inner.contains(item)
    }

    pub fn insert(&mut self, item: T) -> bool {
        let now = ckb_systemtime::unix_time().as_secs();
        self.inner.put(item, now).is_none()
    }

    pub fn remove(&mut self, item: &T) -> bool {
        self.inner.pop(item).is_some()
    }

    /// Removes expired items.
    pub fn remove_expired(&mut self) {
        let now = ckb_systemtime::unix_time().as_secs();
        let expired_keys: Vec<T> = self
            .inner
            .iter()
            .filter_map(|(key, time)| {
                if now.saturating_sub(*time) > self.ttl {
                    Some(key)
                } else {
                    None
                }
            })
            .cloned()
            .collect();

        for k in expired_keys {
            self.remove(&k);
        }
    }
}

#[derive(Default)]
pub struct Peers {
    pub state: DashMap<PeerIndex, PeerState>,
    pub n_sync_started: AtomicUsize,
    pub n_protected_outbound_peers: AtomicUsize,
}

#[derive(Debug, Clone)]
pub struct InflightState {
    pub(crate) peer: PeerIndex,
    pub(crate) timestamp: u64,
}

impl InflightState {
    fn new(peer: PeerIndex, timestamp: u64) -> Self {
        Self { peer, timestamp }
    }
}

enum TimeQuantile {
    MinToFast,
    FastToNormal,
    NormalToUpper,
    UpperToMax,
}

/// Using 512 blocks as a period, dynamically adjust the scheduler's time standard
/// Divided into three time periods, including:
///
/// | fast | normal | penalty | double penalty |
///
/// The dividing line is, 1/3 position, 4/5 position, 1/10 position.
///
/// There is 14/30 normal area, 1/10 penalty area, 1/10 double penalty area, 1/3 accelerated reward area.
///
/// Most of the nodes that fall in the normal and accelerated reward area will be retained,
/// while most of the nodes that fall in the normal and penalty zones will be slowly eliminated
///
/// The purpose of dynamic tuning is to reduce the consumption problem of sync networks
/// by retaining the vast majority of nodes with stable communications and
/// cleaning up nodes with significantly lower response times than a certain level
#[derive(Clone)]
struct TimeAnalyzer {
    trace: [u64; TIME_TRACE_SIZE],
    index: usize,
    fast_time: u64,
    normal_time: u64,
    low_time: u64,
}

impl fmt::Debug for TimeAnalyzer {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.debug_struct("TimeAnalyzer")
            .field("fast_time", &self.fast_time)
            .field("normal_time", &self.normal_time)
            .field("low_time", &self.low_time)
            .finish()
    }
}

impl Default for TimeAnalyzer {
    fn default() -> Self {
        // Block max size about 700k, Under 10m/s bandwidth it may cost 1s to response
        Self {
            trace: [0; TIME_TRACE_SIZE],
            index: 0,
            fast_time: 1000,
            normal_time: 1250,
            low_time: 1500,
        }
    }
}

impl TimeAnalyzer {
    fn push_time(&mut self, time: u64) -> TimeQuantile {
        if self.index < TIME_TRACE_SIZE {
            self.trace[self.index] = time;
            self.index += 1;
        } else {
            self.trace.sort_unstable();
            self.fast_time = (self.fast_time.saturating_add(self.trace[FAST_INDEX])) >> 1;
            self.normal_time = (self.normal_time.saturating_add(self.trace[NORMAL_INDEX])) >> 1;
            self.low_time = (self.low_time.saturating_add(self.trace[LOW_INDEX])) >> 1;
            self.trace[0] = time;
            self.index = 1;
        }

        if time <= self.fast_time {
            TimeQuantile::MinToFast
        } else if time <= self.normal_time {
            TimeQuantile::FastToNormal
        } else if time > self.low_time {
            TimeQuantile::UpperToMax
        } else {
            TimeQuantile::NormalToUpper
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadScheduler {
    task_count: usize,
    timeout_count: usize,
    hashes: HashSet<BlockNumberAndHash>,
}

impl Default for DownloadScheduler {
    fn default() -> Self {
        Self {
            hashes: HashSet::default(),
            task_count: INIT_BLOCKS_IN_TRANSIT_PER_PEER,
            timeout_count: 0,
        }
    }
}

impl DownloadScheduler {
    fn inflight_count(&self) -> usize {
        self.hashes.len()
    }

    fn can_fetch(&self) -> usize {
        self.task_count.saturating_sub(self.hashes.len())
    }

    pub(crate) const fn task_count(&self) -> usize {
        self.task_count
    }

    fn increase(&mut self, num: usize) {
        if self.task_count < MAX_BLOCKS_IN_TRANSIT_PER_PEER {
            self.task_count = ::std::cmp::min(
                self.task_count.saturating_add(num),
                MAX_BLOCKS_IN_TRANSIT_PER_PEER,
            )
        }
    }

    fn decrease(&mut self, num: usize) {
        self.timeout_count = self.task_count.saturating_add(num);
        if self.timeout_count > 2 {
            self.task_count = self.task_count.saturating_sub(1);
            self.timeout_count = 0;
        }
    }

    fn punish(&mut self, exp: usize) {
        self.task_count >>= exp
    }
}

#[derive(Clone, Default)]
pub(crate) struct DownloadClock {
    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    simulation: Option<(u64, tokio::time::Instant, tokio::runtime::Handle)>,
}

impl DownloadClock {
    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    pub(crate) fn simulated(base_ms: u64) -> Self {
        Self {
            simulation: Some((
                base_ms,
                tokio::time::Instant::now(),
                tokio::runtime::Handle::current(),
            )),
        }
    }

    pub(crate) fn now_millis(&self) -> u64 {
        #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
        if let Some((base, start, runtime)) = &self.simulation {
            // BlockDownload runs on an OS thread. Read the same virtual time
            // there as in the host task that prunes outstanding requests.
            let _guard = runtime.enter();
            return base.saturating_add(start.elapsed().as_millis().try_into().unwrap_or(u64::MAX));
        }
        unix_time_as_millis()
    }
}

#[derive(Clone)]
pub struct InflightBlocks {
    pub(crate) download_schedulers: HashMap<PeerIndex, DownloadScheduler>,
    inflight_states: BTreeMap<BlockNumberAndHash, InflightState>,
    pub(crate) trace_number: HashMap<BlockNumberAndHash, u64>,
    pub(crate) restart_number: BlockNumber,
    time_analyzer: TimeAnalyzer,
    pub(crate) adjustment: bool,
    pub(crate) protect_num: usize,
    clock: DownloadClock,
}

impl Default for InflightBlocks {
    fn default() -> Self {
        InflightBlocks {
            download_schedulers: HashMap::default(),
            inflight_states: BTreeMap::default(),
            trace_number: HashMap::default(),
            restart_number: 0,
            time_analyzer: TimeAnalyzer::default(),
            adjustment: true,
            protect_num: MAX_OUTBOUND_PEERS_TO_PROTECT_FROM_DISCONNECT,
            clock: DownloadClock::default(),
        }
    }
}

struct DebugHashSet<'a>(&'a HashSet<BlockNumberAndHash>);

impl<'a> fmt::Debug for DebugHashSet<'a> {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.debug_set()
            .entries(self.0.iter().map(|h| format!("{}, {}", h.number, h.hash)))
            .finish()
    }
}

impl fmt::Debug for InflightBlocks {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.debug_map()
            .entries(
                self.download_schedulers
                    .iter()
                    .map(|(k, v)| (k, DebugHashSet(&v.hashes))),
            )
            .finish()?;
        fmt.debug_map()
            .entries(
                self.inflight_states
                    .iter()
                    .map(|(k, v)| (format!("{}, {}", k.number, k.hash), v)),
            )
            .finish()?;
        self.time_analyzer.fmt(fmt)
    }
}

impl InflightBlocks {
    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    pub(crate) fn use_simulation_time(&mut self, unix_time: u64) {
        assert!(
            self.inflight_states.is_empty(),
            "set simulation time before creating requests"
        );
        self.clock = DownloadClock::simulated(unix_time);
    }

    pub fn blocks_iter(&self) -> impl Iterator<Item = (&PeerIndex, &HashSet<BlockNumberAndHash>)> {
        self.download_schedulers.iter().map(|(k, v)| (k, &v.hashes))
    }

    pub fn total_inflight_count(&self) -> usize {
        self.inflight_states.len()
    }

    pub fn division_point(&self) -> (u64, u64, u64) {
        (
            self.time_analyzer.fast_time,
            self.time_analyzer.normal_time,
            self.time_analyzer.low_time,
        )
    }

    pub fn peer_inflight_count(&self, peer: PeerIndex) -> usize {
        self.download_schedulers
            .get(&peer)
            .map(DownloadScheduler::inflight_count)
            .unwrap_or(0)
    }

    pub fn peer_can_fetch_count(&self, peer: PeerIndex) -> usize {
        self.download_schedulers.get(&peer).map_or(
            INIT_BLOCKS_IN_TRANSIT_PER_PEER,
            DownloadScheduler::can_fetch,
        )
    }

    pub fn inflight_block_by_peer(&self, peer: PeerIndex) -> Option<&HashSet<BlockNumberAndHash>> {
        self.download_schedulers.get(&peer).map(|d| &d.hashes)
    }

    pub fn inflight_state_by_block(&self, block: &BlockNumberAndHash) -> Option<&InflightState> {
        self.inflight_states.get(block)
    }

    /// Return the last request timestamp for a simulated in-flight block.
    #[cfg(all(feature = "simulation", not(target_family = "wasm")))]
    pub fn simulation_request_time(&self, block: &BlockNumberAndHash) -> Option<u64> {
        self.inflight_states.get(block).map(|state| state.timestamp)
    }

    pub fn mark_slow_block(&mut self, tip: BlockNumber) {
        let now = self.clock.now_millis();
        for key in self.inflight_states.keys() {
            if key.number > tip + 1 {
                break;
            }
            self.trace_number.entry(key.clone()).or_insert(now);
        }
    }

    pub fn prune(&mut self, tip: BlockNumber) -> HashSet<PeerIndex> {
        let now = self.clock.now_millis();
        let mut disconnect_list = HashSet::new();
        // Since statistics are currently disturbed by the processing block time, when the number
        // of transactions increases, the node will be accidentally evicted.
        //
        // Especially on machines with poor CPU performance, the node connection will be frequently
        // disconnected due to statistics.
        //
        // In order to protect the decentralization of the network and ensure the survival of low-performance
        // nodes, the penalty mechanism will be closed when the number of download nodes is less than the number of protected nodes
        let should_punish = self.download_schedulers.len() > self.protect_num;
        let adjustment = self.adjustment;

        let trace = &mut self.trace_number;
        let download_schedulers = &mut self.download_schedulers;
        let states = &mut self.inflight_states;

        let mut remove_key = Vec::new();
        // Since this is a btreemap, with the data already sorted,
        // we don't have to worry about missing points, and we don't need to
        // iterate through all the data each time, just check within tip + 20,
        // with the checkpoint marking possible blocking points, it's enough
        let end = tip.saturating_add(20);
        for (key, value) in states.iter() {
            if key.number > end {
                break;
            }
            if now.saturating_sub(value.timestamp) > BLOCK_DOWNLOAD_TIMEOUT {
                if let Some(set) = download_schedulers.get_mut(&value.peer) {
                    set.hashes.remove(key);
                    if should_punish && adjustment {
                        set.punish(2);
                    }
                };
                if !trace.is_empty() {
                    trace.remove(key);
                }
                remove_key.push(key.clone());
                debug!(
                    "prune: remove InflightState: remove {}-{} from {}",
                    key.number, key.hash, value.peer
                );

                if let Some(metrics) = ckb_metrics::handle() {
                    metrics.ckb_inflight_timeout_count.inc();
                }
            }
        }

        for key in remove_key {
            states.remove(&key);
        }

        download_schedulers.retain(|k, v| {
            // task number zero means this peer's response is very slow
            if v.task_count == 0 {
                disconnect_list.insert(*k);
                false
            } else {
                true
            }
        });
        shrink_to_fit!(download_schedulers, SHRINK_THRESHOLD);

        if self.restart_number != 0 && tip + 1 > self.restart_number {
            self.restart_number = 0;
        }

        // Since each environment is different, the policy here must also be dynamically adjusted
        // according to the current environment, and a low-level limit is given here, since frequent
        // restarting of a task consumes more than a low-level limit
        let timeout_limit = self.time_analyzer.low_time;

        let restart_number = &mut self.restart_number;
        trace.retain(|key, time| {
            // In the normal state, trace will always empty
            //
            // When the inflight request reaches the checkpoint(inflight > tip + 512),
            // it means that there is an anomaly in the sync less than tip + 1, i.e. some nodes are stuck,
            // at which point it will be recorded as the timestamp at that time.
            //
            // If the time exceeds low time limit, delete the task and halve the number of
            // executable tasks for the corresponding node
            if now > timeout_limit + *time {
                if let Some(state) = states.remove(key)
                    && let Some(d) = download_schedulers.get_mut(&state.peer)
                {
                    if should_punish && adjustment {
                        d.punish(1);
                    }
                    d.hashes.remove(key);
                    debug!(
                        "prune: remove download_schedulers: remove {}-{} from {}",
                        key.number, key.hash, state.peer
                    );
                };

                if key.number > *restart_number {
                    *restart_number = key.number;
                }
                return false;
            }
            true
        });
        shrink_to_fit!(trace, SHRINK_THRESHOLD);

        disconnect_list
    }

    pub fn insert(&mut self, peer: PeerIndex, block: BlockNumberAndHash) -> bool {
        let state = self.inflight_states.entry(block.clone());
        match state {
            Entry::Occupied(_entry) => return false,
            Entry::Vacant(entry) => entry.insert(InflightState::new(peer, self.clock.now_millis())),
        };

        if self.restart_number >= block.number {
            // All new requests smaller than restart_number mean that they are cleaned up and
            // cannot be immediately marked as cleaned up again.
            self.trace_number
                .insert(block.clone(), self.clock.now_millis());
        }

        let download_scheduler = self.download_schedulers.entry(peer).or_default();
        download_scheduler.hashes.insert(block)
    }

    pub fn remove_by_peer(&mut self, peer: PeerIndex) -> usize {
        let trace = &mut self.trace_number;
        let state = &mut self.inflight_states;

        self.download_schedulers
            .remove(&peer)
            .map(|blocks| {
                let blocks_count = blocks.hashes.iter().len();
                for block in blocks.hashes {
                    state.remove(&block);
                    if !trace.is_empty() {
                        trace.remove(&block);
                    }
                }
                blocks_count
            })
            .unwrap_or_default()
    }

    pub fn remove_by_block(&mut self, block: BlockNumberAndHash) -> bool {
        let should_punish = self.download_schedulers.len() > self.protect_num;
        let download_schedulers = &mut self.download_schedulers;
        let trace = &mut self.trace_number;
        let time_analyzer = &mut self.time_analyzer;
        let adjustment = self.adjustment;
        self.inflight_states
            .remove(&block)
            .map(|state| {
                let elapsed = self.clock.now_millis().saturating_sub(state.timestamp);
                if let Some(set) = download_schedulers.get_mut(&state.peer) {
                    set.hashes.remove(&block);
                    if adjustment {
                        match time_analyzer.push_time(elapsed) {
                            TimeQuantile::MinToFast => set.increase(2),
                            TimeQuantile::FastToNormal => set.increase(1),
                            TimeQuantile::NormalToUpper => {
                                if should_punish {
                                    set.decrease(1)
                                }
                            }
                            TimeQuantile::UpperToMax => {
                                if should_punish {
                                    set.decrease(2)
                                }
                            }
                        }
                    }
                    if !trace.is_empty() {
                        trace.remove(&block);
                    }
                };
            })
            .is_some()
    }
}

impl Peers {
    pub fn sync_connected(
        &self,
        peer: PeerIndex,
        is_outbound: bool,
        is_whitelist: bool,
        is_2023edition: bool,
    ) {
        let protect_outbound = is_outbound
            && self
                .n_protected_outbound_peers
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |x| {
                    if x < MAX_OUTBOUND_PEERS_TO_PROTECT_FROM_DISCONNECT {
                        Some(x + 1)
                    } else {
                        None
                    }
                })
                .is_ok();

        let peer_flags = PeerFlags {
            is_outbound,
            is_whitelist,
            is_2023edition,
            is_protect: protect_outbound,
        };
        self.state
            .entry(peer)
            .and_modify(|state| {
                state.peer_flags = peer_flags;
                state.sync_connected();
            })
            .or_insert_with(|| {
                let mut state = PeerState::new(peer_flags);
                state.sync_connected();
                state
            });
    }

    pub fn relay_connected(&self, peer: PeerIndex) {
        self.state
            .entry(peer)
            .or_insert_with(|| PeerState::new(PeerFlags::default()));
    }

    pub fn get_best_known_header(&self, pi: PeerIndex) -> Option<HeaderIndex> {
        self.state
            .get(&pi)
            .and_then(|peer_state| peer_state.best_known_header.clone())
    }

    pub fn may_set_best_known_header(&self, peer: PeerIndex, header_index: HeaderIndex) {
        if let Some(mut peer_state) = self.state.get_mut(&peer) {
            if let Some(ref known) = peer_state.best_known_header {
                if header_index.is_better_chain(known) {
                    peer_state.best_known_header = Some(header_index);
                }
            } else {
                peer_state.best_known_header = Some(header_index);
            }
        }
    }

    pub fn get_last_common_header(&self, pi: PeerIndex) -> Option<BlockNumberAndHash> {
        self.state
            .get(&pi)
            .and_then(|peer_state| peer_state.last_common_header.clone())
    }

    pub fn set_last_common_header(&self, pi: PeerIndex, header: BlockNumberAndHash) {
        self.state
            .entry(pi)
            .and_modify(|peer_state| peer_state.last_common_header = Some(header));
    }

    pub fn getheaders_received(&self, _peer: PeerIndex) {
        // TODO:
    }

    pub fn disconnected(&self, peer: PeerIndex) {
        if let Some(peer_state) = self.state.remove(&peer).map(|(_, peer_state)| peer_state) {
            if peer_state.sync_started() {
                // It shouldn't happen
                // fetch_sub wraps around on overflow, we still check manually
                // panic here to prevent some bug be hidden silently.
                assert_ne!(
                    self.n_sync_started.fetch_sub(1, Ordering::AcqRel),
                    0,
                    "n_sync_started overflow when disconnects"
                );
            }

            // Protection node disconnected
            if peer_state.peer_flags.is_protect {
                assert_ne!(
                    self.n_protected_outbound_peers
                        .fetch_sub(1, Ordering::AcqRel),
                    0,
                    "n_protected_outbound_peers overflow when disconnects"
                );
            }
        }
    }

    pub fn insert_unknown_header_hash(&self, peer: PeerIndex, hash: Byte32) {
        self.state
            .entry(peer)
            .and_modify(|state| state.unknown_header_list.push(hash));
    }

    pub fn unknown_header_list_is_empty(&self, peer: PeerIndex) -> bool {
        self.state
            .get(&peer)
            .map(|state| state.unknown_header_list.is_empty())
            .unwrap_or(true)
    }

    pub fn clear_unknown_list(&self) {
        self.state.iter_mut().for_each(|mut state| {
            if !state.unknown_header_list.is_empty() {
                state.unknown_header_list.clear()
            }
        })
    }

    pub fn get_best_known_less_than_tip_and_unknown_empty(
        &self,
        tip: BlockNumber,
    ) -> Vec<PeerIndex> {
        self.state
            .iter()
            .filter_map(|kv_pair| {
                let (peer_index, state) = kv_pair.pair();
                if !state.unknown_header_list.is_empty() {
                    return None;
                }
                if let Some(ref header) = state.best_known_header
                    && header.number() < tip
                {
                    return Some(*peer_index);
                }
                None
            })
            .collect()
    }

    pub fn take_unknown_last(&self, peer: PeerIndex) -> Option<Byte32> {
        self.state
            .get_mut(&peer)
            .and_then(|mut state| state.unknown_header_list.pop())
    }

    pub fn get_flag(&self, peer: PeerIndex) -> Option<PeerFlags> {
        self.state.get(&peer).map(|state| state.peer_flags)
    }
}

/// The pending compact block and requested missing indexes recorded for one peer.
///
/// The compact block is stored per peer because different peers may announce
/// different layouts (short-ids and prefilled transactions) for the same block
/// hash. The recorded indexes are only meaningful for the layout that produced
/// them, so keep them together with that layout.
pub(crate) struct PendingCompactBlock {
    pub(crate) requested_at: u64,
    pub(crate) compact_block: packed::CompactBlock,
    pub(crate) missing_transactions: Box<[u32]>,
    pub(crate) missing_uncles: Box<[u32]>,
    bytes: usize,
    _bytes: tokio::sync::OwnedSemaphorePermit,
}

impl PendingCompactBlock {
    fn estimated_bytes(compact_block: &packed::CompactBlock) -> usize {
        // Retries can request every short ID and uncle. Charge each layout once
        // for those indexes, and release the reservation when the record drops.
        let indexes =
            compact_block.as_reader().short_ids().len() + compact_block.as_reader().uncles().len();
        compact_block.as_slice().len() + size_of::<Self>() + indexes * size_of::<u32>()
    }

    fn try_new(
        budget: &Arc<tokio::sync::Semaphore>,
        compact_block: packed::CompactBlock,
        missing_transactions: Vec<u32>,
        missing_uncles: Vec<u32>,
    ) -> Option<Self> {
        let bytes = Self::estimated_bytes(&compact_block);
        let permit = Arc::clone(budget)
            .try_acquire_many_owned(bytes.try_into().ok()?)
            .ok()?;
        Some(Self {
            requested_at: unix_time_as_millis(),
            compact_block,
            missing_transactions: missing_transactions.into_boxed_slice(),
            missing_uncles: missing_uncles.into_boxed_slice(),
            bytes,
            _bytes: permit,
        })
    }

    pub(crate) fn request(&self, block_hash: Byte32) -> packed::RelayMessage {
        let request = packed::GetBlockTransactions::new_builder()
            .block_hash(block_hash)
            .indexes(&*self.missing_transactions)
            .uncle_indexes(&*self.missing_uncles)
            .build();
        packed::RelayMessage::new_builder().set(request).build()
    }
}

// <CompactBlockHash, (<PeerIndex, PendingCompactBlock>, timestamp)>
pub(crate) type PendingCompactBlockMap =
    HashMap<Byte32, (HashMap<PeerIndex, Arc<PendingCompactBlock>>, u64)>;

/// Sync state shared between sync and relayer protocol
#[derive(Clone)]
pub struct SyncShared {
    shared: Shared,
    state: Arc<SyncState>,
    #[cfg(all(test, not(target_family = "wasm")))]
    controlled_blocks: Arc<Mutex<Option<Vec<RemoteBlock>>>>,
}

impl SyncShared {
    /// Create a SyncShared
    pub fn new(
        shared: Shared,
        sync_config: SyncConfig,
        tx_relay_receiver: Receiver<TxVerificationResult>,
    ) -> SyncShared {
        let (total_difficulty, header) = {
            let snapshot = shared.snapshot();
            (
                snapshot.total_difficulty().to_owned(),
                snapshot.tip_header().to_owned(),
            )
        };
        let shared_best_header = RwLock::new((header, total_difficulty).into());
        info!(
            "header_map.memory_limit {}",
            sync_config.header_map.memory_limit
        );

        let state = SyncState {
            shared_best_header,
            tx_filter: Mutex::new(TtlFilter::default()),
            unknown_tx_hashes: Mutex::new(KeyedPriorityQueue::new()),
            tx_fallback_peers: Mutex::new(LruCache::new(MAX_UNKNOWN_TX_HASHES_SIZE)),
            rejected_tx_variants: Mutex::new(LruCache::new(MAX_REJECTED_TX_VARIANTS_HASHES)),
            peers: Peers::default(),
            pending_get_block_proposals: DashMap::new(),
            pending_compact_bytes: Arc::new(tokio::sync::Semaphore::new(PENDING_COMPACT_BYTES)),
            pending_compact_blocks: tokio::sync::Mutex::new(HashMap::default()),
            inflight_proposals: DashMap::new(),
            inflight_blocks: RwLock::new(InflightBlocks::default()),
            pending_get_headers: RwLock::new(LruCache::new(GET_HEADERS_CACHE_SIZE)),
            tx_relay_receiver,
            min_chain_work: sync_config.min_chain_work,
            #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
            simulation_clock: std::sync::atomic::AtomicBool::new(false),
        };

        SyncShared {
            shared,
            state: Arc::new(state),
            #[cfg(all(test, not(target_family = "wasm")))]
            controlled_blocks: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn use_controlled_block_processing(&self) {
        let mut blocks = self.controlled_blocks.lock();
        assert!(
            blocks.is_none(),
            "controlled block processing already enabled"
        );
        *blocks = Some(Vec::new());
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn take_ready_controlled_block(&self) -> Option<RemoteBlock> {
        let mut blocks = self.controlled_blocks.lock();
        let blocks = blocks.as_mut()?;
        let index = blocks.iter().position(|block| {
            self.shared
                .store()
                .get_block(&block.block.header().parent_hash())
                .is_some()
        })?;
        Some(blocks.remove(index))
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn controlled_block_count(&self) -> usize {
        self.controlled_blocks.lock().as_ref().map_or(0, Vec::len)
    }

    /// Shared chain db/config
    pub fn shared(&self) -> &Shared {
        &self.shared
    }

    /// Get snapshot with current chain
    pub fn active_chain(&self) -> ActiveChain {
        ActiveChain {
            sync_shared: self.clone(),
            snapshot: Arc::clone(&self.shared.snapshot()),
        }
    }

    /// Get chain store
    pub fn store(&self) -> &ChainDB {
        self.shared.store()
    }

    /// Get sync state
    pub fn state(&self) -> &SyncState {
        &self.state
    }

    /// Configure clocks on the simulated Tokio runtime before creating requests.
    /// In-flight timestamps use their own epoch. The download worker inherits
    /// the host's Unix time when it starts.
    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    pub fn use_simulation_clock(&self, inflight_epoch_ms: u64) {
        self.state.use_simulation_clock();
        self.state
            .write_inflight_blocks()
            .use_simulation_time(inflight_epoch_ms);
    }

    /// Get consensus config
    pub fn consensus(&self) -> &Consensus {
        self.shared.consensus()
    }

    // Only used by unit test
    // Blocking insert a new block, return the verify result
    #[cfg(test)]
    pub(crate) fn blocking_insert_new_block(
        &self,
        chain: &ChainController,
        block: Arc<core::BlockView>,
    ) -> VerifyResult {
        chain.blocking_process_block(block)
    }

    pub(crate) async fn track_pending_compact_block(
        &self,
        hash: &Byte32,
        peer: PeerIndex,
        compact_block: packed::CompactBlock,
        missing_transactions: Vec<u32>,
        missing_uncles: Vec<u32>,
    ) -> Option<packed::RelayMessage> {
        let mut pending = self.state.pending_compact_blocks().await;
        // Full-block sync may have received this block during reconstruction.
        if !self.needs_block_body(hash)
            || pending
                .get(hash)
                .is_some_and(|(peers, _)| peers.contains_key(&peer))
        {
            return None;
        }
        let peer_bytes: usize = pending
            .values()
            .filter_map(|(peers, _)| peers.get(&peer))
            .map(|record| record.bytes)
            .sum();
        if peer_bytes.saturating_add(PendingCompactBlock::estimated_bytes(&compact_block))
            > PENDING_COMPACT_BYTES_PER_PEER
        {
            return None;
        }
        let record = PendingCompactBlock::try_new(
            &self.state.pending_compact_bytes,
            compact_block,
            missing_transactions,
            missing_uncles,
        )?;
        let request = record.request(hash.clone());
        pending
            .entry(hash.clone())
            .or_insert_with(|| (HashMap::default(), record.requested_at))
            .0
            .insert(peer, Arc::new(record));
        Some(request)
    }

    pub(crate) fn needs_block_body(&self, hash: &Byte32) -> bool {
        matches!(
            self.shared.get_block_status(hash),
            BlockStatus::UNKNOWN | BlockStatus::HEADER_VALID
        )
    }

    pub(crate) fn accept_remote_block(&self, chain: &ChainController, remote_block: RemoteBlock) {
        {
            let entry = self
                .shared()
                .block_status_map()
                .entry(remote_block.block.header().hash());
            if let dashmap::mapref::entry::Entry::Vacant(entry) = entry {
                entry.insert(BlockStatus::BLOCK_RECEIVED);
            }
        }

        #[cfg(all(test, not(target_family = "wasm")))]
        {
            let mut blocks = self.controlled_blocks.lock();
            if let Some(blocks) = blocks.as_mut() {
                blocks.push(remote_block);
                return;
            }
        }
        chain.asynchronous_process_remote_block(remote_block)
    }

    /// Sync a new valid header, try insert to sync state
    // Update the header_map
    // Update the block_status_map
    // Update the shared_best_header if need
    // Update the peer's best_known_header
    //
    // Returns `None` when the parent header is no longer available. That can
    // happen when a concurrent orphan cleanup removes the parent view between
    // header verification and insertion, so callers should treat it as a
    // recoverable condition instead of panicking.
    #[must_use]
    pub fn insert_valid_header(&self, peer: PeerIndex, header: &core::HeaderView) -> Option<()> {
        let tip_number = self.active_chain().tip_number();
        let store_first = tip_number >= header.number();
        // We don't use header#parent_hash clone here because it will hold the arc counter of the SendHeaders message
        // which will cause the 2000 headers to be held in memory for a long time
        let parent_hash = Byte32::from_slice(header.data().raw().parent_hash().as_slice()).ok()?;
        let parent_header_index = self.get_header_index_view(&parent_hash, store_first)?;
        let mut header_view = HeaderIndexView::new(
            header.hash(),
            header.number(),
            header.epoch(),
            header.timestamp(),
            parent_hash,
            parent_header_index.total_difficulty() + header.difficulty(),
        );

        let snapshot = Arc::clone(&self.shared.snapshot());
        header_view.build_skip(
            tip_number,
            |hash, store_first| self.get_header_index_view(hash, store_first),
            |number, current| {
                // shortcut to return an ancestor block
                if current.number <= snapshot.tip_number() && snapshot.is_main_chain(&current.hash)
                {
                    snapshot
                        .get_block_hash(number)
                        .and_then(|hash| self.get_header_index_view(&hash, true))
                } else {
                    None
                }
            },
        );
        self.shared.header_map().insert(header_view.clone());
        self.state
            .peers()
            .may_set_best_known_header(peer, header_view.as_header_index());
        if header_view.number().is_multiple_of(10000) {
            info!(
                "inserted valid header: header {}-{}",
                header_view.number(),
                header_view.hash()
            );
        }
        self.state.may_set_shared_best_header(header_view);
        Some(())
    }

    pub(crate) fn get_header_index_view(
        &self,
        hash: &Byte32,
        store_first: bool,
    ) -> Option<HeaderIndexView> {
        let store = self.store();
        if store_first {
            store
                .get_block_header(hash)
                .and_then(|header| {
                    store
                        .get_block_ext(hash)
                        .map(|block_ext| (header, block_ext.total_difficulty).into())
                })
                .or_else(|| self.shared.header_map().get(hash))
        } else {
            self.shared.header_map().get(hash).or_else(|| {
                store.get_block_header(hash).and_then(|header| {
                    store
                        .get_block_ext(hash)
                        .map(|block_ext| (header, block_ext.total_difficulty).into())
                })
            })
        }
    }

    /// Check whether block has been inserted to chain store
    pub fn is_stored(&self, hash: &packed::Byte32) -> bool {
        let status = self.active_chain().get_block_status(hash);
        status.contains(BlockStatus::BLOCK_STORED)
    }

    /// Get epoch ext by block hash
    pub fn get_epoch_ext(&self, hash: &Byte32) -> Option<EpochExt> {
        self.store().get_block_epoch(hash)
    }

    /// Insert peer's unknown_header_list
    pub fn insert_peer_unknown_header_list(&self, pi: PeerIndex, header_list: Vec<Byte32>) {
        // update peer's unknown_header_list only once
        if self.state().peers.unknown_header_list_is_empty(pi) {
            // header list is an ordered list, sorted from highest to lowest,
            // so here you discard and exit early
            for hash in header_list {
                if let Some(header) = self.shared().header_map().get(&hash) {
                    self.state()
                        .peers
                        .may_set_best_known_header(pi, header.as_header_index());
                    break;
                } else {
                    self.state().peers.insert_unknown_header_hash(pi, hash)
                }
            }
        }
    }

    /// Return true when the block is that we have requested and received first time.
    pub fn new_block_received(&self, block: &core::BlockView) -> bool {
        if !self
            .state()
            .write_inflight_blocks()
            .remove_by_block((block.number(), block.hash()).into())
        {
            return false;
        }

        let status = self.active_chain().get_block_status(&block.hash());
        debug!(
            "new_block_received {}-{}, status: {:?}",
            block.number(),
            block.hash(),
            status
        );
        if !BlockStatus::HEADER_VALID.eq(&status) {
            return false;
        }

        if let dashmap::mapref::entry::Entry::Vacant(status) =
            self.shared().block_status_map().entry(block.hash())
        {
            status.insert(BlockStatus::BLOCK_RECEIVED);
            return true;
        }
        false
    }
}

impl HeaderFieldsProvider for SyncShared {
    fn get_header_fields(&self, hash: &Byte32) -> Option<HeaderFields> {
        self.shared
            .header_map()
            .get(hash)
            .map(|header| HeaderFields {
                hash: header.hash(),
                number: header.number(),
                epoch: header.epoch(),
                timestamp: header.timestamp(),
                parent_hash: header.parent_hash(),
            })
            .or_else(|| {
                self.store()
                    .get_block_header(hash)
                    .map(|header| HeaderFields {
                        hash: header.hash(),
                        number: header.number(),
                        epoch: header.epoch(),
                        timestamp: header.timestamp(),
                        parent_hash: header.parent_hash(),
                    })
            })
    }
}

#[derive(Eq, PartialEq, Clone)]
pub struct UnknownTxHashPriority {
    request_time: Instant,
    peers: Vec<PeerIndex>,
    requested: bool,
}

impl UnknownTxHashPriority {
    #[cfg(test)]
    pub(crate) fn for_test(peer: PeerIndex, request_time: Instant, requested: bool) -> Self {
        Self {
            request_time,
            peers: vec![peer],
            requested,
        }
    }

    pub(crate) fn new(peer_index: PeerIndex, request_time: Instant) -> Self {
        Self {
            request_time,
            peers: vec![peer_index],
            requested: false,
        }
    }

    pub fn should_request(&self, now: Instant) -> bool {
        self.next_request_at() < now
    }

    pub fn next_request_at(&self) -> Instant {
        if self.requested {
            self.request_time + RETRY_ASK_TX_TIMEOUT_INCREASE
        } else {
            self.request_time
        }
    }

    pub fn next_request_peer(&mut self) -> Option<PeerIndex> {
        self.next_request_peer_with_clock(Instant::now)
    }

    fn next_request_peer_with_clock(&mut self, now: impl FnOnce() -> Instant) -> Option<PeerIndex> {
        if self.requested {
            if self.peers.len() > 1 {
                self.request_time = now();
                self.peers.swap_remove(0);
                self.peers.first().cloned()
            } else {
                None
            }
        } else {
            self.request_time = now();
            self.requested = true;
            self.peers.first().cloned()
        }
    }

    pub fn push_peer(&mut self, peer_index: PeerIndex) {
        self.peers.push(peer_index);
    }

    pub fn requesting_peer(&self) -> Option<PeerIndex> {
        if self.requested {
            self.peers.first().cloned()
        } else {
            None
        }
    }

    pub fn other_peers(&self, exclude: PeerIndex) -> Vec<PeerIndex> {
        self.peers
            .iter()
            .copied()
            .filter(|&peer| peer != exclude)
            .collect()
    }

    /// Peers which announced the tx, except the one being requested
    pub fn fallback_peers(&self) -> Vec<PeerIndex> {
        self.peers.iter().skip(1).cloned().collect()
    }
}

impl Ord for UnknownTxHashPriority {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        self.next_request_at()
            .cmp(&other.next_request_at())
            .reverse()
    }
}

impl PartialOrd for UnknownTxHashPriority {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

// The number of tx hashes whose rejected witness variants are tracked
const MAX_REJECTED_TX_VARIANTS_HASHES: usize = 4096;
// After this many peers sent rejected witness variants of a tx hash, the hash stays known and is
// not requested again until it expires from the known filter.
const MAX_REJECTED_TX_VARIANTS_PER_HASH: usize = 8;

/// Witness variants of a tx hash that were rejected, and the peers which sent them
#[derive(Default)]
struct RejectedTxVariants {
    witness_hashes: Vec<Byte32>,
    peers: Vec<PeerIndex>,
}

pub struct SyncState {
    /* Status irrelevant to peers */
    shared_best_header: RwLock<HeaderIndexView>,
    tx_filter: Mutex<TtlFilter<Byte32>>,

    // The priority is ordering by timestamp (reversed), means do not ask the tx before this timestamp (timeout).
    unknown_tx_hashes: Mutex<KeyedPriorityQueue<Byte32, UnknownTxHashPriority>>,
    // Remote tx bodies under verification in the tx-pool, with the other peers that announced them.
    // Used to refetch a tx whose body was discarded as malformed. Announcements that arrive while
    // the body is verified are recorded too, because `tx_filter` already ignores them.
    tx_fallback_peers: Mutex<LruCache<Byte32, Vec<PeerIndex>>>,
    // Witness variants of a tx hash rejected for a witness dependent reason, such as a fee rate
    // too low for the size of their witnesses, with the peers which sent them. Other announcers
    // are asked for the tx again, but neither these peers nor these variants are processed again.
    rejected_tx_variants: Mutex<LruCache<Byte32, RejectedTxVariants>>,

    /* Status relevant to peers */
    peers: Peers,

    /* Cached items which we had received but not completely process */
    pending_get_block_proposals: DashMap<packed::ProposalShortId, HashSet<PeerIndex>>,
    pending_get_headers: RwLock<LruCache<(PeerIndex, Byte32, GetHeadersRequestKind), Instant>>,
    pending_compact_bytes: Arc<tokio::sync::Semaphore>,
    pending_compact_blocks: tokio::sync::Mutex<PendingCompactBlockMap>,

    /* In-flight items for which we request to peers, but not got the responses yet */
    inflight_proposals: DashMap<packed::ProposalShortId, BlockNumber>,
    inflight_blocks: RwLock<InflightBlocks>,

    /* cached for sending bulk */
    tx_relay_receiver: Receiver<TxVerificationResult>,
    min_chain_work: U256,
    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    simulation_clock: std::sync::atomic::AtomicBool,
}

impl SyncState {
    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    pub(crate) fn use_simulation_clock(&self) {
        let queued = self.unknown_tx_hashes.lock();
        assert!(
            queued.is_empty(),
            "set simulation clock before enqueueing transactions"
        );
        assert!(
            self.pending_get_headers.read().is_empty(),
            "set simulation clock before requesting headers"
        );
        self.simulation_clock.store(true, Ordering::Release);
    }

    #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
    pub(crate) fn simulation_clock_active(&self) -> bool {
        self.simulation_clock.load(Ordering::Acquire)
    }

    // Inspect without changing the LRU order or nesting the cache and peer locks.
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn getheaders_cooldowns(&self) -> Vec<(PeerIndex, Byte32, Duration)> {
        let now = self.protocol_clock_now();
        self.pending_get_headers
            .read()
            .iter()
            .map(|((peer, hash, _kind), sent)| {
                (
                    *peer,
                    hash.clone(),
                    GET_HEADERS_TIMEOUT.saturating_sub(now.saturating_duration_since(*sent)),
                )
            })
            .collect()
    }

    pub(crate) fn protocol_clock_now(&self) -> Instant {
        #[cfg(all(any(test, feature = "simulation"), not(target_family = "wasm")))]
        if self.simulation_clock.load(Ordering::Acquire) {
            return tokio::time::Instant::now().into_std();
        }
        Instant::now()
    }

    pub fn min_chain_work(&self) -> &U256 {
        &self.min_chain_work
    }

    pub fn min_chain_work_ready(&self) -> bool {
        self.shared_best_header
            .read()
            .is_better_than(&self.min_chain_work)
    }

    pub fn n_sync_started(&self) -> &AtomicUsize {
        &self.peers.n_sync_started
    }

    pub fn peers(&self) -> &Peers {
        &self.peers
    }

    pub fn compare_with_pending_compact(&self, hash: &Byte32, now: u64) -> bool {
        let pending = self.pending_compact_blocks.blocking_lock();
        Self::compare_pending_compact(&pending, hash, now)
    }

    pub(crate) fn compare_pending_compact(
        pending: &PendingCompactBlockMap,
        hash: &Byte32,
        now: u64,
    ) -> bool {
        // After compact block request 2s or pending is empty, sync can create tasks
        pending.is_empty()
            || pending
                .get(hash)
                .map(|(_, time)| now.saturating_sub(*time) > 2000)
                .unwrap_or(true)
    }

    pub(crate) async fn pending_compact_blocks(
        &self,
    ) -> tokio::sync::MutexGuard<'_, PendingCompactBlockMap> {
        self.pending_compact_blocks.lock().await
    }

    pub fn read_inflight_blocks(&self) -> RwLockReadGuard<'_, InflightBlocks> {
        self.inflight_blocks.read()
    }

    pub fn write_inflight_blocks(&self) -> RwLockWriteGuard<'_, InflightBlocks> {
        self.inflight_blocks.write()
    }

    pub fn take_relay_tx_verify_results(&self, limit: usize) -> Vec<TxVerificationResult> {
        let results = self.tx_relay_receiver.try_iter().take(limit).collect();
        self.update_relay_tx_verify_result_queue_size();
        results
    }

    /// Trim the pending verification results to `limit`, oldest first.
    ///
    /// Only the announcements of the trimmed results are dropped, their state changes are still
    /// applied: otherwise the hash of a discarded tx body would stay known and the tx would not be
    /// asked for again. Returns the number of dropped announcements.
    pub(crate) fn trim_relay_tx_verify_results(&self, limit: usize) -> usize {
        if self.tx_relay_receiver.len() <= limit {
            return 0;
        }
        let excess = self.tx_relay_receiver.len().saturating_sub(limit);
        let dropped = self
            .tx_relay_receiver
            .try_iter()
            .take(excess)
            .filter_map(|result| self.apply_relay_tx_verify_result(result))
            .count();
        self.update_relay_tx_verify_result_queue_size();
        dropped
    }

    /// Apply the state changes of a tx verification result.
    ///
    /// Returns the hash of a verified tx to announce, with the peer it was received from.
    pub(crate) fn apply_relay_tx_verify_result(
        &self,
        result: TxVerificationResult,
    ) -> Option<(Option<PeerIndex>, Byte32)> {
        match result {
            TxVerificationResult::Ok {
                original_peer,
                tx_hash,
            } => {
                self.remove_tx_fallback_peers(&tx_hash);
                if original_peer.is_none() {
                    // submitted through local rpc, it has not been marked as known on receiving
                    self.mark_as_known_tx(tx_hash.clone());
                }
                Some((original_peer, tx_hash))
            }
            TxVerificationResult::Reject { tx_hash } => {
                self.remove_tx_fallback_peers(&tx_hash);
                self.remove_from_known_txs(&tx_hash);
                None
            }
            TxVerificationResult::Refetch { tx_hash } => {
                self.refetch_tx(&tx_hash);
                None
            }
            TxVerificationResult::RejectVariant {
                tx_hash,
                witness_hash,
                peer,
            } => {
                self.reject_tx_variant(tx_hash, witness_hash, peer);
                None
            }
            TxVerificationResult::UnknownParents { peer, parents } => {
                let tx_hashes: Vec<_> = {
                    let mut tx_filter = self.tx_filter();
                    tx_filter.remove_expired();
                    parents
                        .into_iter()
                        .filter(|tx_hash| !tx_filter.contains(tx_hash))
                        .collect()
                };
                self.add_ask_for_txs(peer, tx_hashes);
                None
            }
        }
    }

    fn update_relay_tx_verify_result_queue_size(&self) {
        if let Some(metrics) = ckb_metrics::handle() {
            let queue_size = i64::try_from(self.tx_relay_receiver.len()).unwrap_or(i64::MAX);
            metrics
                .ckb_relay_tx_verify_result_queue_size
                .set(queue_size);
        }
    }

    pub fn shared_best_header(&self) -> HeaderIndexView {
        self.shared_best_header.read().to_owned()
    }

    pub fn shared_best_header_ref(&self) -> RwLockReadGuard<'_, HeaderIndexView> {
        self.shared_best_header.read()
    }

    pub fn may_set_shared_best_header(&self, header: HeaderIndexView) {
        let mut shared_best_header = self.shared_best_header.write();
        if !header.is_better_than(shared_best_header.total_difficulty()) {
            return;
        }

        if let Some(metrics) = ckb_metrics::handle() {
            metrics.ckb_shared_best_number.set(header.number() as i64);
        }
        *shared_best_header = header;
    }

    pub(crate) fn suspend_sync(&self, peer_state: &mut PeerState) {
        if peer_state.sync_started() {
            assert_ne!(
                self.peers.n_sync_started.fetch_sub(1, Ordering::AcqRel),
                0,
                "n_sync_started overflow when suspend_sync"
            );
        }
        peer_state.suspend_sync(SUSPEND_SYNC_TIME);
    }

    pub(crate) fn tip_synced(&self, peer_state: &mut PeerState) {
        if peer_state.sync_started() {
            assert_ne!(
                self.peers.n_sync_started.fetch_sub(1, Ordering::AcqRel),
                0,
                "n_sync_started overflow when tip_synced"
            );
        }
        peer_state.tip_synced();
    }

    pub fn mark_as_known_tx(&self, hash: Byte32) {
        self.mark_as_known_txs(iter::once(hash));
    }

    pub fn remove_from_known_txs(&self, hash: &Byte32) {
        self.tx_filter.lock().remove(hash);
    }

    /// Start tracking a remote tx body under verification, `peers` are its other announcers.
    pub fn add_tx_fallback_peers(&self, hash: Byte32, peers: Vec<PeerIndex>) {
        self.tx_fallback_peers.lock().put(hash, peers);
    }

    /// Record `peer` as an announcer of each tx in `hashes` whose body is under verification.
    pub fn add_tx_fallback_peer(&self, hashes: impl Iterator<Item = Byte32>, peer: PeerIndex) {
        let mut tx_fallback_peers = self.tx_fallback_peers.lock();
        for hash in hashes {
            if let Some(peers) = tx_fallback_peers.get_mut(&hash)
                && !peers.contains(&peer)
            {
                peers.push(peer);
            }
        }
    }

    /// Stop tracking a tx whose verification finished without discarding its body.
    pub fn remove_tx_fallback_peers(&self, hash: &Byte32) {
        self.tx_fallback_peers.lock().pop(hash);
    }

    /// Forget a tx whose body was discarded as malformed and ask the other announcers for it again.
    pub fn refetch_tx(&self, hash: &Byte32) {
        self.remove_from_known_txs(hash);
        let Some(peers) = self.tx_fallback_peers.lock().pop(hash) else {
            return;
        };
        let eligible: Vec<PeerIndex> = {
            let rejected = self.rejected_tx_variants.lock();
            let rejected_peers = rejected
                .peek(hash)
                .map(|variants| variants.peers.as_slice());
            peers
                .into_iter()
                .filter(|peer| !rejected_peers.is_some_and(|list| list.contains(peer)))
                .collect()
        };
        if eligible.is_empty() {
            return;
        }
        let mut unknown_tx_hashes = self.unknown_tx_hashes.lock();
        let now = self.protocol_clock_now();
        match unknown_tx_hashes.entry(hash.clone()) {
            keyed_priority_queue::Entry::Occupied(entry) => {
                let mut priority = entry.get_priority().clone();
                for peer in eligible {
                    if !priority.peers.contains(&peer) {
                        priority.push_peer(peer);
                    }
                }
                entry.set_priority(priority);
            }
            keyed_priority_queue::Entry::Vacant(entry) => {
                let mut priority = UnknownTxHashPriority {
                    request_time: now,
                    peers: Vec::new(),
                    requested: false,
                };
                for peer in eligible {
                    if !priority.peers.contains(&peer) {
                        priority.push_peer(peer);
                    }
                }
                entry.set_priority(priority);
            }
        }
    }

    /// The witness variant `witness_hash` of tx `hash` sent by `peer` was rejected for a witness
    /// dependent reason. Ask the other announcers for the tx again, so that a valid variant is
    /// not suppressed by `peer`, but do not ask `peer` again or process this variant again.
    ///
    /// Once `MAX_REJECTED_TX_VARIANTS_PER_HASH` peers sent rejected variants, the tx hash stays
    /// known, as for other rejected txs.
    pub fn reject_tx_variant(&self, hash: Byte32, witness_hash: Byte32, peer: PeerIndex) {
        let give_up = {
            let mut rejected_tx_variants = self.rejected_tx_variants.lock();
            if !rejected_tx_variants.contains(&hash) {
                rejected_tx_variants.put(hash.clone(), Default::default());
            }
            let variants = rejected_tx_variants.get_mut(&hash).expect("inserted above");
            if !variants.witness_hashes.contains(&witness_hash) {
                variants.witness_hashes.push(witness_hash);
            }
            if !variants.peers.contains(&peer) {
                variants.peers.push(peer);
            }
            variants.peers.len() >= MAX_REJECTED_TX_VARIANTS_PER_HASH
                || variants.witness_hashes.len() >= MAX_REJECTED_TX_VARIANTS_PER_HASH
        };
        if give_up {
            self.remove_tx_fallback_peers(&hash);
        } else {
            self.refetch_tx(&hash);
        }
    }

    /// Whether `peer` sent a rejected witness variant of tx `hash`
    pub fn has_sent_rejected_tx_variant(&self, hash: &Byte32, peer: PeerIndex) -> bool {
        self.rejected_tx_variants
            .lock()
            .peek(hash)
            .is_some_and(|variants| variants.peers.contains(&peer))
    }

    /// Whether the witness variant `witness_hash` of tx `hash` was rejected
    pub fn is_rejected_tx_variant(&self, hash: &Byte32, witness_hash: &Byte32) -> bool {
        self.rejected_tx_variants
            .lock()
            .peek(hash)
            .is_some_and(|variants| variants.witness_hashes.contains(witness_hash))
    }

    pub fn mark_as_known_txs(&self, hashes: impl Iterator<Item = Byte32>) {
        let mut unknown_tx_hashes = self.unknown_tx_hashes.lock();
        let mut tx_filter = self.tx_filter.lock();

        for hash in hashes {
            unknown_tx_hashes.remove(&hash);
            tx_filter.insert(hash);
        }
    }

    pub fn pop_ask_for_txs(&self) -> HashMap<PeerIndex, Vec<Byte32>> {
        self.pop_ask_for_txs_at(|| self.protocol_clock_now(), || None)
    }

    pub(crate) fn pop_ask_for_txs_at(
        &self,
        clock: impl FnOnce() -> Instant,
        connected: impl FnOnce() -> Option<HashSet<PeerIndex>>,
    ) -> HashMap<PeerIndex, Vec<Byte32>> {
        let mut unknown_tx_hashes = self.unknown_tx_hashes.lock();
        let mut result: HashMap<PeerIndex, Vec<Byte32>> = HashMap::new();
        let now = clock();

        if !unknown_tx_hashes
            .peek()
            .map(|(_, priority)| priority.should_request(now))
            .unwrap_or_default()
        {
            return result;
        }

        // Snapshot Relay peers after locking the queue, so a newly enqueued
        // hash cannot be compared against an older peer snapshot.
        let connected = connected();
        let mut requested = Vec::new();
        while let Some((tx_hash, mut priority)) = unknown_tx_hashes.pop() {
            if !priority.should_request(now) {
                unknown_tx_hashes.push(tx_hash, priority);
                break;
            }

            if let Some(connected) = &connected {
                // Keep the previous request target until next_request_peer removes it.
                let previous_peer = priority.requesting_peer();
                priority
                    .peers
                    .retain(|peer| Some(*peer) == previous_peer || connected.contains(peer));
            }
            if let Some(peer_index) =
                priority.next_request_peer_with_clock(|| self.protocol_clock_now())
            {
                result.entry(peer_index).or_default().push(tx_hash.clone());
                requested.push((tx_hash, priority));
            }
        }
        let request_time = self.protocol_clock_now().max(now);
        for (tx_hash, mut priority) in requested {
            priority.request_time = request_time;
            unknown_tx_hashes.push(tx_hash, priority);
        }
        result
    }

    pub fn add_ask_for_txs(&self, peer_index: PeerIndex, tx_hashes: Vec<Byte32>) -> Status {
        let mut unknown_tx_hashes = self.unknown_tx_hashes.lock();

        for tx_hash in tx_hashes
            .into_iter()
            .take(MAX_UNKNOWN_TX_HASHES_SIZE_PER_PEER)
        {
            match unknown_tx_hashes.entry(tx_hash) {
                keyed_priority_queue::Entry::Occupied(entry) => {
                    let mut priority = entry.get_priority().clone();
                    if !priority.peers.contains(&peer_index) {
                        priority.push_peer(peer_index);
                        entry.set_priority(priority);
                    }
                }
                keyed_priority_queue::Entry::Vacant(entry) => entry.set_priority(
                    UnknownTxHashPriority::new(peer_index, self.protocol_clock_now()),
                ),
            }
        }

        // Always enforce per-peer cap on total unknown tx hash registrations,
        // regardless of the number of unique unknown hashes in the queue.
        {
            let mut peer_unknown_counter = 0;
            for (_hash, priority) in unknown_tx_hashes.iter() {
                for peer in priority.peers.iter() {
                    if *peer == peer_index {
                        peer_unknown_counter += 1;
                    }
                }
            }
            if peer_unknown_counter >= MAX_UNKNOWN_TX_HASHES_SIZE_PER_PEER {
                return StatusCode::TooManyUnknownTransactions.into();
            }
        }

        // Check global unique-hash limit after inserting the arrival `tx_hashes`
        if unknown_tx_hashes.len() >= MAX_UNKNOWN_TX_HASHES_SIZE
            || unknown_tx_hashes.len()
                >= self.peers.state.len() * MAX_UNKNOWN_TX_HASHES_SIZE_PER_PEER
        {
            warn!(
                "unknown_tx_hashes is too long, len: {}",
                unknown_tx_hashes.len()
            );
            return Status::ignored();
        }

        Status::ok()
    }

    pub fn already_known_tx(&self, hash: &Byte32) -> bool {
        self.tx_filter.lock().contains(hash)
    }

    pub fn tx_filter(&self) -> MutexGuard<'_, TtlFilter<Byte32>> {
        self.tx_filter.lock()
    }

    pub fn unknown_tx_hashes(
        &self,
    ) -> MutexGuard<'_, KeyedPriorityQueue<Byte32, UnknownTxHashPriority>> {
        self.unknown_tx_hashes.lock()
    }

    pub fn insert_inflight_proposals(
        &self,
        ids: Vec<packed::ProposalShortId>,
        block_number: BlockNumber,
    ) -> Vec<bool> {
        ids.into_iter()
            .map(|id| match self.inflight_proposals.entry(id) {
                dashmap::mapref::entry::Entry::Occupied(mut occupied) => {
                    if *occupied.get() < block_number {
                        occupied.insert(block_number);
                        true
                    } else {
                        false
                    }
                }
                dashmap::mapref::entry::Entry::Vacant(vacant) => {
                    vacant.insert(block_number);
                    true
                }
            })
            .collect()
    }

    pub fn remove_inflight_proposals(&self, ids: &[packed::ProposalShortId]) -> Vec<bool> {
        ids.iter()
            .map(|id| self.inflight_proposals.remove(id).is_some())
            .collect()
    }

    pub fn clear_expired_inflight_proposals(&self, keep_min_block_number: BlockNumber) {
        self.inflight_proposals
            .retain(|_, block_number| *block_number >= keep_min_block_number);
    }

    pub fn contains_inflight_proposal(&self, proposal_id: &packed::ProposalShortId) -> bool {
        self.inflight_proposals.contains_key(proposal_id)
    }

    pub fn drain_get_block_proposals(
        &self,
    ) -> DashMap<packed::ProposalShortId, HashSet<PeerIndex>> {
        let ret = self.pending_get_block_proposals.clone();
        self.pending_get_block_proposals.clear();
        ret
    }

    pub fn insert_get_block_proposals(&self, pi: PeerIndex, ids: Vec<packed::ProposalShortId>) {
        for id in ids.into_iter() {
            self.pending_get_block_proposals
                .entry(id)
                .or_default()
                .insert(pi);
        }
    }

    // Disconnect this peer and remove inflight blocks by peer
    //
    // TODO: record peer's connection duration (disconnect time - connect established time)
    // and report peer's connection duration to ckb_metrics
    pub fn disconnected(&self, pi: PeerIndex) {
        let removed_inflight_blocks_count = self.write_inflight_blocks().remove_by_peer(pi);
        if removed_inflight_blocks_count > 0 {
            debug!(
                "disconnected {}, remove {} inflight blocks",
                pi, removed_inflight_blocks_count
            )
        }
        self.peers().disconnected(pi);
    }
}

/** ActiveChain captures a point-in-time view of indexed chain of blocks. */
#[derive(Clone)]
pub struct ActiveChain {
    sync_shared: SyncShared,
    snapshot: Arc<Snapshot>,
}

#[doc(hidden)]
impl ActiveChain {
    pub(crate) fn sync_shared(&self) -> &SyncShared {
        &self.sync_shared
    }

    pub fn shared(&self) -> &Shared {
        self.sync_shared.shared()
    }

    fn store(&self) -> &ChainDB {
        self.sync_shared.store()
    }

    pub fn state(&self) -> &SyncState {
        self.sync_shared.state()
    }

    fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    pub fn get_block_hash(&self, number: BlockNumber) -> Option<packed::Byte32> {
        self.snapshot().get_block_hash(number)
    }

    pub fn get_block(&self, h: &packed::Byte32) -> Option<core::BlockView> {
        self.store().get_block(h)
    }

    pub fn get_block_header(&self, h: &packed::Byte32) -> Option<core::HeaderView> {
        self.store().get_block_header(h)
    }

    pub fn get_block_ext(&self, h: &packed::Byte32) -> Option<core::BlockExt> {
        self.snapshot().get_block_ext(h)
    }

    pub fn get_block_filter(&self, hash: &packed::Byte32) -> Option<packed::Bytes> {
        self.store().get_block_filter(hash)
    }

    pub fn get_block_filter_hash(&self, hash: &packed::Byte32) -> Option<packed::Byte32> {
        self.store().get_block_filter_hash(hash)
    }

    pub fn get_latest_built_filter_block_number(&self) -> BlockNumber {
        self.snapshot
            .get_latest_built_filter_data_block_hash()
            .and_then(|hash| self.snapshot.get_block_number(&hash))
            .unwrap_or_default()
    }

    pub fn total_difficulty(&self) -> &U256 {
        self.snapshot.total_difficulty()
    }

    pub fn tip_header(&self) -> core::HeaderView {
        self.snapshot.tip_header().clone()
    }

    pub fn tip_hash(&self) -> Byte32 {
        self.snapshot.tip_hash()
    }

    pub fn tip_number(&self) -> BlockNumber {
        self.snapshot.tip_number()
    }

    pub fn epoch_ext(&self) -> core::EpochExt {
        self.snapshot.epoch_ext().clone()
    }

    pub fn is_main_chain(&self, hash: &packed::Byte32) -> bool {
        self.snapshot.is_main_chain(hash)
    }
    pub fn is_unverified_chain(&self, hash: &packed::Byte32) -> bool {
        self.store().get_block_epoch_index(hash).is_some()
    }

    pub fn is_initial_block_download(&self) -> bool {
        self.shared().is_initial_block_download()
    }
    pub fn unverified_tip_header(&self) -> HeaderIndex {
        self.shared().get_unverified_tip()
    }

    pub fn unverified_tip_hash(&self) -> Byte32 {
        self.unverified_tip_header().hash()
    }

    pub fn unverified_tip_number(&self) -> BlockNumber {
        self.unverified_tip_header().number()
    }

    pub fn get_ancestor(&self, base: &Byte32, number: BlockNumber) -> Option<HeaderIndexView> {
        self.get_ancestor_internal(base, number, false)
    }

    pub fn get_ancestor_with_unverified(
        &self,
        base: &Byte32,
        number: BlockNumber,
    ) -> Option<HeaderIndexView> {
        self.get_ancestor_internal(base, number, true)
    }

    fn get_ancestor_internal(
        &self,
        base: &Byte32,
        number: BlockNumber,
        with_unverified: bool,
    ) -> Option<HeaderIndexView> {
        let tip_number = {
            if with_unverified {
                self.unverified_tip_number()
            } else {
                self.tip_number()
            }
        };

        let block_is_on_chain_fn = |hash: &Byte32| {
            if with_unverified {
                self.is_unverified_chain(hash)
            } else {
                self.is_main_chain(hash)
            }
        };

        let get_header_view_fn = |hash: &Byte32, store_first: bool| {
            self.sync_shared.get_header_index_view(hash, store_first)
        };

        let fast_scanner_fn = |number: BlockNumber, current: BlockNumberAndHash| {
            // shortcut to return an ancestor block
            if current.number <= tip_number && block_is_on_chain_fn(&current.hash) {
                self.get_block_hash(number)
                    .and_then(|hash| self.sync_shared.get_header_index_view(&hash, true))
            } else {
                None
            }
        };

        self.sync_shared
            .get_header_index_view(base, false)?
            .get_ancestor(tip_number, number, get_header_view_fn, fast_scanner_fn)
    }

    pub fn get_locator(&self, start: BlockNumberAndHash) -> Vec<Byte32> {
        let mut base = start.hash();
        self.build_locator(start.number(), |height| {
            base = self.get_ancestor(&base, height)?.hash();
            Some(base.clone())
        })
        // If the header-only branch was pruned, restart from a single canonical snapshot.
        .or_else(|| self.build_locator(self.tip_number(), |height| self.get_block_hash(height)))
        .unwrap_or_else(|| vec![self.sync_shared.consensus().genesis_hash()])
    }

    fn build_locator(
        &self,
        mut index: BlockNumber,
        mut hash_at: impl FnMut(BlockNumber) -> Option<Byte32>,
    ) -> Option<Vec<Byte32>> {
        let mut step = 1;
        let mut locator = Vec::with_capacity(32);
        loop {
            locator.push(hash_at(index)?);
            if locator.len() >= 10 {
                step <<= 1;
            }

            if index < step * 2 {
                // Insert some low-height blocks in the locator
                // to quickly start parallel ibd block downloads
                // and it should not be too much
                //
                // 100 * 365 * 86400 / 8 = 394200000  100 years block number
                // 2 ** 29 = 536870912
                // 2 ** 13 = 8192
                // 52 = 10 + 29 + 13
                if locator.len() < 52 && index > ONE_DAY_BLOCK_NUMBER {
                    index >>= 1;
                    continue;
                }
                // always include genesis hash
                if index != 0 {
                    locator.push(self.sync_shared.consensus().genesis_hash());
                }
                break;
            }
            index -= step;
        }
        Some(locator)
    }

    pub fn last_common_ancestor(
        &self,
        pa: &BlockNumberAndHash,
        pb: &BlockNumberAndHash,
    ) -> Option<BlockNumberAndHash> {
        let (mut m_left, mut m_right) = if pa.number() > pb.number() {
            (pb.clone(), pa.clone())
        } else {
            (pa.clone(), pb.clone())
        };

        m_right = self
            .get_ancestor(&m_right.hash(), m_left.number())?
            .number_and_hash();
        if m_left == m_right {
            return Some(m_left);
        }
        debug_assert!(m_left.number() == m_right.number());

        while m_left != m_right {
            m_left = self
                .get_ancestor(&m_left.hash(), m_left.number() - 1)?
                .number_and_hash();
            m_right = self
                .get_ancestor(&m_right.hash(), m_right.number() - 1)?
                .number_and_hash();
        }
        Some(m_left)
    }

    pub fn locate_latest_common_block(
        &self,
        _hash_stop: &Byte32,
        locator: &[Byte32],
    ) -> Option<BlockNumber> {
        self.locate_latest_common_block_with_walk_budget(
            _hash_stop,
            locator,
            MAX_LOCATOR_WALK_STEPS,
        )
    }

    /// Same as [`Self::locate_latest_common_block`], with an explicit budget for the parent walk
    /// from a stored side-chain locator entry.
    pub(crate) fn locate_latest_common_block_with_walk_budget(
        &self,
        _hash_stop: &Byte32,
        locator: &[Byte32],
        max_walk_steps: usize,
    ) -> Option<BlockNumber> {
        let locator_hash = locator.last()?;
        if locator_hash != &self.sync_shared.consensus().genesis_hash() {
            return None;
        }

        // iterator are lazy
        let (index, latest_common) = locator.iter().enumerate().find_map(|(index, hash)| {
            self.snapshot
                .get_block_number(hash)
                .map(|number| (index, number))
        })?;

        if index == 0 || latest_common == 0 {
            return Some(latest_common);
        }

        if let Some(header) = locator
            .get(index - 1)
            .and_then(|hash| self.sync_shared.store().get_block_header(hash))
        {
            if let Some(block_number) =
                self.walk_parent_headers(&header.data().raw().parent_hash(), max_walk_steps)
            {
                return Some(block_number);
            }
            debug!(
                "locate_latest_common_block gave up after {} parent steps, fall back to locator entry",
                max_walk_steps,
            );
            Some(latest_common)
        } else {
            Some(latest_common)
        }
    }

    /// Follow parent headers from `block_hash` until a block on the main chain
    /// is found, or return `None` after `max_steps` hops or a missing header.
    fn walk_parent_headers(&self, block_hash: &Byte32, max_steps: usize) -> Option<BlockNumber> {
        let mut block_hash = block_hash.clone();
        for _ in 0..max_steps {
            let block_header = self.sync_shared.store().get_block_header(&block_hash)?;
            if let Some(block_number) = self.snapshot.get_block_number(&block_hash) {
                return Some(block_number);
            }
            block_hash = block_header.data().raw().parent_hash();
        }
        None
    }

    pub fn get_locator_response(
        &self,
        block_number: BlockNumber,
        hash_stop: &Byte32,
    ) -> Vec<core::HeaderView> {
        let tip_number = self.tip_header().number();
        let Some(start_number) = block_number.checked_add(1) else {
            return Vec::new();
        };
        std::iter::successors(Some(start_number), |number| number.checked_add(1))
            .take_while(|number| *number <= tip_number)
            .take(MAX_HEADERS_LEN)
            .filter_map(|block_number| self.snapshot.get_block_hash(block_number))
            .take_while(|block_hash| block_hash != hash_stop)
            .filter_map(|block_hash| self.sync_shared.store().get_block_header(&block_hash))
            .collect()
    }

    pub fn send_getheaders_to_peer(
        &self,
        nc: &Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
        block_number_and_hash: BlockNumberAndHash,
    ) {
        self.send_getheaders_to_peer_with_kind(
            nc,
            peer,
            block_number_and_hash,
            GetHeadersRequestKind::Regular,
        );
    }

    // A compact block with a missing median-time ancestor is discarded before it can be retried.
    // Let it trigger one recovery request even if a regular request for this tip was just sent.
    pub(crate) fn send_getheaders_to_peer_for_missing_ancestor(
        &self,
        nc: &Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
        block_number_and_hash: BlockNumberAndHash,
    ) {
        self.send_getheaders_to_peer_with_kind(
            nc,
            peer,
            block_number_and_hash,
            GetHeadersRequestKind::MissingAncestor,
        );
    }

    fn send_getheaders_to_peer_with_kind(
        &self,
        nc: &Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
        block_number_and_hash: BlockNumberAndHash,
        kind: GetHeadersRequestKind,
    ) {
        let key = (peer, block_number_and_hash.hash(), kind);
        let recorded = {
            let mut pending_get_headers = self.state().pending_get_headers.write();
            let now = self.state().protocol_clock_now();
            Self::try_record_pending_getheaders_request(&mut pending_get_headers, key, now)
        };
        if !recorded {
            debug!(
                "Last get_headers request to peer {} is less than {:?}; Ignore it.",
                peer, GET_HEADERS_TIMEOUT,
            );
            return;
        }

        debug!(
            "send_getheaders_to_peer peer={}, hash={}",
            peer,
            block_number_and_hash.hash()
        );
        let locator_hash = self.get_locator(block_number_and_hash);
        let content = packed::GetHeaders::new_builder()
            .block_locator_hashes(locator_hash)
            .hash_stop(packed::Byte32::zero())
            .build();
        let message = packed::SyncMessage::new_builder().set(content).build();
        let nc = Arc::clone(nc);
        self.shared().async_handle().spawn(async move {
            async_send_message(SupportProtocols::Sync.protocol_id(), &nc, peer, &message).await
        });
    }

    pub(crate) fn try_record_pending_getheaders_request<K>(
        pending_get_headers: &mut LruCache<K, Instant>,
        key: K,
        now: Instant,
    ) -> bool
    where
        K: std::hash::Hash + Eq,
    {
        if let Some(last_time) = pending_get_headers.get(&key)
            && last_time
                .checked_add(GET_HEADERS_TIMEOUT)
                .map(|deadline| now < deadline)
                .unwrap_or(true)
        {
            return false;
        }
        pending_get_headers.put(key, now);
        true
    }

    pub fn get_block_status(&self, block_hash: &Byte32) -> BlockStatus {
        self.shared().get_block_status(block_hash)
    }

    pub fn contains_block_status(&self, block_hash: &Byte32, status: BlockStatus) -> bool {
        self.get_block_status(block_hash).contains(status)
    }
}

/// The `IBDState` enum represents whether the node is currently in the IBD process (`In`) or has
/// completed it (`Out`).
#[derive(Clone, Copy, Debug)]
pub enum IBDState {
    In,
    Out,
}

impl From<bool> for IBDState {
    fn from(src: bool) -> Self {
        if src { IBDState::In } else { IBDState::Out }
    }
}

impl From<IBDState> for bool {
    fn from(s: IBDState) -> bool {
        match s {
            IBDState::In => true,
            IBDState::Out => false,
        }
    }
}

pub(crate) fn post_sync_process(
    nc: &dyn CKBProtocolContext,
    peer: PeerIndex,
    item_name: &str,
    status: Status,
) {
    if let Some(ban_time) = status.should_ban() {
        error!(
            "Receive {} from {}. Ban {:?} for {}",
            item_name, peer, ban_time, status
        );
        nc.ban_peer(peer, ban_time, status.to_string());
    } else if status.should_warn() {
        warn!("Receive {} from {}, {}", item_name, peer, status);
    } else if !status.is_ok() {
        debug!("Receive {} from {}, {}", item_name, peer, status);
    }
}
