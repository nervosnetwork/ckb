//! Layered synthetic fixtures matching the 4-layer crate architecture:
//! - [`txs`]: pure transactions, configs, chain snapshots, and funded genesis
//! - [`store`]: pure `core::store::Store` and `core::state` fixtures (zero `policy`/`runtime`/`service`)
//! - [`policy`]: `policy` admission, preview, and wake fixtures (zero `runtime`/`service`)
//! - [`runtime`]: pure `runtime::pool::Pool` async harnesses (zero `service`)
//! - [`service`]: `service::TxPoolServiceBuilder`, `TxPoolController`, and `ChainControl` harnesses
//!
//! Callers import strictly from their own layer and below (no upward wildcard re-exports).

pub(crate) mod policy;
pub(crate) mod runtime;
pub(crate) mod service;
pub(crate) mod store;
pub(crate) mod txs;
