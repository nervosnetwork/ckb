//! Layered synthetic fixtures matching the 4-layer crate architecture:
//! - [`txs`]: pure transactions, configs, chain snapshots, and funded genesis
//! - [`store`]: `core::store::Store` and `policy` admission/commit fixtures
//! - [`runtime`]: async `runtime::pool::Pool` and `service::TxPoolServiceBuilder` harnesses
//!
//! Synthetic mutations use production `Store` and `policy::membership` paths
//! without establishing canonical VM validity; canonical validity checks use
//! real chain cells and the production verifier.

pub(crate) mod runtime;
pub(crate) mod store;
pub(crate) mod txs;

pub(crate) use runtime::*;
pub(crate) use store::*;
pub(crate) use txs::*;
