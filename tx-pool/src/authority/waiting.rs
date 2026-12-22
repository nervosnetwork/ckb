//! Readiness checks and bounded paged wake commits for waiting and replaced owners.
//!
//! Chain-snapshot DB lookups run strictly off-lock (`block_offload`). The final
//! wake commit then rechecks live pool state and the lifecycle revision under
//! one short write guard before requeuing ready owners and advancing the cursor.

use super::{
    model::{Entry, Error, OutPointKey, Phase, Source},
    notice::{Batch, Class, Effect},
    state::{AuthorityState, OwnerEdit},
    store::{Store, WakePageSnapshot},
};
use crate::{
    error::Reject,
    util::{OutPointMap, out_point_map},
};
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
enum PoolProducer {
    Absent,
    Preaccepted(usize),
    Accepted(usize),
}

#[derive(Clone, Copy)]
struct PointSnapshot {
    spent: bool,
    producer: PoolProducer,
}

impl PointSnapshot {
    fn capture(state: &AuthorityState, key: OutPointKey) -> Self {
        let producer = match state.owner(key.tx_hash()) {
            Some(owner) if owner.accepted().is_some() => {
                PoolProducer::Accepted(owner.transaction.outputs().len())
            }
            Some(owner) if owner.preaccepted() => {
                PoolProducer::Preaccepted(owner.transaction.outputs().len())
            }
            _ => PoolProducer::Absent,
        };
        Self {
            spent: state.spenders.contains_key(&key),
            producer,
        }
    }

    fn pool_available(self, entry: &Entry, key: OutPointKey) -> Option<bool> {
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
            return Some(false);
        }
        match self.producer {
            PoolProducer::Accepted(outputs) => Some((key.index() as usize) < outputs),
            PoolProducer::Preaccepted(_) | PoolProducer::Absent => None,
        }
    }

    fn has_pending_producer(self, key: OutPointKey) -> bool {
        matches!(self.producer, PoolProducer::Preaccepted(outputs) if (key.index() as usize) < outputs)
    }
}

/// None requires a snapshot lookup, which must happen after dropping the guard.
///
/// Only inputs require exclusive use; pure `cell_dep` / expanded `dep_group`
/// references follow CKB's symmetric read-before-spend rule for both `Waiting`
/// and `Replaced`.
fn pool_available(state: &AuthorityState, entry: &Entry, key: OutPointKey) -> Option<bool> {
    PointSnapshot::capture(state, key).pool_available(entry, key)
}

enum Wake {
    Wait,
    Resolve(Source),
    Lost(OutPointKey),
}

/// Planning and commit stop at the same decisive fact. A trusted waiter
/// must still check for a lost producer after a merely pending one.
fn readiness(
    entry: &Entry,
    mut available: impl FnMut(OutPointKey) -> Result<bool, Error>,
    pending: impl Fn(OutPointKey) -> bool,
) -> Result<Wake, Error> {
    match &entry.phase {
        Phase::Waiting(keys) => {
            let mut action = Wake::Resolve(entry.source);
            for &key in keys {
                if available(key)? {
                    continue;
                }
                if !entry.source.requires_known_producer() {
                    return Ok(Wake::Wait);
                }
                if !pending(key) {
                    return Ok(Wake::Lost(key));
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

fn has_pending_producer(state: &AuthorityState, key: OutPointKey) -> bool {
    pending_producer(state.owner(key.tx_hash()).map(Arc::as_ref), key)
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

    // Snapshot pool availability for every wait key in the page under one short
    // read guard, then run `readiness` off-lock to populate `cells` via the DB
    // lookup closure (preserving exact short-circuiting) before committing.
    let pool_points = {
        let state = store.state_read();
        let mut points: OutPointMap<OutPointKey, PointSnapshot> = OutPointMap::default();
        for entry in &entries {
            if let Some(keys) = entry.wait_keys() {
                for &point_key in keys {
                    points
                        .entry(point_key)
                        .or_insert_with(|| PointSnapshot::capture(&state, point_key));
                }
            }
        }
        points
    };
    let mut cells = out_point_map(pool_points.len());
    for entry in &entries {
        readiness(
            entry,
            |point_key| {
                let live = pool_points
                    .get(&point_key)
                    .and_then(|snap| snap.pool_available(entry, point_key));
                Ok(live.unwrap_or_else(|| {
                    *cells
                        .entry(point_key)
                        .or_insert_with(|| lookup(&snapshot, &point_key.to_out_point()))
                }))
            },
            |point_key| {
                pool_points
                    .get(&point_key)
                    .is_some_and(|snap| snap.has_pending_producer(point_key))
            },
        )?;
    }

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
            let action = readiness(
                original,
                |point_key| {
                    // A concurrent change can expose a previously unvisited key.
                    // Never infer absence from a missing probe.
                    pool_available(tx.state(), original, point_key)
                        .or_else(|| cells.get(&point_key).copied())
                        .ok_or(Error::Stale)
                },
                |point_key| has_pending_producer(tx.state(), point_key),
            )?;
            match action {
                Wake::Wait => {}
                Wake::Lost(point_key) => {
                    effects.push(Effect::removed(
                        original,
                        Reject::Resolve(OutPointError::Unknown(point_key.to_out_point())),
                        None,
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

        tx.commit_edits(edits, Vec::new(), effects, Class::Trusted)?;
        tx.advance_wake(&key, pass, after);
        Ok(())
    })?;
    Ok(batch)
}
