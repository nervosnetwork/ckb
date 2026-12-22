//! Shared behavioral tests for the single Store and its public execution paths.
//! Tests needing a production module's private items are registered by that module.
pub(crate) mod common;
mod contracts;
pub(in crate::authority) mod entry_metrics;
mod ingress_contracts;
mod membership;
mod membership_aggregates;
pub(in crate::authority) mod oracle;
mod residency;
mod waiting;
