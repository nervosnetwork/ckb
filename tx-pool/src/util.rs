//! Shared packed-value residency, fast digest collections, fee arithmetic and blocking-runtime adapters.

mod collections;

pub(crate) use collections::{
    DeadlineCache, FastHashMap, FastHashSet, HashKeyBuildHasher, OutPointKey, fast_hash_map,
    fast_hash_set, hash_set_max_capacity,
};

use ckb_types::{
    packed::{Byte32, OutPoint, ProposalShortId},
    prelude::Entity,
};
use tokio::{runtime::Handle, task::block_in_place};

/// Closed compile-time set of Molecule entities whose encoded length is
/// independent of hostile input.
pub(crate) trait FixedSizePackedEntity: Entity {
    const TOTAL_SIZE: usize;
}

impl FixedSizePackedEntity for Byte32 {
    const TOTAL_SIZE: usize = Self::TOTAL_SIZE;
}
impl FixedSizePackedEntity for OutPoint {
    const TOTAL_SIZE: usize = Self::TOTAL_SIZE;
}
impl FixedSizePackedEntity for ProposalShortId {
    const TOTAL_SIZE: usize = Self::TOTAL_SIZE;
}

/// Copy a packed entity into an allocation that contains only that entity.
///
/// Generated molecule accessors are cheap views into their parent's `Bytes`.
/// Storing such a view as a long-lived hash-map key can therefore retain an
/// entire transaction or block after the authority that paid for the parent
/// payload has gone away. Persistent indexes must compact packed keys at
/// their ownership boundary so their resident charge matches what they keep.
pub(crate) fn compact_packed<T: FixedSizePackedEntity>(value: &T) -> T {
    // `value` is already a verified `T`, and copying its complete byte slice
    // preserves that representation exactly. Molecule's constructor is named
    // `new_unchecked` because it also accepts arbitrary bytes; this wrapper's
    // typed input makes arbitrary bytes unrepresentable at every call site.
    T::new_unchecked(ckb_types::bytes::Bytes::copy_from_slice(value.as_slice()))
}

/// Exact cross-product term for comparing two `u64` fee/weight ratios.
#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "the product of two u64 values is representable in u128"
)]
pub(crate) fn fee_rate_cross_product(fee: u64, weight: u64) -> u128 {
    u128::from(fee) * u128::from(weight)
}

/// Run a blocking operation off the async executor when running on a
/// multi-threaded tokio runtime (all production paths), or inline otherwise
/// (e.g. current-thread test runtimes, dedicated OS worker threads, plain sync
/// tests, or nested calls already inside `block_offload`).
///
/// Used for operations that can hit disk, such as RocksDB access or the
/// snapshot data loader, which must not run directly on the async executor.
pub(crate) fn block_offload<T>(f: impl FnOnce() -> T) -> T {
    use std::cell::Cell;
    thread_local! {
        static IN_OFFLOAD: Cell<bool> = const { Cell::new(false) };
    }
    if IN_OFFLOAD.with(Cell::get) {
        return f();
    }
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            block_in_place(|| {
                IN_OFFLOAD.with(|flag| flag.set(true));
                let _guard = OnDrop::new(|| IN_OFFLOAD.with(|flag| flag.set(false)));
                f()
            })
        }
        _ => f(),
    }
}

/// Run an async future to completion on `handle` from a synchronous caller,
/// offloading off Tokio's multi-threaded async worker pool when needed.
pub(crate) fn block_on_offload<F: std::future::Future>(
    handle: &ckb_async_runtime::Handle,
    future: F,
) -> F::Output {
    block_offload(|| handle.block_on(future))
}

/// Lightweight RAII drop guard that runs a cleanup closure unless disarmed.
pub(crate) struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> OnDrop<F> {
    pub(crate) fn new(cleanup: F) -> Self {
        Self(Some(cleanup))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

/// Lock-free wake hook attached by runtime compute pools to active-job budgets
/// so capacity release resumes waiting workers without coupling `core` to
/// `runtime::compute`.
pub(crate) type CapacityWake = std::sync::Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
mod test_lock_probe {
    use std::cell::Cell;

    thread_local! {
        static IN_STATE_WRITE: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) struct StateWriteTestGuard;

    impl Drop for StateWriteTestGuard {
        fn drop(&mut self) {
            IN_STATE_WRITE.with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
    }

    pub(crate) fn enter_state_write_for_test() -> StateWriteTestGuard {
        IN_STATE_WRITE.with(|depth| depth.set(depth.get().saturating_add(1)));
        StateWriteTestGuard
    }

    pub(crate) fn in_state_write_for_test() -> bool {
        IN_STATE_WRITE.with(|depth| depth.get() > 0)
    }
}

#[cfg(test)]
pub(crate) use test_lock_probe::{enter_state_write_for_test, in_state_write_for_test};

#[cfg(test)]
#[path = "tests/util.rs"]
mod util_tests;
