//! Transitional authority module hosting Layer 3 (`runtime`) components
//! until Commit R3 completes the `runtime/` extraction.

// Runtime orchestration & mining driver (moving to `runtime/` in Commit R3)
pub(crate) mod jobs;
pub(crate) mod pool;
pub(crate) mod relay;
pub(crate) mod template;

// Test-only transitional aliases until Commit R4 migrates test paths to
// `crate::core::*`, `crate::policy::*`, and `crate::runtime::*`.
#[cfg(any(test, feature = "internal"))]
#[allow(unused_imports)]
pub(crate) use crate::{
    core::{
        entry as model, entry as residency, limits as budget, outbox as notice, queue, ranks,
        state, store,
    },
    policy::{chain, eviction, ingress, membership, packing, query, waiting},
};

#[cfg(test)]
#[path = "../tests/authority/mod.rs"]
pub(crate) mod tests;
