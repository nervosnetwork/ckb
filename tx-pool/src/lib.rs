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
//! Start from the five ownership boundaries below to trace any request end-to-end:
//!
//! 1. **Assembly & lifecycle** — [`TxPoolServiceBuilder::new`] wires the pool,
//!    [`TxPoolController`], and [`service::TxVerificationResultReceiver`];
//!    `RunningGeneration` inside [`service::builder`] owns startup replay,
//!    background tasks, graceful draining, and final persistence.
//! 2. **External entry** — [`TxPoolController`] exposes all RPC, P2P, mining,
//!    and chain-control operations directly against `Weak<Pool>` under
//!    `RequestGate` backpressure and a single ordered `ChainControl` lane.
//! 3. **Runtime & off-lock compute** — `authority::pool::Pool` coordinates
//!    workers, scoped verification pauses, and queries, while `compute::ComputePool`
//!    runs bounded OS compute workers (`TxPoolCpu-*`) and `verification` executes
//!    canonical VM verification through the 64-shard `TxVerificationCache`.
//! 4. **Domain policy & atomic state** — `authority::{ingress, membership, eviction,
//!    waiting, chain, packing}` evaluate live rules and commit atomically through
//!    `Store`'s single-writer `RwLock<AuthorityState>` (preemptible by `ReorgGate`).
//! 5. **Ordered publication** — `authority::notice::Outbox` and its dedicated
//!    `TxPoolPublisher` thread deliver callbacks, relay updates, `RecentReject`,
//!    and fee-estimator effects strictly after unlock (cooperatively draining pure
//!    non-blocking prefixes inline on local fast-path admissions).
//!
//! # Lock & fault invariants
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

// Single-writer authority core, domain policies, and internal Pool runtime
mod authority;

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
