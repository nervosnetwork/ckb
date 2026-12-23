//! Layer 3: bounded asynchronous runtime, compute workers, verification
//! adapters, block assembly, template driver, relay drain, and ordered outbox
//! publisher.
//!
//! Strict internal acyclic dependency hierarchy (bottom to top):
//! - `compute` — dedicated `TxPoolCpu-*` OS worker pool, compute permits, and scoped pause control
//! - `verification` — canonical VM verification adapters, 64-shard proof cache, and calibration
//! - `block_assembler` — block header/cellbase/uncle assembly and JSON template rendering
//! - `publisher` — dedicated outbox publisher OS thread, inline non-blocking drain, and endpoints
//! - `relay` — bounded committed relay projection and paged missing-parent reconstruction
//! - `jobs` — off-lock cell resolution and canonical script verification entrypoints
//! - `template` — mining template refresh driver and coalescing/notification tasks
//! - `pool` — single-generation runtime coordinator (`execution`, `reads`, `submission`, `persistence`, `reorg`)

pub mod block_assembler;
pub(crate) mod compute;
pub(crate) mod jobs;
pub(crate) mod pool;
pub(crate) mod publisher;
pub(crate) mod relay;
pub(in crate::runtime) mod template;
pub(crate) mod verification;
