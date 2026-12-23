//! Transitional authority module hosting Layer 2 (`policy`) and Layer 3
//! (`runtime`) components during Stage 1 incremental extraction.

// Runtime orchestration & mining driver
pub(crate) mod jobs;
pub(crate) mod pool;
pub(crate) mod relay;
pub(crate) mod template;

// Domain policies & read queries
pub(crate) mod chain;
pub(crate) mod eviction;
pub(crate) mod ingress;
pub(crate) mod membership;
pub(crate) mod packing;
pub(crate) mod query;
pub(crate) mod waiting;

// Test-only transitional aliases until Commit R4 migrates test paths to
// `crate::core::*`, `crate::policy::*`, and `crate::runtime::*`.
#[cfg(any(test, feature = "internal"))]
#[allow(unused_imports)]
pub(crate) use crate::core::{
    entry as model, entry as residency, limits as budget, outbox as notice, queue, ranks, state,
    store,
};

#[cfg(test)]
#[path = "../tests/authority/mod.rs"]
pub(crate) mod tests;
