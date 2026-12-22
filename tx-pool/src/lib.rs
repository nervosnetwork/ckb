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
//! # Authority and lock hierarchy
//!
//! The private `Store` owns immutable transaction entries, derived indexes,
//! inline account budgets, `RankedPriorities`, and the paired chain view inside
//! one short-hold `RwLock<AuthorityState>` guarded by `ReorgGate` priority
//! preemption. Workers resolve, verify through the 64-shard
//! `TxVerificationCache`, and compact payloads outside authority locks; idle
//! `Verify` workers fuse `Resolve -> Verify -> Accept` directly when no
//! resolved backlog is queued, local RPCs fuse resolution with synchronous
//! verification, and network/proposal batches commit fresh prefixes in chunks.
//! A commit validates off-lock premises, evaluates membership/eviction policy
//! directly on live state, preflights invariants, reserves its ordered `Outbox`
//! batch, and commits atomically under a strict acyclic lock hierarchy
//! (`Pool::rank_rebuild` / `Pool::reads` concurrency gates strictly outside
//! `Store.state`, `Store.state` above leaf queue/outbox/cooldown mutexes, and
//! queue lanes above `ActiveBudget` and `paced_peers`).
//!
//! Reconciliation runs off-lock block preparation and read-phase parallel
//! planning without blocking concurrent RPC reads, then cuts over atomically
//! through `Store::commit_reorg_retry` (escalating via `ReorgGate` if
//! ordinary writes race with the optimistic read phase). One dedicated
//! publisher thread (`TxPoolPublisher`) invokes callbacks, relay, recent-reject,
//! and estimator endpoints strictly after the commit lock opens, while local
//! fast-path admissions cooperatively drain non-blocking prefixes inline. One
//! template driver builds outside locks, pre-converts `JsonBlockTemplate`, and
//! publishes after O(1) `accepted_detach_revision` or selected-owner validation. `TxPoolController` executes reads and mutations
//! directly against `Weak<Pool>` under `RequestGate` backpressure and drain
//! control, reserving a single ordered `ChainControl` channel for causal chain
//! and administration transitions. Chain changes invalidate earlier work;
//! detached transactions re-enter the charged recovery queue.
//!
//! Resource pressure, rejection, and stale work return ordinary errors. A
//! structural contradiction faults the generation, wakes blocked work, and
//! prevents persistence. No authority lock crosses an await, I/O, VM execution,
//! callback, or displaced-payload drop.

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
