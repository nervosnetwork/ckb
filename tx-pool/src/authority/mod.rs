//! Single-writer transaction-pool authority and its bounded asynchronous runtime.
//!
//! Expensive resolution, canonical VM verification, block-fact extraction,
//! template packing, and external publication all run off-lock. A single short
//! in-memory write lock over `AuthorityState` validates off-lock premises,
//! evaluates membership/replacement/eviction policy directly against live
//! indexes, reserves bounded outbox notices, and commits all coupled mutations
//! atomically. Outbox activation and displaced payload destruction strictly
//! follow lock release.
//!
//! Start at [pool] for generation assembly, request entry, and worker loops.
//! Policy in [ingress], [membership], [eviction], [waiting], [chain], and
//! [packing] operates on [state::AuthorityState] through [store::Store];
//! [notice] and [relay] deliver committed effects.

// Runtime orchestration & mining driver
mod jobs;
pub(crate) mod pool;
mod template;

// Domain policies & read queries
mod chain;
mod eviction;
mod ingress;
mod membership;
mod packing;
mod query;
mod waiting;

// Authoritative state, atomic commit & ordered publication
mod notice;
mod relay;
mod state;
mod store;

// Core data model, budgets & derived indexes
mod budget;
mod model;
mod queue;
mod ranks;
mod residency;

pub(crate) use model::Entry;
pub(crate) use template::TemplateSource;

#[cfg(test)]
#[path = "../tests/authority/mod.rs"]
pub(crate) mod tests;
