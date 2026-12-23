//! Layer 2: pure synchronous domain policies and read projections over `core`.
//!
//! Every module in this layer depends strictly downward on `core` (plus
//! intra-layer acyclic edges `membership -> {ingress, eviction}` and
//! `query -> packing`), with zero async runtime offloading (`block_offload`),
//! zero OS thread spawning (`std::thread::scope`), and zero `runtime`/`service`
//! imports.

pub(crate) mod chain;
pub(in crate::policy) mod eviction;
pub(crate) mod ingress;
pub(crate) mod membership;
pub(crate) mod packing;
pub(crate) mod query;
pub(crate) mod waiting;

#[cfg(test)]
#[path = "../tests/authority/state_transitions.rs"]
mod state_transition_tests;
