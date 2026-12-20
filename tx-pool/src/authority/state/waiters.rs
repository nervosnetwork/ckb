//! Dependency waiter index, preflight checks, registration and monotonic
//! wake-pass pagination for [`AuthorityState`].

use super::{AuthorityState, CommitOutcome, OwnerEdit};
use crate::authority::model::{Entry, Error, OutPointKey, Phase};
use ckb_types::packed::OutPoint;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, hash_map::Entry as MapEntry},
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

pub(in crate::authority) const WAKE_PAGE: usize = 32;

#[derive(Clone, Debug)]
pub(in crate::authority) struct WakeCursor {
    pub(in crate::authority) pass: u64,
    pub(in crate::authority) after: Option<[u8; 32]>,
}

/// Waiting and replacement-history entries watching one `OutPoint`.
#[derive(Debug, Default)]
pub(in crate::authority) struct WaitRow {
    /// Owner hash -> `wait_after_pass`. An entry can wake only when `pass > wait_after_pass`.
    pub(in crate::authority) waiters: BTreeMap<[u8; 32], u64>,
    pub(in crate::authority) wake: Option<WakeCursor>,
    pub(in crate::authority) next_pass: u64,
}

impl WaitRow {
    pub(in crate::authority) fn wake_candidates(
        &self,
        pass: u64,
        after: Option<&[u8; 32]>,
    ) -> impl Iterator<Item = &[u8; 32]> {
        self.waiters
            .range::<[u8; 32], _>((after.map_or(Unbounded, Excluded), Unbounded))
            .filter_map(move |(hash, wait_after)| (pass > *wait_after).then_some(hash))
    }

    pub(in crate::authority) fn is_empty(&self) -> bool {
        self.waiters.is_empty() && self.wake.is_none()
    }
}

fn for_each_derived_wake_key(
    edits: &[OwnerEdit],
    mut visit: impl FnMut(OutPointKey) -> Result<(), Error>,
) -> Result<(), Error> {
    for edit in edits {
        if edit.after.is_none()
            && let Some(before) = edit.before.as_ref().filter(|e| e.preaccepted())
        {
            for idx in 0..before.transaction.outputs().len() {
                visit(OutPointKey::from_parts(edit.hash, idx as u32))?;
            }
        }
        for entry in edit
            .before
            .iter()
            .chain(&edit.after)
            .filter(|e| e.accepted().is_some())
        {
            for idx in 0..entry.transaction.outputs().len() {
                visit(OutPointKey::from_parts(edit.hash, idx as u32))?;
            }
            for point in entry.transaction.input_pts_iter() {
                visit(OutPointKey::from_out_point(&point))?;
            }
        }
    }
    Ok(())
}

impl AuthorityState {
    pub(super) fn preflight_waiters(
        &self,
        edits: &[OwnerEdit],
        wake_keys: &[OutPointKey],
    ) -> Result<(), Error> {
        let check_key = |key: &OutPointKey| -> Result<(), Error> {
            if let Some(row) = self.waiters.get(key) {
                row.next_pass
                    .checked_add(1)
                    .ok_or(Error::Fault("wake pass"))?;
            }
            Ok(())
        };
        for key in wake_keys {
            check_key(key)?;
        }
        for_each_derived_wake_key(edits, |key| check_key(&key))?;
        for edit in edits {
            if let Some(after) = &edit.after
                && let Phase::Replaced(triggers) = &after.phase
            {
                for key in triggers.keys() {
                    check_key(&OutPointKey::from_out_point(key))?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn collect_derived_wake_keys(
        &self,
        edits: &[OwnerEdit],
        had_waiters: bool,
        extra_wake_keys: &mut Vec<OutPointKey>,
    ) -> Result<(), Error> {
        let creating_waiters = edits.iter().any(|edit| {
            edit.after
                .as_ref()
                .is_some_and(|e| matches!(e.phase, Phase::Waiting(_) | Phase::Replaced(_)))
        });
        if creating_waiters {
            for_each_derived_wake_key(edits, |key| {
                extra_wake_keys.push(key);
                Ok(())
            })?;
        } else if had_waiters {
            let waiters = &self.waiters;
            for_each_derived_wake_key(edits, |key| {
                if waiters.contains_key(&key) {
                    extra_wake_keys.push(key);
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(super) fn register_and_fire_waiters(
        &mut self,
        mut had_waiters: bool,
        new_wait_entries: Vec<([u8; 32], Arc<Entry>)>,
        extra_wake_keys: Vec<OutPointKey>,
        outcome: &mut CommitOutcome,
    ) -> Result<(), Error> {
        if !new_wait_entries.is_empty() {
            let needs_wake_set = !extra_wake_keys.is_empty()
                && new_wait_entries
                    .iter()
                    .any(|(_, entry)| matches!(entry.phase, Phase::Replaced(_)));
            let wake_set: HashSet<OutPointKey> = if needs_wake_set {
                extra_wake_keys.iter().copied().collect()
            } else {
                HashSet::new()
            };
            for (hash, entry) in new_wait_entries {
                match &entry.phase {
                    Phase::Waiting(keys) => {
                        for key in keys {
                            self.add_waiter(OutPointKey::from_out_point(key), hash, false)?;
                            had_waiters = true;
                        }
                    }
                    Phase::Replaced(triggers) => {
                        for key in triggers.keys() {
                            let point_key = OutPointKey::from_out_point(key);
                            let spent = self.spenders.contains_key(&point_key);
                            let deferred = wake_set.contains(&point_key)
                                && triggers.defer_creation_event(spent);
                            self.add_waiter(point_key, hash, deferred)?;
                            had_waiters = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if had_waiters && !extra_wake_keys.is_empty() && !self.waiters.is_empty() {
            let mut seen_wakes = HashSet::new();
            for key in extra_wake_keys {
                if self.waiters.contains_key(&key)
                    && seen_wakes.insert(key)
                    && self.start_wake(&key)?
                {
                    outcome.maintenance_ready = true;
                }
            }
        }
        Ok(())
    }

    fn add_waiter(
        &mut self,
        key: OutPointKey,
        hash: [u8; 32],
        defer_pass: bool,
    ) -> Result<(), Error> {
        let wake_epoch = self.wake_epoch;
        match self.waiters.entry(key) {
            MapEntry::Occupied(mut entry) => {
                let row = entry.get_mut();
                let wait_after_pass = row
                    .next_pass
                    .checked_add(u64::from(defer_pass))
                    .ok_or(Error::Fault("wake pass"))?;
                row.waiters.insert(hash, wait_after_pass);
            }
            MapEntry::Vacant(entry) => {
                let wait_after_pass = wake_epoch
                    .checked_add(u64::from(defer_pass))
                    .ok_or(Error::Fault("wake pass"))?;
                entry.insert(WaitRow {
                    waiters: BTreeMap::from([(hash, wait_after_pass)]),
                    wake: None,
                    next_pass: wake_epoch,
                });
            }
        }
        Ok(())
    }

    pub(super) fn remove_waiter_keys(&mut self, hash: &[u8; 32], keys: &BTreeSet<OutPoint>) {
        for key in keys {
            let point_key = OutPointKey::from_out_point(key);
            if let MapEntry::Occupied(mut entry) = self.waiters.entry(point_key) {
                let row = entry.get_mut();
                row.waiters.remove(hash);
                if row.waiters.is_empty() && row.wake.take().is_some() {
                    self.dirty_wakes.remove(&point_key);
                }
                if row.is_empty() {
                    entry.remove();
                }
            }
        }
    }

    pub(in crate::authority) fn start_wake(&mut self, key: &OutPointKey) -> Result<bool, Error> {
        let Some(row) = self.waiters.get_mut(key).filter(|r| !r.waiters.is_empty()) else {
            return Ok(false);
        };
        let was_queued = row.wake.is_some();
        let pass = row
            .next_pass
            .checked_add(1)
            .ok_or(Error::Fault("wake pass"))?;
        let eligible = row.waiters.values().any(|wait_after| pass > *wait_after);
        // Consume even a deferred event so the next event is eligible.
        row.next_pass = pass;
        self.wake_epoch = self.wake_epoch.max(pass);
        if !eligible {
            return Ok(false);
        }
        row.wake = Some(WakeCursor { pass, after: None });
        if !was_queued {
            self.dirty_wakes.insert(*key);
        }
        Ok(true)
    }

    pub(in crate::authority) fn advance_wake(
        &mut self,
        key: &OutPointKey,
        pass: u64,
        after: Option<[u8; 32]>,
    ) {
        let MapEntry::Occupied(mut entry) = self.waiters.entry(*key) else {
            return;
        };
        let row = entry.get_mut();
        if row.wake.as_ref().is_none_or(|w| w.pass != pass) {
            return;
        }
        if row.wake_candidates(pass, after.as_ref()).next().is_some() {
            row.wake = Some(WakeCursor { pass, after });
        } else {
            row.wake = None;
            self.dirty_wakes.remove(key);
        }
        if row.is_empty() {
            entry.remove();
        }
        self.record_mutation(None);
    }
}
