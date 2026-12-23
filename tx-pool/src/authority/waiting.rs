//! Readiness checks and bounded paged wake commits for waiting and replaced owners.
//!
//! Chain-snapshot DB lookups run strictly off-lock (`block_offload`). The final
//! wake commit then rechecks live pool state and the lifecycle revision under
//! one short write guard before requeuing ready owners and advancing the cursor.

use super::{
    model::{Entry, Error, OutPointKey, Phase, Source},
    notice::{Batch, Class, Effect},
    state::{AuthorityState, OwnerEdit},
    store::{CommitNotice, Store, WakePageSnapshot},
};
use crate::{error::Reject, util::FastHashMap};
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{
        cell::{CellProvider, CellStatus},
        error::OutPointError,
    },
    packed::OutPoint,
};
use std::sync::Arc;

/// A trusted missing input can wait only for a known, not-yet-accepted
/// producer with that exact output. Absence is terminal on its current cut.
pub(super) fn pending_producer(owner: Option<&Entry>, key: OutPointKey) -> bool {
    owner.is_some_and(|owner| {
        owner.preaccepted() && (key.index() as usize) < owner.transaction.outputs().len()
    })
}

fn db_available(snapshot: &Snapshot, point: &OutPoint) -> bool {
    matches!(
        crate::util::block_offload(|| snapshot.cell(point, false)),
        CellStatus::Live(_)
    )
}

#[derive(Clone, Copy)]
enum Producer {
    /// Accepted pool owner exposes an output at `key.index()`.
    Live,
    /// Accepted pool owner exists, but `key.index()` is out of range.
    InvalidIndex,
    /// Preaccepted pool owner exposes an output at `key.index()`.
    Pending,
    /// No pool owner supplies a live or pending output at `key`.
    Absent,
}

#[derive(Clone, Copy)]
struct CellFacts {
    producer: Producer,
    spent: bool,
    chain_live: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Availability {
    Available,
    Pending,
    Unavailable,
}

impl CellFacts {
    fn capture_pool(state: &AuthorityState, key: OutPointKey) -> Self {
        let index = key.index() as usize;
        let producer = match state.owner(key.tx_hash()) {
            Some(owner) if owner.accepted().is_some() => {
                if index < owner.transaction.outputs().len() {
                    Producer::Live
                } else {
                    Producer::InvalidIndex
                }
            }
            Some(owner) if owner.preaccepted() && index < owner.transaction.outputs().len() => {
                Producer::Pending
            }
            _ => Producer::Absent,
        };
        Self {
            producer,
            spent: state.spenders.contains_key(&key),
            chain_live: None,
        }
    }

    /// Evaluate availability for `entry`'s role at `key`.
    ///
    /// Only inputs require exclusive use; pure `cell_dep` / expanded `dep_group`
    /// references follow CKB's symmetric read-before-spend rule for both
    /// `Waiting` and `Replaced`. `chain_lookup` runs only when live pool facts
    /// are not already decisive.
    fn evaluate(
        self,
        entry: &Entry,
        key: OutPointKey,
        chain_lookup: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<Availability, Error> {
        // Untrusted remote waiters and `Phase::Replaced` history wait until a
        // competing pool spender leaves so they never spin the wake loop. Trusted
        // `Phase::Waiting` entries (`Recovery` / `Local`) must still distinguish a
        // live pool-spent output from a missing producer: waking to `Resolve` lets
        // admission run RBF or emit an accurate `OutPointError::Dead` instead of
        // dropping the entry with a false `OutPointError::Unknown`.
        let trusted_waiter =
            matches!(entry.phase, Phase::Waiting(_)) && entry.source.requires_known_producer();
        if !trusted_waiter
            && self.spent
            && (entry.transaction.cell_deps().is_empty()
                || entry
                    .transaction
                    .input_pts_iter()
                    .any(|p| OutPointKey::from_out_point(&p) == key))
        {
            return Ok(Availability::Unavailable);
        }
        match self.producer {
            Producer::Live => Ok(Availability::Available),
            Producer::InvalidIndex => Ok(Availability::Unavailable),
            Producer::Pending => Ok(if chain_lookup()? {
                Availability::Available
            } else {
                Availability::Pending
            }),
            Producer::Absent => Ok(if chain_lookup()? {
                Availability::Available
            } else {
                Availability::Unavailable
            }),
        }
    }
}

enum Wake {
    Wait,
    Resolve(Source),
    Lost(OutPointKey),
}

/// Planning and commit share this exact decision rule. A trusted waiter
/// must keep scanning after a `Pending` dependency to detect a later `Lost` key.
fn readiness(
    entry: &Entry,
    mut check: impl FnMut(OutPointKey) -> Result<Availability, Error>,
) -> Result<Wake, Error> {
    match &entry.phase {
        Phase::Waiting(keys) => {
            let mut action = Wake::Resolve(entry.source);
            for &key in keys {
                match check(key)? {
                    Availability::Available => continue,
                    Availability::Pending => {
                        if !entry.source.requires_known_producer() {
                            return Ok(Wake::Wait);
                        }
                        action = Wake::Wait;
                    }
                    Availability::Unavailable => {
                        return Ok(if entry.source.requires_known_producer() {
                            Wake::Lost(key)
                        } else {
                            Wake::Wait
                        });
                    }
                }
            }
            Ok(action)
        }
        Phase::Replaced(triggers)
            if triggers.is_ready(|key| Ok(check(key)? == Availability::Available))? =>
        {
            Ok(Wake::Resolve(Source::Recovery))
        }
        _ => Ok(Wake::Wait),
    }
}

/// Process one dirty dependency page. Returns `Ok(false)` when no dirty wake
/// exists, or `Ok(true)` after committing transitions and advancing the page.
pub(super) fn commit_wake(store: &Store, cursor: &mut Option<OutPointKey>) -> Result<bool, Error> {
    let Some(page) = store.wake_page(cursor) else {
        return Ok(false);
    };
    commit_page(store, page, db_available)?;
    Ok(true)
}

pub(super) fn commit_page(
    store: &Store,
    page: WakePageSnapshot,
    mut lookup: impl FnMut(&Snapshot, &OutPoint) -> bool,
) -> Result<Option<Arc<Batch>>, Error> {
    let WakePageSnapshot {
        view,
        snapshot,
        key,
        pass,
        after,
        entries,
    } = page;

    // 1. Capture live pool facts for every wait key in the page under one short
    //    read lock, then populate `chain_live` off-lock only on keys that
    //    `readiness` actually reaches (preserving exact short-circuiting).
    let mut facts: FastHashMap<OutPointKey, CellFacts> = {
        let state = store.state_read();
        let mut map = FastHashMap::default();
        for entry in &entries {
            if let Some(keys) = entry.wait_keys() {
                for &point_key in keys {
                    map.entry(point_key)
                        .or_insert_with(|| CellFacts::capture_pool(&state, point_key));
                }
            }
        }
        map
    };
    for entry in &entries {
        readiness(entry, |point_key| {
            let entry_facts = facts.get_mut(&point_key).ok_or(Error::Stale)?;
            let pool_facts = *entry_facts;
            pool_facts.evaluate(entry, point_key, || {
                Ok(*entry_facts
                    .chain_live
                    .get_or_insert_with(|| lookup(&snapshot, &point_key.to_out_point())))
            })
        })?;
    }

    // 2. Re-evaluate each still-current owner against live pool facts under the
    //    write lock, reusing only the chain results already probed off-lock.
    let (_, batch) = store.commit_with(|tx| {
        if tx.state().view != view {
            return Err(Error::Stale);
        }
        let Some(row) = tx.state().waiters.get(&key) else {
            return Err(Error::Stale);
        };
        if row.wake.as_ref().is_none_or(|wake| wake.pass != pass) {
            return Err(Error::Stale);
        }

        let mut edits = Vec::new();
        let mut effects = Vec::new();
        for original in &entries {
            // Re-registration records the current pass as its lower bound.
            // A replacement cannot belong to the page we are advancing.
            if !tx.state().is_owner(original) {
                continue;
            }
            let action = readiness(original, |point_key| {
                // A concurrent change can expose a previously unvisited key.
                // Never infer absence from a missing probe.
                CellFacts::capture_pool(tx.state(), point_key).evaluate(original, point_key, || {
                    facts
                        .get(&point_key)
                        .and_then(|cached| cached.chain_live)
                        .ok_or(Error::Stale)
                })
            })?;
            match action {
                Wake::Wait => {}
                Wake::Lost(point_key) => {
                    effects.push(Effect::removed_preaccepted(
                        original,
                        Reject::Resolve(OutPointError::Unknown(point_key.to_out_point())),
                    )?);
                    edits.push(OwnerEdit::remove(Arc::clone(original)));
                }
                Wake::Resolve(source) => {
                    let next = Entry::try_new(
                        Arc::clone(&original.transaction),
                        original.arrival,
                        source,
                        Phase::Resolve,
                    )?;
                    edits.push(OwnerEdit::replace(Arc::clone(original), next)?);
                }
            }
        }

        tx.commit(
            edits,
            Vec::new(),
            CommitNotice::Effects(effects, Class::Trusted),
        )?;
        tx.advance_wake(&key, pass, after);
        Ok(())
    })?;
    Ok(batch)
}
