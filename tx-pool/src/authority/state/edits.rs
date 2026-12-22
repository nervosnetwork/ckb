//! Owner edit preflight validation and atomic index transitions for [`AuthorityState`].

use super::{
    AuthorityState, CommitOutcome, checked_dec, checked_inc, clear_if_owner,
    descendants::PreparedGraphUpdate, insert_reader, remove_reader,
};
use crate::{
    authority::{
        budget::{Limits, UsageTransition},
        eviction::EvictionKey,
        membership::Aggregate,
        model::{Accepted, Entry, Error, OutPointKey, Phase, Status, proposal_key},
        queue::{Queues, WorkStage},
    },
    util::{FastHashMap, FastHashSet, OutPointMap, fast_hash_map},
};
use std::{collections::BTreeSet, sync::Arc, time::Instant};

enum OwnerTransition {
    Insert(Arc<Entry>),
    Remove(Arc<Entry>),
    /// Any `Some -> Some` transition where at most one side is `Accepted`.
    Replace {
        before: Arc<Entry>,
        after: Arc<Entry>,
    },
    /// Promote `None` or a non-`Accepted` owner into `Accepted` with its
    /// precomputed inclusive ancestor aggregate and proposal status.
    Admit {
        before: Option<Arc<Entry>>,
        after: Arc<Entry>,
        ancestors: Aggregate,
        status: Status,
    },
    /// The sole legal `Accepted -> Accepted` transition: adjust live pool
    /// parents while keeping transaction, arrival, source, resolution, fee,
    /// size, cycles, timestamp and proposal status identical by construction.
    UpdateAcceptedParents {
        before: Arc<Entry>,
        after: Arc<Entry>,
    },
}

/// One validated owner transition passed into `AuthorityState::apply_edits`.
///
/// Sealed constructors make arbitrary `Accepted -> Accepted` drift
/// unrepresentable: accepted owners can only adjust live pool parents via
/// [`OwnerEdit::update_accepted_parents`].
pub(in crate::authority) struct OwnerEdit {
    pub(in crate::authority) hash: [u8; 32],
    transition: OwnerTransition,
}

impl OwnerEdit {
    pub(in crate::authority) fn insert(hash: [u8; 32], after: Arc<Entry>) -> Self {
        Self {
            hash,
            transition: OwnerTransition::Insert(after),
        }
    }

    pub(in crate::authority) fn remove(hash: [u8; 32], before: Arc<Entry>) -> Self {
        Self {
            hash,
            transition: OwnerTransition::Remove(before),
        }
    }

    pub(in crate::authority) fn replace(
        hash: [u8; 32],
        before: Arc<Entry>,
        after: Arc<Entry>,
    ) -> Result<Self, Error> {
        if before.accepted().is_some() && after.accepted().is_some() {
            return Err(Error::Fault("illegal accepted-to-accepted replacement"));
        }
        Ok(Self {
            hash,
            transition: OwnerTransition::Replace { before, after },
        })
    }

    pub(in crate::authority) fn from_pair(
        hash: [u8; 32],
        before: Option<Arc<Entry>>,
        after: Option<Arc<Entry>>,
    ) -> Result<Option<Self>, Error> {
        match (before, after) {
            (None, None) => Ok(None),
            (None, Some(after)) => Ok(Some(Self::insert(hash, after))),
            (Some(before), None) => Ok(Some(Self::remove(hash, before))),
            (Some(before), Some(after)) if Arc::ptr_eq(&before, &after) => Ok(None),
            (Some(before), Some(after)) => Self::replace(hash, before, after).map(Some),
        }
    }

    pub(in crate::authority) fn admit(
        hash: [u8; 32],
        before: Option<Arc<Entry>>,
        after: Arc<Entry>,
        ancestors: Aggregate,
        status: Status,
    ) -> Result<Self, Error> {
        if before.as_deref().and_then(Entry::accepted).is_some() || after.accepted().is_none() {
            return Err(Error::Fault("illegal admission transition"));
        }
        Ok(Self {
            hash,
            transition: OwnerTransition::Admit {
                before,
                after,
                ancestors,
                status,
            },
        })
    }

    pub(in crate::authority) fn update_accepted_parents(
        before: Arc<Entry>,
        parents: BTreeSet<[u8; 32]>,
    ) -> Result<Self, Error> {
        let after = before.try_with_parents(parents)?;
        Ok(Self {
            hash: before.hash_bytes(),
            transition: OwnerTransition::UpdateAcceptedParents { before, after },
        })
    }

    /// Upgrade an accepted removal into replacement-history retention.
    pub(in crate::authority) fn retain_as_history(
        &mut self,
        record: Arc<Entry>,
    ) -> Result<(), Error> {
        if !matches!(record.phase, Phase::Replaced(_)) {
            return Err(Error::Fault("history record must be replaced"));
        }
        let prev = std::mem::replace(
            &mut self.transition,
            OwnerTransition::Insert(Arc::clone(&record)),
        );
        match prev {
            OwnerTransition::Remove(before) => {
                self.transition = OwnerTransition::Replace {
                    before,
                    after: record,
                };
                Ok(())
            }
            other => {
                self.transition = other;
                Err(Error::Fault("history retention requires removal edit"))
            }
        }
    }

    pub(in crate::authority) fn before_arc(&self) -> Option<&Arc<Entry>> {
        match &self.transition {
            OwnerTransition::Insert(_) => None,
            OwnerTransition::Remove(before)
            | OwnerTransition::Replace { before, .. }
            | OwnerTransition::UpdateAcceptedParents { before, .. } => Some(before),
            OwnerTransition::Admit { before, .. } => before.as_ref(),
        }
    }

    pub(in crate::authority) fn after_arc(&self) -> Option<&Arc<Entry>> {
        match &self.transition {
            OwnerTransition::Remove(_) => None,
            OwnerTransition::Insert(after)
            | OwnerTransition::Replace { after, .. }
            | OwnerTransition::Admit { after, .. }
            | OwnerTransition::UpdateAcceptedParents { after, .. } => Some(after),
        }
    }

    pub(in crate::authority) fn before(&self) -> Option<&Entry> {
        self.before_arc().map(Arc::as_ref)
    }

    pub(in crate::authority) fn after(&self) -> Option<&Entry> {
        self.after_arc().map(Arc::as_ref)
    }

    pub(in crate::authority) fn before_accepted(&self) -> Option<&Accepted> {
        self.before().and_then(Entry::accepted)
    }

    pub(in crate::authority) fn after_accepted(&self) -> Option<&Accepted> {
        self.after().and_then(Entry::accepted)
    }

    pub(in crate::authority) fn affects_accepted(&self) -> bool {
        self.before_accepted().is_some() || self.after_accepted().is_some()
    }

    pub(in crate::authority) fn ancestors(&self) -> Option<Aggregate> {
        match self.transition {
            OwnerTransition::Admit { ancestors, .. } => Some(ancestors),
            _ => None,
        }
    }

    pub(in crate::authority) fn is_parent_update(&self) -> bool {
        matches!(
            self.transition,
            OwnerTransition::UpdateAcceptedParents { .. }
        )
    }

    pub(in crate::authority) fn retires_accepted(&self) -> bool {
        self.before_accepted().is_some() && self.after_accepted().is_none()
    }

    pub(in crate::authority) fn is_simple_accepted_add(&self) -> bool {
        self.before_accepted().is_none() && self.after_accepted().is_some()
    }
}

/// Stack-first batch of owner edits carrying optional eviction boundary hints
/// and precomputed candidate ancestors. Keeping `One` and `Many` as disjoint
/// enum variants keeps `EditBatch` compact on the single-owner fast path with
/// zero heap allocation.
pub(in crate::authority) enum EditBatch {
    One {
        edit: OwnerEdit,
        precomputed_ancestors: Option<FastHashSet<[u8; 32]>>,
    },
    Many {
        edits: Vec<OwnerEdit>,
        first_pending: Option<EvictionKey>,
        precomputed_ancestors: Option<([u8; 32], FastHashSet<[u8; 32]>)>,
    },
}

impl EditBatch {
    pub(in crate::authority) fn one(edit: OwnerEdit) -> Self {
        Self::One {
            edit,
            precomputed_ancestors: None,
        }
    }

    pub(in crate::authority) fn one_with_ancestors(
        edit: OwnerEdit,
        ancestors: FastHashSet<[u8; 32]>,
    ) -> Self {
        let precomputed_ancestors =
            (edit.is_simple_accepted_add() && !ancestors.is_empty()).then_some(ancestors);
        Self::One {
            edit,
            precomputed_ancestors,
        }
    }

    pub(in crate::authority) fn many(edits: Vec<OwnerEdit>) -> Self {
        Self::many_with_plan(edits, None, None)
    }

    pub(in crate::authority) fn many_with_plan(
        edits: Vec<OwnerEdit>,
        first_pending: Option<EvictionKey>,
        precomputed_ancestors: Option<([u8; 32], FastHashSet<[u8; 32]>)>,
    ) -> Self {
        Self::Many {
            edits,
            first_pending,
            precomputed_ancestors,
        }
    }

    pub(in crate::authority) fn as_slice(&self) -> &[OwnerEdit] {
        match self {
            Self::One { edit, .. } => std::slice::from_ref(edit),
            Self::Many { edits, .. } => edits,
        }
    }

    pub(in crate::authority) fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    fn take_precomputed_ancestors(&mut self) -> Option<([u8; 32], FastHashSet<[u8; 32]>)> {
        match self {
            Self::One {
                edit,
                precomputed_ancestors,
            } => precomputed_ancestors
                .take()
                .map(|ancestors| (edit.hash, ancestors)),
            Self::Many {
                precomputed_ancestors,
                ..
            } => precomputed_ancestors.take(),
        }
    }
}

type WaiterEntry = ([u8; 32], Arc<Entry>);

#[derive(Default)]
struct RevisionFlags {
    touches_accepted: bool,
    detaches_accepted: bool,
    touches_proposed: bool,
}

#[derive(Clone, Copy)]
struct EditFlags {
    is_new: bool,
    removing: bool,
    same_preaccepted: bool,
    same_deadline: bool,
    same_peer: bool,
}

impl AuthorityState {
    /// Check all recoverable preflight conditions BEFORE reserving outbox
    /// notices or mutating live state, returning the verified net account
    /// transition for [`Self::apply_edits`].
    pub(in crate::authority) fn preflight_edits(
        &self,
        edits: &[OwnerEdit],
        limits: &Limits,
        now: Instant,
        wake_keys: &[OutPointKey],
    ) -> Result<UsageTransition, Error> {
        let mut new_owners = 0usize;
        let mut new_accepted_spenders = 0usize;
        let mut touches_accepted = false;
        let mut detaches_accepted = false;
        let mut seen_hashes = (edits.len() > 1).then(|| fast_hash_map(edits.len()));
        for edit in edits {
            let actual = self.owners.get(&edit.hash);
            if actual.map(Arc::as_ptr) != edit.before_arc().map(Arc::as_ptr) {
                return Err(Error::Fault("edit before-owner mismatch"));
            }
            if let Some(map) = &mut seen_hashes
                && map.insert(edit.hash, edit).is_some()
            {
                return Err(Error::Fault("duplicate edit hash"));
            }
            let had_accepted = edit.before_accepted().is_some();
            let has_accepted = edit.after_accepted().is_some();
            touches_accepted |= had_accepted || has_accepted;
            detaches_accepted |= had_accepted;
            if let Some(after) = edit.after() {
                if !edit.is_parent_update() {
                    new_owners = new_owners.saturating_add(1);
                    if has_accepted {
                        new_accepted_spenders = new_accepted_spenders.saturating_add(1);
                    }
                }
                if matches!(after.phase, Phase::Waiting(_) | Phase::Replaced(_))
                    && self.wake_epoch == u64::MAX
                {
                    return Err(Error::Fault("wake pass"));
                }
            }
        }
        if touches_accepted && self.accepted_revision == u64::MAX {
            return Err(Error::Fault("accepted revision"));
        }
        if detaches_accepted && self.accepted_detach_revision == u64::MAX {
            return Err(Error::Fault("accepted removal revision"));
        }
        for key in wake_keys {
            if self
                .waiters
                .get(key)
                .is_some_and(|row| row.next_pass == u64::MAX)
            {
                return Err(Error::Fault("wake pass"));
            }
        }
        if new_owners > 0 {
            self.preflight_owner_conflicts(
                edits,
                seen_hashes.as_ref(),
                new_owners,
                new_accepted_spenders,
                now,
            )?;
        }
        self.usage.plan_edits(edits, limits)
    }

    fn preflight_owner_conflicts(
        &self,
        edits: &[OwnerEdit],
        changes: Option<&FastHashMap<[u8; 32], &OwnerEdit>>,
        new_owners: usize,
        new_accepted_spenders: usize,
        now: Instant,
    ) -> Result<(), Error> {
        let edit_for = |hash: &[u8; 32]| -> Option<&OwnerEdit> {
            changes.and_then(|map| map.get(hash).copied())
        };
        let mut new_proposals = if new_owners > 1 {
            fast_hash_map(new_owners)
        } else {
            FastHashMap::default()
        };
        let mut new_spenders = OutPointMap::default();
        for edit in edits {
            if edit.is_parent_update() {
                continue;
            }
            let Some(after) = edit.after() else {
                continue;
            };
            let proposal = proposal_key(&edit.hash);
            let existing_proposal_conflict = self
                .proposals
                .get(&proposal)
                .filter(|other| **other != edit.hash)
                .is_some_and(|other| {
                    changes.is_none()
                        || edit_for(other).is_none_or(|other_edit| other_edit.after().is_some())
                });
            let batch_proposal_conflict = new_owners > 1
                && new_proposals
                    .insert(proposal, edit.hash)
                    .is_some_and(|prev| prev != edit.hash);
            if existing_proposal_conflict || batch_proposal_conflict {
                return Err(Error::Full("proposal short-ID collision".into()));
            }
            if after
                .preaccepted_peer()
                .is_some_and(|peer| self.is_peer_banned(peer, now))
            {
                return Err(Error::Full("peer is banned".into()));
            }
            if let Some(accepted) = after.accepted() {
                for cell in &accepted.resolution.inputs {
                    let key = OutPointKey::from_out_point(&cell.out_point);
                    let existing_spender_conflict = self
                        .spenders
                        .get(&key)
                        .filter(|other| **other != edit.hash)
                        .is_some_and(|other| {
                            changes.is_none()
                                || edit_for(other)
                                    .is_none_or(|other_edit| !other_edit.retires_accepted())
                        });
                    let batch_spender_conflict = new_accepted_spenders > 1
                        && new_spenders
                            .insert(key, edit.hash)
                            .is_some_and(|prev| prev != edit.hash);
                    if existing_spender_conflict || batch_spender_conflict {
                        return Err(Error::Fault("multiple accepted spenders"));
                    }
                }
            }
        }
        Ok(())
    }

    /// Apply preflighted edits in three passes so wakeups see the final graph.
    /// 1. For each edit detach its old owner, install its replacement and update indexes.
    /// 2. Register new `Waiting`/`Replaced` rows against the final `spenders` table.
    /// 3. Fire dependency wakes when waiters exist.
    pub(in crate::authority) fn apply_edits(
        &mut self,
        mut batch: EditBatch,
        mut extra_wake_keys: Vec<OutPointKey>,
        usage: UsageTransition,
        queues: &Queues,
        outcome: &mut CommitOutcome,
    ) -> Result<(), Error> {
        let precomputed_ancestors = batch.take_precomputed_ancestors();
        let edit_slice = batch.as_slice();
        let had_waiters = !self.waiters.is_empty();
        self.collect_derived_wake_keys(edit_slice, had_waiters, &mut extra_wake_keys);

        let PreparedGraphUpdate {
            descendants: descendants_update,
            invalidates_ranks,
        } = self.prepare_descendants_update(edit_slice, precomputed_ancestors)?;
        // Unrelated history may outlive many blocks. Only a matching wake
        // key couples an otherwise independent insert to the waiter index.
        let pure_leaf_insert = if extra_wake_keys.is_empty() {
            match edit_slice {
                [edit]
                    if edit.before().is_none()
                        && edit.after_accepted().is_some_and(|v| v.parents.is_empty()) =>
                {
                    Some(edit.hash)
                }
                _ => None,
            }
        } else {
            None
        };

        if invalidates_ranks {
            self.invalidate_ranks(&mut outcome.retired.ranks);
        }
        let skip_rank_updates = self.unproposed_ranks.is_none();

        let (first_pending, one, many) = match batch {
            EditBatch::One { edit, .. } => (None, Some(edit), Vec::new().into_iter()),
            EditBatch::Many {
                edits,
                first_pending,
                ..
            } => (first_pending, None, edits.into_iter()),
        };
        // Remember the pre-edit boundary first. Attaching a cheaper
        // pending owner below will move it back in the same commit.
        if let Some(start) = first_pending {
            self.pending_eviction_start = Some(start);
        }
        let mut new_wait_entries = Vec::new();
        let mut revisions = RevisionFlags::default();
        for edit in one.into_iter().chain(many) {
            self.apply_one_edit(
                edit,
                queues,
                skip_rank_updates,
                &mut new_wait_entries,
                &mut revisions,
                outcome,
            )?;
        }

        if let Some(update) = descendants_update {
            self.finish_descendants_update(update)?;
        }

        if !new_wait_entries.is_empty() || (had_waiters && !extra_wake_keys.is_empty()) {
            self.register_and_fire_waiters(
                had_waiters,
                new_wait_entries,
                extra_wake_keys,
                outcome,
            )?;
        }

        if revisions.touches_accepted {
            self.accepted_revision = self
                .accepted_revision
                .checked_add(1)
                .ok_or(Error::Fault("accepted revision"))?;
        }
        if revisions.detaches_accepted {
            self.accepted_detach_revision = self
                .accepted_detach_revision
                .checked_add(1)
                .ok_or(Error::Fault("accepted removal revision"))?;
        }
        if revisions.touches_proposed {
            self.proposed_revision = self.proposed_revision.wrapping_add(1);
        }

        if self.usage.apply_transition(usage) {
            outcome.maintenance_ready = true;
        }
        self.record_mutation(pure_leaf_insert);
        Ok(())
    }

    fn apply_one_edit(
        &mut self,
        edit: OwnerEdit,
        queues: &Queues,
        skip_rank_updates: bool,
        new_wait_entries: &mut Vec<([u8; 32], Arc<Entry>)>,
        revisions: &mut RevisionFlags,
        outcome: &mut CommitOutcome,
    ) -> Result<(), Error> {
        let hash = edit.hash;
        let (before, after, ancestors, after_status_hint) = match edit.transition {
            OwnerTransition::UpdateAcceptedParents { before, after } => {
                self.apply_parent_update(
                    hash,
                    before,
                    after,
                    skip_rank_updates,
                    revisions,
                    outcome,
                );
                return Ok(());
            }
            OwnerTransition::Insert(after) => (None, Some(after), None, None),
            OwnerTransition::Remove(before) => (Some(before), None, None, None),
            OwnerTransition::Replace { before, after } => (Some(before), Some(after), None, None),
            OwnerTransition::Admit {
                before,
                after,
                ancestors,
                status,
            } => (before, Some(after), Some(ancestors), Some(status)),
        };

        let before_status = before.as_deref().and_then(|entry| {
            entry
                .accepted()
                .map(|accepted| accepted.status(&entry.transaction, &self.snapshot))
        });
        let after_status = after.as_deref().and_then(|entry| {
            entry.accepted().map(|accepted| {
                after_status_hint
                    .unwrap_or_else(|| accepted.status(&entry.transaction, &self.snapshot))
            })
        });
        let had_accepted = before_status.is_some();
        let has_accepted = after_status.is_some();
        let affects_accepted = had_accepted || has_accepted;
        revisions.touches_accepted |= affects_accepted;
        revisions.detaches_accepted |= had_accepted;
        revisions.touches_proposed |=
            before_status == Some(Status::Proposed) || after_status == Some(Status::Proposed);

        if affects_accepted {
            outcome.template_changed = true;
            if !skip_rank_updates
                && let Some(ranks) = &mut self.unproposed_ranks
                && !ranks.update(
                    before.as_deref().zip(before_status),
                    after.as_deref().zip(after_status),
                    ancestors,
                )
            {
                self.invalidate_ranks(&mut outcome.retired.ranks);
            }
        }
        if after
            .as_ref()
            .is_some_and(|e| WorkStage::for_phase(&e.phase).is_some())
        {
            outcome.work_ready = true;
        }

        let flags = EditFlags {
            is_new: before.is_none(),
            removing: after.is_none(),
            same_preaccepted: before.as_deref().is_some_and(Entry::preaccepted)
                && after.as_deref().is_some_and(Entry::preaccepted),
            same_deadline: before.as_deref().and_then(Entry::preaccepted_deadline)
                == after.as_deref().and_then(Entry::preaccepted_deadline),
            same_peer: before.as_deref().and_then(Entry::preaccepted_peer)
                == after.as_deref().and_then(Entry::preaccepted_peer),
        };
        if let Some(old) = &before {
            self.detach_owner(hash, old, before_status, flags, queues, outcome)?;
        }
        if let Some(new) = after
            && let Some(waiter) =
                self.attach_owner(hash, new, after_status, flags, queues, outcome)?
        {
            new_wait_entries.push(waiter);
        }
        Ok(())
    }

    fn apply_parent_update(
        &mut self,
        hash: [u8; 32],
        before: Arc<Entry>,
        after: Arc<Entry>,
        skip_rank_updates: bool,
        revisions: &mut RevisionFlags,
        outcome: &mut CommitOutcome,
    ) {
        let (Some(before_acc), Some(after_acc)) = (before.accepted(), after.accepted()) else {
            return;
        };
        let status = before_acc.status(&before.transaction, &self.snapshot);
        revisions.touches_accepted = true;
        revisions.detaches_accepted = true;
        revisions.touches_proposed |= status == Status::Proposed;
        outcome.template_changed = true;
        if !skip_rank_updates
            && let Some(ranks) = &mut self.unproposed_ranks
            && !ranks.update(Some((&before, status)), Some((&after, status)), None)
        {
            self.invalidate_ranks(&mut outcome.retired.ranks);
        }
        for &parent in &before_acc.parents {
            if !after_acc.parents.contains(&parent) {
                remove_reader(&mut self.children, parent, &hash);
            }
        }
        for &parent in &after_acc.parents {
            if !before_acc.parents.contains(&parent) {
                insert_reader(&mut self.children, parent, hash);
            }
        }
        if let Some(retired) = self.owners.insert(hash, after) {
            outcome.retired.owners.push(retired);
        }
    }

    fn detach_owner(
        &mut self,
        hash: [u8; 32],
        old: &Arc<Entry>,
        before_status: Option<Status>,
        flags: EditFlags,
        queues: &Queues,
        outcome: &mut CommitOutcome,
    ) -> Result<(), Error> {
        if WorkStage::for_phase(&old.phase).is_some() {
            queues.remove(old);
        }
        if !flags.same_preaccepted && old.preaccepted() {
            self.preaccepted_owners.remove(&hash);
        }
        if matches!(old.phase, Phase::Waiting(_)) {
            self.waiting_owners.remove(&hash);
        }
        if !flags.same_deadline
            && let Some(deadline) = old.preaccepted_deadline()
        {
            self.deadlines.remove(&(deadline, hash));
        }
        if !flags.same_peer
            && let Some(peer) = old.preaccepted_peer()
            && let Some(members) = self.peer_members.get_mut(&peer)
        {
            members.remove(&hash);
            if members.is_empty() {
                self.peer_members.remove(&peer);
            }
        }
        match &old.phase {
            Phase::Accepted(accepted) => {
                if let Some(status) = before_status {
                    self.remove_proposal_band(status)?;
                }
                self.accepted_times.remove(&(accepted.timestamp, hash));
                let key = EvictionKey::new(accepted, old.arrival, hash);
                self.eviction_bounds.remove(&key);
                for cell in &accepted.resolution.inputs {
                    let key = OutPointKey::from_out_point(&cell.out_point);
                    if clear_if_owner(&mut self.spenders, key, hash)
                        && self.cell_deps.contains_key(&key)
                    {
                        checked_dec(&mut self.spent_deps_count, "spent dep count")?;
                    }
                }
                for key in accepted.dep_keys() {
                    if remove_reader(&mut self.cell_deps, key, &hash)
                        && self.spenders.contains_key(&key)
                    {
                        checked_dec(&mut self.spent_deps_count, "spent dep count")?;
                    }
                }
                for &parent in &accepted.parents {
                    remove_reader(&mut self.children, parent, &hash);
                }
            }
            Phase::Waiting(keys) => self.remove_waiter_keys(&hash, keys),
            Phase::Replaced(triggers) => {
                self.history_by_arrival.remove(&(old.arrival, hash));
                self.remove_waiter_keys(&hash, triggers.keys());
            }
            Phase::Resolve | Phase::Verify(_) => {}
        }
        if flags.removing {
            clear_if_owner(&mut self.proposals, proposal_key(&hash), hash);
            if let Some(retired) = self.owners.remove(&hash) {
                outcome.retired.owners.push(retired);
            }
        }
        Ok(())
    }

    fn attach_owner(
        &mut self,
        hash: [u8; 32],
        new: Arc<Entry>,
        after_status: Option<Status>,
        flags: EditFlags,
        queues: &Queues,
        outcome: &mut CommitOutcome,
    ) -> Result<Option<WaiterEntry>, Error> {
        if !flags.same_preaccepted && new.preaccepted() {
            self.preaccepted_owners.insert(hash);
        }
        if matches!(new.phase, Phase::Waiting(_)) {
            self.waiting_owners.insert(hash);
        }
        if !flags.same_deadline
            && let Some(deadline) = new.preaccepted_deadline()
        {
            self.deadlines.insert((deadline, hash));
        }
        if !flags.same_peer
            && let Some(peer) = new.preaccepted_peer()
        {
            self.peer_members.entry(peer).or_default().insert(hash);
        }
        let mut new_waiter = None;
        match &new.phase {
            Phase::Accepted(accepted) => {
                if let Some(status) = after_status {
                    self.add_proposal_band(status)?;
                }
                self.accepted_times.insert((accepted.timestamp, hash));
                let key = EvictionKey::new(accepted, new.arrival, hash);
                if after_status == Some(Status::Pending)
                    && let Some(start) = &mut self.pending_eviction_start
                {
                    *start = (*start).min(key);
                }
                self.eviction_bounds.insert(key);
                for cell in &accepted.resolution.inputs {
                    let key = OutPointKey::from_out_point(&cell.out_point);
                    let had_spender = self.spenders.insert(key, hash).is_some();
                    if !had_spender && self.cell_deps.contains_key(&key) {
                        checked_inc(&mut self.spent_deps_count, "spent dep count")?;
                    }
                }
                for key in accepted.dep_keys() {
                    if insert_reader(&mut self.cell_deps, key, hash)
                        && self.spenders.contains_key(&key)
                    {
                        checked_inc(&mut self.spent_deps_count, "spent dep count")?;
                    }
                }
                for &parent in &accepted.parents {
                    insert_reader(&mut self.children, parent, hash);
                }
            }
            Phase::Waiting(_) | Phase::Replaced(_) => {
                if matches!(new.phase, Phase::Replaced(_)) {
                    self.history_by_arrival.insert((new.arrival, hash));
                }
                new_waiter = Some((hash, Arc::clone(&new)));
            }
            Phase::Resolve | Phase::Verify(_) => {}
        }
        if flags.is_new {
            self.proposals.insert(proposal_key(&hash), hash);
        }
        if WorkStage::for_phase(&new.phase).is_some() {
            queues.insert(&new);
        }
        if let Some(retired) = self.owners.insert(hash, new) {
            outcome.retired.owners.push(retired);
        }
        Ok(new_waiter)
    }
}
