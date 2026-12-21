//! Readiness checks and bounded paged wake commits for waiting and replaced owners.
//!
//! Chain-snapshot DB lookups run strictly off-lock (`block_offload`). The final
//! wake commit then rechecks live pool state and the lifecycle revision under
//! one short write guard before requeuing ready owners and advancing the cursor.

use super::{
    model::{Entry, Error, OutPointKey, Phase, Source, hash_key},
    notice::{Batch, Class, Effect},
    state::{AuthorityState, OwnerEdit},
    store::{Store, WakePageSnapshot},
};
use crate::error::Reject;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{
        cell::{CellProvider, CellStatus},
        error::OutPointError,
    },
    packed::OutPoint,
};
use std::{collections::HashMap, sync::Arc};

/// A trusted missing input can wait only for a known, not-yet-accepted
/// producer with that exact output. Absence is terminal on its current cut.
pub(super) fn pending_producer(owner: Option<&Entry>, point: &OutPoint) -> bool {
    let index: u32 = point.index().into();
    owner.is_some_and(|owner| {
        owner.preaccepted() && (index as usize) < owner.transaction.outputs().len()
    })
}

fn db_available(snapshot: &Snapshot, point: &OutPoint) -> bool {
    matches!(
        crate::util::block_offload(|| snapshot.cell(point, false)),
        CellStatus::Live(_)
    )
}

/// None requires a snapshot lookup, which must happen after dropping the guard.
///
/// Only inputs require exclusive use; pure `cell_dep` / expanded `dep_group`
/// references follow CKB's symmetric read-before-spend rule for both `Waiting`
/// and `Replaced`.
fn pool_available(state: &AuthorityState, entry: &Entry, point: &OutPoint) -> Option<bool> {
    let key = OutPointKey::from_out_point(point);
    // Untrusted remote waiters and `Phase::Replaced` history wait until a
    // competing pool spender leaves so they never spin the wake loop. Trusted
    // `Phase::Waiting` entries (`Recovery` / `Local`) must still distinguish a
    // live pool-spent output from a missing producer: waking to `Resolve` lets
    // admission run RBF or emit an accurate `OutPointError::Dead` instead of
    // dropping the entry with a false `OutPointError::Unknown`.
    let block_on_pool_spender =
        !(matches!(entry.phase, Phase::Waiting(_)) && entry.source.requires_known_producer());
    if block_on_pool_spender
        && state.spenders.contains_key(&key)
        && (entry.transaction.cell_deps().is_empty()
            || entry.transaction.input_pts_iter().any(|p| p == *point))
    {
        return Some(false);
    }
    let producer = state.owner(key.tx_hash())?;
    producer.accepted()?;
    Some((key.index() as usize) < producer.transaction.outputs().len())
}

enum Wake {
    Wait,
    Resolve(Source),
    Lost(OutPoint),
}

/// Planning and commit stop at the same decisive fact. A trusted waiter
/// must still check for a lost producer after a merely pending one.
fn readiness(
    entry: &Entry,
    mut available: impl FnMut(&OutPoint) -> Result<bool, Error>,
    pending: impl Fn(&OutPoint) -> bool,
) -> Result<Wake, Error> {
    match &entry.phase {
        Phase::Waiting(keys) => {
            let mut action = Wake::Resolve(entry.source);
            for point in keys {
                if available(point)? {
                    continue;
                }
                if !entry.source.requires_known_producer() {
                    return Ok(Wake::Wait);
                }
                if !pending(point) {
                    return Ok(Wake::Lost(point.clone()));
                }
                action = Wake::Wait;
            }
            Ok(action)
        }
        Phase::Replaced(triggers) if triggers.is_ready(available)? => {
            Ok(Wake::Resolve(Source::Recovery))
        }
        _ => Ok(Wake::Wait),
    }
}

fn has_pending_producer(state: &AuthorityState, point: &OutPoint) -> bool {
    pending_producer(
        state.owner(&hash_key(&point.tx_hash())).map(Arc::as_ref),
        point,
    )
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

    // Off-lock pre-warm: run `readiness` purely to populate `cells` via the DB
    // lookup closure before acquiring the writer lock; the final action is
    // recomputed atomically under `state.write()` below.
    let mut cells = HashMap::new();
    for entry in &entries {
        readiness(
            entry,
            |point| {
                let live = pool_available(&store.state_read(), entry, point);
                Ok(live.unwrap_or_else(|| {
                    if let Some(&cached) = cells.get(point) {
                        cached
                    } else {
                        let found = lookup(&snapshot, point);
                        cells.insert(point.clone(), found);
                        found
                    }
                }))
            },
            |point| has_pending_producer(&store.state_read(), point),
        )?;
    }

    let (_, batch) = store.commit_with(|tx| {
        if tx.state.view != view {
            return Err(Error::Stale);
        }
        let Some(row) = tx.state.waiters.get(&key) else {
            return Err(Error::Stale);
        };
        if row.wake.as_ref().is_none_or(|wake| wake.pass != pass) {
            return Err(Error::Stale);
        }

        let mut edits = Vec::new();
        let mut effects = Vec::new();
        for original in &entries {
            let hash = original.hash_bytes();
            // Re-registration records the current pass as its lower bound.
            // A replacement cannot belong to the page we are advancing.
            if !tx
                .state
                .owner(&hash)
                .is_some_and(|current| Arc::ptr_eq(current, original))
            {
                continue;
            }
            let action = readiness(
                original,
                |point| {
                    // A concurrent change can expose a previously unvisited key.
                    // Never infer absence from a missing probe.
                    pool_available(tx.state, original, point)
                        .or_else(|| cells.get(point).copied())
                        .ok_or(Error::Stale)
                },
                |point| has_pending_producer(tx.state, point),
            )?;
            match action {
                Wake::Wait => {}
                Wake::Lost(point) => {
                    effects.push(Effect::removed(
                        original,
                        Reject::Resolve(OutPointError::Unknown(point)),
                        None,
                    )?);
                    edits.push(OwnerEdit::remove(hash, Arc::clone(original)));
                }
                Wake::Resolve(source) => {
                    let next = Entry::try_new(
                        Arc::clone(&original.transaction),
                        original.arrival,
                        source,
                        Phase::Resolve,
                    )?;
                    edits.push(OwnerEdit::new(hash, Some(Arc::clone(original)), Some(next)));
                }
            }
        }

        tx.commit_edits(edits, Vec::new(), effects, Class::Trusted)?;
        tx.advance_wake(&key, pass, after);
        Ok(())
    })?;
    Ok(batch)
}
