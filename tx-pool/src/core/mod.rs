//! Layer 1: pure in-memory transaction-pool authority kernel.
//!
//! Strict internal acyclic dependency hierarchy (bottom to top):
//! - `entry` — immutable owner facts, phase payloads, resource charges, sealed verification outcomes
//! - `limits` — finite capacity accounts, materialization bounds, concurrency plan
//! - `capture` — coherent read-only snapshots and template validity tokens
//! - `graph` — pure causal/conditional transaction graph algorithms and topological replay
//! - `ranks` — incremental pending rank index and eviction ordering keys
//! - `queue` — factual resolve/verify priority queues and active off-lock job permits
//! - `outbox` — bounded FIFO notice state machine, effect payloads, and relay mailbox
//! - `state` — single-writer `AuthorityState`, owner accounting, edits, descendants, and waiters
//! - `store` — `RwLock<AuthorityState>` commit boundary, `ReorgGate`, and `WorkClaim`

pub(crate) mod capture;
pub(crate) mod entry;
pub(crate) mod graph;
pub(crate) mod limits;
pub(crate) mod outbox;
pub(crate) mod queue;
pub(crate) mod ranks;
pub(crate) mod state;
pub(crate) mod store;
