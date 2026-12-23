//! Shared behavioral tests for the single Store and its public execution paths.
//! Tests needing a production module's private items are registered by that module.
#[path = "../architecture_dag.rs"]
mod architecture_dag;
pub(crate) mod common;
mod contracts;
pub(crate) mod entry_metrics;
mod ingress_contracts;
mod membership;
mod membership_aggregates;
pub(crate) mod oracle;
mod residency;
mod waiting;
