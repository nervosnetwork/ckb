//! Queue-popped work ownership token (`WorkClaim`) carrying an active memory
//! permit and drop-safety fault guard through off-lock resolution/verification.

use super::Store;
use crate::core::{entry::Entry, queue::ActivePermit};
use std::sync::Arc;

/// Exclusive claim on a queued owner popped from [`Store`].
///
/// Dropping an unhandled claim while its owner is still current faults the
/// generation so popped work can never silently strand.
pub(crate) struct WorkClaim {
    pub(crate) store: Arc<Store>,
    pub(crate) entry: Arc<Entry>,
    pub(crate) view: u64,
    _memory: ActivePermit,
    handled: bool,
}

impl WorkClaim {
    /// `Store` constructs this only from an item removed by its queue. The
    /// active reservation and non-`Clone` claim carry that selection to completion.
    pub(in crate::core) fn new(
        store: Arc<Store>,
        entry: Arc<Entry>,
        view: u64,
        memory: ActivePermit,
    ) -> Self {
        Self {
            store,
            entry,
            view,
            _memory: memory,
            handled: false,
        }
    }

    /// The worker acknowledges successful settlement before leaving its frame.
    /// The active reservation remains held until `WorkClaim` and its results drop.
    pub(crate) fn mark_handled(&mut self) {
        self.handled = true;
    }

    pub(crate) fn current(&self) -> bool {
        self.store.is_current(&self.entry)
    }
}

impl Drop for WorkClaim {
    fn drop(&mut self) {
        // Selection removed the queue item. Abandoning its still-current owner
        // would strand that work; a successor already owns its own scheduling.
        if !self.handled && self.current() {
            self.store.fault();
        }
    }
}
