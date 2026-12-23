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
//!    `service::controller::local` (`LocalSubmission`) -> `authority::pool`
//!    (`try_execute_local_fast` / `submit_local`) -> `Store` -> `Outbox`.
//!    Completes once verification, atomic admission/rejection, and ordered
//!    publication finish; dropping the caller future abandons only the reply.
//! 2. **Remote P2P ingress** — [`TxPoolController::submit_remote_txs`] ->
//!    `DirectContext::submit_remote_batch` -> `authority::pool` -> `ingress` /
//!    `jobs`. Completes its caller future with the processed ingress prefix;
//!    asynchronous verification and final relay outcomes publish via
//!    [`service::TxVerificationResultReceiver`].
//! 3. **Chain reconciliation** — [`TxPoolController::update_tx_pool_for_reorg`]
//!    -> capacity-1 `ChainControl` lane -> `authority::pool` (`reconcile`) ->
//!    `chain` (`ReorgGate`-prioritized `Store` commit) -> `Outbox`. Completes
//!    when state updates and ordered notifications finish.
//! 4. **Mining templates** — [`TxPoolController::get_block_template`] ->
//!    `TemplateRequest` -> `authority::template::Driver` (`packing` + DAO
//!    cache). Returns a valid template or explicit deadline timeout while
//!    retaining its `RequestPermit` until background refresh exits.
//!
//! # Ownership & lock boundaries
//!
//! - **External entry** (`service`): [`TxPoolController`] holds `Weak<Pool>`
//!   under `RequestGate` backpressure; `gate.wait_drained()` proves every
//!   admitted request permit (and all service-executed request work) has
//!   completed, worker/async tasks drop `Arc<Pool>` strictly before releasing
//!   `RequestPermit`, and caller futures drop `Arc<Pool>` synchronously before
//!   awaiting replies so unpolled/timed-out futures never pin `Pool` past
//!   shutdown.
//! - **Runtime & off-lock compute** (`authority::pool`, `compute`,
//!   `verification`): `Pool` coordinates workers, scoped pauses, and queries;
//!   `ComputePool` runs bounded `TxPoolCpu-*` workers; `verification` runs
//!   canonical VM checks against the 64-shard `TxVerificationCache`.
//! - **Domain policy & single-writer state** (`authority::{ingress, membership,
//!   eviction, waiting, chain, packing}`, `store`, `state`): live rules commit
//!   atomically under `Store`'s single-writer `RwLock<AuthorityState>`
//!   (preemptible by `ReorgGate`).
//! - **Ordered publication** (`authority::notice`): `Outbox` and
//!   `TxPoolPublisher` deliver callbacks, relay updates, `RecentReject`, and
//!   fee-estimator effects strictly after unlock (cooperatively draining pure
//!   non-blocking prefixes inline on local fast-path admissions).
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
mod authority;
mod core;
mod policy;
mod runtime;

// Shared compute workers, verification adapters, mining, and persistence
pub mod block_assembler;
mod compute;
mod persisted;
mod verification;

// Shared data components, bounds, and low-level utilities
mod component;
pub(crate) mod constants;
mod dependency_sort;
mod util;

#[cfg(feature = "internal")]
#[path = "tests/blocking_service.rs"]
pub mod internal_test_support;

#[cfg(test)]
#[path = "tests/support.rs"]
pub(crate) mod test_support;

pub use ckb_jsonrpc_types::BlockTemplate;
pub use component::entry::{TxEntry, TxEntrySnapshot};
pub use component::recent_reject::RecentReject;
pub use network::TxPoolNetwork;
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
