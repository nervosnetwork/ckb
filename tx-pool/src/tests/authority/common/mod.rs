//! Layered synthetic fixtures matching the 4-layer crate architecture:
//! - [`txs`]: pure transactions, configs, chain snapshots, and funded genesis
//! - [`store`]: pure `core::store::Store` and `core::state` fixtures (zero `policy`/`runtime`/`service`)
//! - [`policy`]: `policy` admission, preview, and wake fixtures (zero `runtime`/`service`)
//! - [`runtime`]: async `runtime::pool::Pool` and `service::TxPoolServiceBuilder` harnesses
//!
//! Synthetic mutations use production `Store` and `policy::membership` paths
//! without establishing canonical VM validity; canonical validity checks use
//! real chain cells and the production verifier.

pub(crate) mod policy;
pub(crate) mod runtime;
pub(crate) mod store;
pub(crate) mod txs;

pub(crate) use policy::*;
pub(crate) use runtime::*;
pub(crate) use store::*;
pub(crate) use txs::*;
