//! Compile-time checks for the public simulation API.

#![cfg(all(feature = "simulation", not(target_family = "wasm")))]

use ckb_sync::{SyncShared, Synchronizer};

// Compile as a separate crate so these hooks cannot accidentally remain test-private.
#[test]
fn simulated_node_hooks_are_available_to_a_runner() {
    let _: fn(&SyncShared, u64) = SyncShared::use_simulation_clock;
    let _: fn(&mut Synchronizer) = Synchronizer::inline_blocking_for_simulation;
}
