//! CKB Tx-pool stores transactions, which is designed for CKB
//! [Two-Step-Transaction-Confirmation](https://github.com/nervosnetwork/rfcs/blob/master/rfcs/0020-ckb-consensus-protocol/0020-ckb-consensus-protocol.md#Two-Step-Transaction-Confirmation)
//! mechanism

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::await_holding_lock,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]
//!
//! # Reading map
//!
//! Trace any external operation from entry to its completion boundary along the
//! four primary routes below (wired by [`TxPoolServiceBuilder::new`] and owned
//! through startup, serving, drain, and persistence by `RunningGeneration` in
//! `service::builder`):
//!
//! 1. **Local RPC submission** — [`TxPoolController::submit_local_tx_async`] ->
//!    `service::controller::local` (`LocalSubmission`) -> `runtime::pool`
//!    (`try_execute_local_fast` / `submit_local`) -> `core::store` -> `core::outbox`.
//!    Completes once verification, atomic admission/rejection, and ordered
//!    publication finish; dropping the caller future abandons only the reply.
//! 2. **Remote P2P ingress** — [`TxPoolController::submit_remote_txs`] ->
//!    `DirectContext::submit_remote_batch` -> `runtime::pool` -> `policy::ingress` /
//!    `runtime::jobs`. Completes its caller future with the processed ingress prefix;
//!    asynchronous verification and final relay outcomes publish via
//!    [`service::TxVerificationResultReceiver`].
//! 3. **Chain reconciliation** — [`TxPoolController::update_tx_pool_for_reorg`]
//!    -> capacity-1 `ChainControl` lane in `service::builder` -> `runtime::pool`
//!    (`reconcile`) -> `policy::chain` (`ReorgGate`-prioritized `core::store`
//!    commit) -> `core::outbox`. Completes when state updates and ordered
//!    notifications finish.
//! 4. **Mining templates** — [`TxPoolController::get_block_template`] ->
//!    `TemplateRequest` -> `runtime::template::Driver` (`policy::packing` + DAO
//!    cache). Returns a valid template or explicit deadline timeout while
//!    retaining its `RequestPermit` until background refresh exits.
//!
//! # Ownership & lock boundaries
//!
//! The crate is organized as a strict 4-layer downward DAG
//! (`service -> runtime -> policy -> core`) with zero cycles across
//! architectural units (and across `core::state`'s explicit internal
//! `edits -> {accounting, descendants, waiters} -> change` submodules):
//!
//! - **Layer 4 — External entry** (`service`): [`TxPoolController`] holds
//!   `Weak<Pool>` under `RequestGate` backpressure and `service::builder` owns
//!   the generation's `ChainControl` loop; `gate.wait_drained()` proves every
//!   admitted request permit (and all service-executed request work) has
//!   completed, worker/async tasks drop `Arc<Pool>` strictly before releasing
//!   `RequestPermit`, and caller futures drop `Arc<Pool>` synchronously before
//!   awaiting replies so unpolled/timed-out futures never pin `Pool` past
//!   shutdown.
//! - **Layer 3 — Bounded runtime & off-lock compute** (`runtime::{pool,
//!   compute, verification, jobs, template, block_assembler, relay, publisher}`):
//!   `Pool` coordinates workers, scoped pauses, and queries; `ComputePool` runs
//!   bounded `TxPoolCpu-*` workers; `verification` runs canonical VM checks
//!   against the 64-shard `TxVerificationCache`; `Publisher` delivers callbacks,
//!   relay updates, `RecentReject`, and fee-estimator effects strictly after
//!   unlock (cooperatively draining pure non-blocking prefixes inline on local
//!   fast-path admissions).
//! - **Layer 2 — Pure synchronous domain policy** (`policy::{ingress,
//!   membership, eviction, waiting, chain, packing, query}`): live admission,
//!   RBF, eviction, reconciliation, packing, and read rules without async
//!   runtime offloading or background thread ownership.
//! - **Layer 1 — Single-writer authority kernel** (`core::{entry, limits,
//!   capture, graph, ranks, queue, outbox, state, store}`): immutable owner
//!   facts, transaction graph algorithms, priority queues, FIFO `Outbox` state
//!   machine, and `Store`'s single-writer `RwLock<AuthorityState>` (preemptible
//!   by `ReorgGate`).
//!
//! Concurrency gates (`Pool::rank_rebuild`, `Pool::reads`) stay strictly outside
//! `Store.state`, `Store.state` stays above leaf bookkeeping mutexes (`queues`
//! with `resolve -> verify` above `ActiveBudget` / `paced_peers`, `outbox.state`,
//! `budget_cooldown`, and `BlockAssembler`'s `candidate_uncles -> current`).
//! Resource pressure, rejection, and stale work return ordinary errors; a
//! structural contradiction faults the generation, wakes blocked work, and
//! prevents persistence. No authority lock crosses `.await`, I/O, VM execution,
//! callback invocation, or displaced-payload destruction.

// Public service boundary & external integration contracts
mod callback;
pub mod error;
mod metrics;
mod network;
pub mod service;

// Layered internal architecture (core -> policy -> runtime -> service)
mod core;
mod policy;
mod runtime;

// Persistence and shared data components, bounds, and low-level utilities
mod component;
pub(crate) mod constants;
mod dependency_sort;
mod persisted;
mod util;

#[cfg(feature = "internal")]
#[path = "tests/blocking_service.rs"]
pub mod internal_test_support;

#[cfg(test)]
#[path = "tests/support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "tests/authority/mod.rs"]
pub(crate) mod tests;

pub use ckb_jsonrpc_types::BlockTemplate;
pub use component::entry::{TxEntry, TxEntrySnapshot};
pub use component::recent_reject::RecentReject;
pub use network::TxPoolNetwork;
pub use runtime::block_assembler;
pub use service::{
    LocalRemovalCompetingProgress, RemoteTxBatchOutcome, TxPoolController, TxPoolInputSnapshot,
    TxPoolServiceBuilder,
};
pub use tokio::sync::RwLock as TokioRwLock;

/// Internal/test injection target retained for block-reconstruction fixtures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlugTarget {
    /// Inject the transaction into the pending pool.
    Pending,
    /// Inject the transaction into the proposed pool.
    Proposed,
}
