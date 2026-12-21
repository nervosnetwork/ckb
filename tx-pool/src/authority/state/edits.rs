//! Owner edit preflight validation and atomic index transitions for [`AuthorityState`].

use super::{AuthorityState, CommitOutcome, clear_if_owner, insert_reader, remove_reader};
use crate::{
    authority::{
        budget::{Account, Amount, Limits},
        eviction::EvictionKey,
        membership::Aggregate,
        model::{Accepted, Entry, Error, OutPointKey, Phase, Status, proposal_key},
        queue::{Queues, WorkStage},
    },
    util::{FastHashMap, FastHashSet, OutPointMap, fast_hash_map},
};
use ckb_network::PeerIndex;
use std::{collections::BTreeSet, sync::Arc, time::Instant};

struct PeerUsageSnapshot {
    first: Option<(PeerIndex, Amount)>,
    extra: Vec<(PeerIndex, Amount)>,
}

impl PeerUsageSnapshot {
    fn into_iter(self) -> impl Iterator<Item = (PeerIndex, Amount)> {
        self.first.into_iter().chain(self.extra)
    }
}

#[derive(Default)]
struct EditPassState {
    new_wait_entries: Vec<([u8; 32], Arc<Entry>)>,
    rank_dirty: bool,
    single_affected: Option<[u8; 32]>,
    extra_affected: Vec<[u8; 32]>,
}

impl EditPassState {
    fn record_affected(&mut self, hash: [u8; 32], replaced_accepted: bool) {
        if replaced_accepted {
            self.rank_dirty = true;
        } else if !self.rank_dirty {
            if self.single_affected.is_none() {
                self.single_affected = Some(hash);
            } else {
                self.extra_affected.push(hash);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct PreservedIndexKeys {
    preaccepted: bool,
    deadline: bool,
    peer: bool,
    timestamp: bool,
    eviction_key: bool,
    resolved_cells: bool,
}

#[derive(Clone, Copy)]
struct IndexTransition<'a> {
    is_new: bool,
    removing: bool,
    preserved: PreservedIndexKeys,
    before_status: Option<Status>,
    after_status: Option<Status>,
    before_parents: Option<&'a BTreeSet<[u8; 32]>>,
}

/// One validated owner transition passed into `AuthorityState::apply_edits`.
pub(in crate::authority) struct OwnerEdit {
    pub(in crate::authority) hash: [u8; 32],
    pub(in crate::authority) before: Option<Arc<Entry>>,
    pub(in crate::authority) after: Option<Arc<Entry>>,
    /// Precomputed ancestor aggregate when admitting a new accepted owner.
    pub(in crate::authority) ancestors: Option<Aggregate>,
    /// Precomputed proposal status of `after` when known by the caller,
    /// avoiding duplicate `ProposalView` probes inside `apply_edits`.
    pub(in crate::authority) after_status: Option<Status>,
}

impl OwnerEdit {
    pub(in crate::authority) fn new(
        hash: [u8; 32],
        before: Option<Arc<Entry>>,
        after: Option<Arc<Entry>>,
    ) -> Self {
        Self {
            hash,
            before,
            after,
            ancestors: None,
            after_status: None,
        }
    }

    pub(in crate::authority) fn admit(
        hash: [u8; 32],
        before: Option<Arc<Entry>>,
        after: Arc<Entry>,
        ancestors: Aggregate,
        status: Status,
    ) -> Self {
        Self {
            hash,
            before,
            after: Some(after),
            ancestors: Some(ancestors),
            after_status: Some(status),
        }
    }

    pub(in crate::authority) fn remove(hash: [u8; 32], before: Arc<Entry>) -> Self {
        Self::new(hash, Some(before), None)
    }

    pub(in crate::authority) fn insert(hash: [u8; 32], after: Arc<Entry>) -> Self {
        Self::new(hash, None, Some(after))
    }

    pub(in crate::authority) fn is_noop(&self) -> bool {
        matches!((&self.before, &self.after), (Some(old), Some(new)) if Arc::ptr_eq(old, new))
    }

    pub(in crate::authority) fn before_accepted(&self) -> Option<&Accepted> {
        self.before.as_deref().and_then(Entry::accepted)
    }

    pub(in crate::authority) fn after_accepted(&self) -> Option<&Accepted> {
        self.after.as_deref().and_then(Entry::accepted)
    }

    pub(in crate::authority) fn affects_accepted(&self) -> bool {
        self.before_accepted().is_some() || self.after_accepted().is_some()
    }

    pub(in crate::authority) fn keeps_resolved_cells(&self) -> bool {
        matches!(
            (self.before_accepted(), self.after_accepted()),
            (Some(old), Some(new)) if Arc::ptr_eq(&old.resolution, &new.resolution)
        )
    }

    pub(in crate::authority) fn is_simple_accepted_add(&self) -> bool {
        !self.is_noop() && self.before_accepted().is_none() && self.after_accepted().is_some()
    }
}

/// Stack-first batch of owner edits so common single-owner commits allocate
/// zero `Vec<OwnerEdit>` heap memory.
pub(in crate::authority) enum EditBatch {
    One {
        edit: OwnerEdit,
        /// Precomputed strict live ancestors for a simple single-owner
        /// acceptance so `finish_descendants_update` skips a second ancestor DFS.
        precomputed_ancestors: Option<FastHashSet<[u8; 32]>>,
    },
    Many {
        edits: Vec<OwnerEdit>,
        /// Earliest pending key observed before the batch's removals.
        first_pending: Option<EvictionKey>,
        /// Precomputed strict live ancestors for the batch's single newly
        /// admitted candidate when its post-edit ancestor closure is unchanged.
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
        Self::Many {
            edits,
            first_pending: None,
            precomputed_ancestors: None,
        }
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

    pub(in crate::authority) fn as_slice(&self) -> &[OwnerEdit] {
        match self {
            Self::One { edit, .. } => std::slice::from_ref(edit),
            Self::Many { edits, .. } => edits,
        }
    }

    pub(in crate::authority) fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl AuthorityState {
    /// Check all recoverable preflight conditions BEFORE reserving outbox
    /// notices or mutating live state.
    pub(in crate::authority) fn preflight_edits(
        &self,
        edits: &[OwnerEdit],
        limits: &Limits,
        now: Instant,
        wake_keys: &[OutPointKey],
    ) -> Result<(), Error> {
        let mut new_owners = 0usize;
        let mut new_accepted = 0usize;
        let mut touches_accepted = false;
        let mut removes_accepted = false;
        for edit in edits {
            if edit.is_noop() {
                continue;
            }
            let had_accepted = edit.before_accepted().is_some();
            let has_accepted = edit.after_accepted().is_some();
            touches_accepted |= had_accepted || has_accepted;
            removes_accepted |= had_accepted && !has_accepted;
            if let Some(after) = &edit.after {
                new_owners = new_owners.saturating_add(1);
                if has_accepted {
                    new_accepted = new_accepted.saturating_add(1);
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
        if removes_accepted && self.accepted_detach_revision == u64::MAX {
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
            self.preflight_owner_conflicts(edits, new_owners, new_accepted, now)?;
        }
        if let [edit] = edits {
            self.usage
                .check_single(edit.before.as_deref(), edit.after.as_deref(), limits)?;
        } else {
            self.usage.check_delta(
                edits.iter().filter_map(|edit| edit.before.as_deref()),
                edits.iter().filter_map(|edit| edit.after.as_deref()),
                limits,
            )?;
        }
        Ok(())
    }

    fn preflight_owner_conflicts(
        &self,
        edits: &[OwnerEdit],
        new_owners: usize,
        new_accepted: usize,
        now: Instant,
    ) -> Result<(), Error> {
        let multi = edits.len() > 1;
        let mut changes: Option<FastHashMap<[u8; 32], &OwnerEdit>> = None;
        let mut edit_for = |hash: &[u8; 32]| -> Option<&OwnerEdit> {
            changes
                .get_or_insert_with(|| {
                    let mut map = fast_hash_map(edits.len());
                    for edit in edits {
                        map.insert(edit.hash, edit);
                    }
                    map
                })
                .get(hash)
                .copied()
        };
        let mut new_proposals = if new_owners > 1 {
            fast_hash_map(new_owners)
        } else {
            FastHashMap::default()
        };
        let mut new_spenders = OutPointMap::default();
        for edit in edits {
            let Some(after) = &edit.after else {
                continue;
            };
            let proposal = proposal_key(&edit.hash);
            let existing_proposal_conflict = self
                .proposals
                .get(&proposal)
                .filter(|other| **other != edit.hash)
                .is_some_and(|other| {
                    !multi || edit_for(other).is_none_or(|other_edit| other_edit.after.is_some())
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
            if let Some(accepted) = edit.after_accepted()
                && !edit.keeps_resolved_cells()
            {
                for cell in &accepted.resolution.inputs {
                    let key = OutPointKey::from_out_point(&cell.out_point);
                    let existing_spender_conflict = self
                        .spenders
                        .get(&key)
                        .filter(|other| **other != edit.hash)
                        .is_some_and(|other| {
                            !multi
                                || edit_for(other)
                                    .is_none_or(|other_edit| other_edit.before_accepted().is_none())
                        });
                    let batch_spender_conflict = new_accepted > 1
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

    fn before_peer_usage(&self, edits: &[OwnerEdit]) -> PeerUsageSnapshot {
        let mut first: Option<(PeerIndex, Amount)> = None;
        let mut extra: Vec<(PeerIndex, Amount)> = Vec::new();
        for peer in edits
            .iter()
            .filter_map(|e| e.before.as_deref().and_then(Entry::preaccepted_peer))
        {
            match first {
                None => first = Some((peer, self.usage.get(Account::Peer(peer)))),
                Some((first_peer, _))
                    if first_peer != peer && !extra.iter().any(|(p, _)| *p == peer) =>
                {
                    extra.push((peer, self.usage.get(Account::Peer(peer))));
                }
                _ => {}
            }
        }
        PeerUsageSnapshot { first, extra }
    }

    /// Apply preflighted edits in three passes so wakeups see the final graph.
    /// 1. For each edit detach its old owner, install its replacement and update indexes.
    /// 2. Register new `Waiting`/`Replaced` rows against the final `spenders` table.
    /// 3. Fire dependency wakes when waiters exist.
    pub(in crate::authority) fn apply_edits(
        &mut self,
        mut edits: EditBatch,
        mut extra_wake_keys: Vec<OutPointKey>,
        queues: &Queues,
        outcome: &mut CommitOutcome,
    ) -> Result<(), Error> {
        let precomputed_ancestors = edits.take_precomputed_ancestors();
        let edit_slice = edits.as_slice();
        let before_fixed = self.usage.fixed_snapshot();
        let before_peers = self.before_peer_usage(edit_slice);
        let had_waiters = !self.waiters.is_empty();
        self.collect_derived_wake_keys(edit_slice, had_waiters, &mut extra_wake_keys);

        let descendants_update =
            self.prepare_descendants_update(edit_slice, precomputed_ancestors)?;
        // Unrelated history may outlive many blocks. Only a matching wake
        // key couples an otherwise independent insert to the waiter index.
        let pure_leaf_insert = if extra_wake_keys.is_empty() {
            match edit_slice {
                [edit]
                    if edit.before.is_none()
                        && edit.after_accepted().is_some_and(|v| v.parents.is_empty()) =>
                {
                    Some(edit.hash)
                }
                _ => None,
            }
        } else {
            None
        };

        let mut pass = EditPassState::default();

        let (one, many) = match edits {
            EditBatch::One { edit, .. } => (Some(edit), Vec::new().into_iter()),
            EditBatch::Many {
                edits,
                first_pending,
                ..
            } => {
                // Remember the pre-edit boundary first. Attaching a cheaper
                // pending owner below will move it back in the same commit.
                if let Some(start) = first_pending {
                    self.pending_eviction_start = Some(start);
                }
                (None, edits.into_iter())
            }
        };
        for edit in one.into_iter().chain(many) {
            self.apply_one_edit(edit, queues, &mut pass, outcome)?;
        }

        if let Some(update) = descendants_update {
            self.finish_descendants_update(update)?;
        }

        if pass.rank_dirty
            || (!self.children.is_empty()
                && pass
                    .single_affected
                    .into_iter()
                    .chain(pass.extra_affected)
                    .any(|hash| self.children.contains_key(&hash)))
        {
            self.rank_generation = self.rank_generation.saturating_add(1);
            self.unproposed_ranks
                .invalidate_into(&mut outcome.retired.ranks);
        }

        if !pass.new_wait_entries.is_empty() || (had_waiters && !extra_wake_keys.is_empty()) {
            self.register_and_fire_waiters(
                had_waiters,
                pass.new_wait_entries,
                extra_wake_keys,
                outcome,
            )?;
        }

        if self
            .usage
            .has_returned_capacity_since(before_fixed, before_peers.into_iter())
        {
            outcome.maintenance_ready = true;
        }
        self.record_mutation(pure_leaf_insert);
        Ok(())
    }

    fn apply_one_edit(
        &mut self,
        edit: OwnerEdit,
        queues: &Queues,
        pass: &mut EditPassState,
        outcome: &mut CommitOutcome,
    ) -> Result<(), Error> {
        if edit.is_noop() {
            return Ok(());
        }
        let same_resolved_cells = edit.keeps_resolved_cells();
        let OwnerEdit {
            hash,
            before,
            after,
            ancestors,
            after_status,
        } = edit;
        let before_status = before.as_deref().and_then(|entry| {
            entry
                .accepted()
                .map(|accepted| accepted.status(&entry.transaction, &self.snapshot))
        });
        let after_status = after.as_deref().and_then(|entry| {
            entry.accepted().map(|accepted| {
                after_status.unwrap_or_else(|| accepted.status(&entry.transaction, &self.snapshot))
            })
        });
        let before_accepted = before_status.is_some();
        let after_accepted = after_status.is_some();
        let affects_accepted = before_accepted || after_accepted;
        let affects_proposed =
            before_status == Some(Status::Proposed) || after_status == Some(Status::Proposed);
        if affects_accepted {
            outcome.template_changed = true;
            pass.record_affected(hash, before_accepted && after_accepted);
            if !pass.rank_dirty {
                self.unproposed_ranks.update(
                    self.rank_generation,
                    before.as_deref().zip(before_status),
                    after.as_deref().zip(after_status),
                    ancestors,
                    &mut outcome.retired.ranks,
                );
            }
        }
        if after
            .as_ref()
            .is_some_and(|e| WorkStage::for_phase(&e.phase).is_some())
        {
            outcome.work_ready = true;
        }

        let preserved_eviction_key = match (
            before
                .as_deref()
                .and_then(|e| Some((e.arrival, e.accepted()?))),
            after
                .as_deref()
                .and_then(|e| Some((e.arrival, e.accepted()?))),
        ) {
            (Some((old_arr, old_acc)), Some((new_arr, new_acc))) => {
                old_arr == new_arr
                    && old_acc.fee == new_acc.fee
                    && old_acc.scripts.cycles() == new_acc.scripts.cycles()
                    && old_acc.size == new_acc.size
            }
            _ => false,
        };
        let before_parents = before
            .as_deref()
            .and_then(Entry::accepted)
            .map(|a| &a.parents);
        let transition = IndexTransition {
            is_new: before.is_none(),
            removing: after.is_none(),
            preserved: PreservedIndexKeys {
                preaccepted: before.as_deref().is_some_and(Entry::preaccepted)
                    == after.as_deref().is_some_and(Entry::preaccepted),
                deadline: before.as_deref().and_then(Entry::preaccepted_deadline)
                    == after.as_deref().and_then(Entry::preaccepted_deadline),
                peer: before.as_deref().and_then(Entry::preaccepted_peer)
                    == after.as_deref().and_then(Entry::preaccepted_peer),
                timestamp: before
                    .as_deref()
                    .and_then(Entry::accepted)
                    .map(|a| a.timestamp)
                    == after
                        .as_deref()
                        .and_then(Entry::accepted)
                        .map(|a| a.timestamp),
                eviction_key: preserved_eviction_key,
                resolved_cells: same_resolved_cells,
            },
            before_status,
            after_status,
            before_parents,
        };
        self.usage.apply_edit(before.as_deref(), after.as_deref())?;

        if let Some(old) = &before {
            let after_parents = after
                .as_deref()
                .and_then(Entry::accepted)
                .map(|a| &a.parents);
            self.detach_owner(hash, old, after_parents, transition, queues, outcome);
        }
        if let Some(new) = after {
            self.attach_owner(
                hash,
                new,
                transition,
                queues,
                &mut pass.new_wait_entries,
                outcome,
            );
        }
        if affects_accepted {
            self.accepted_revision = self.accepted_revision.wrapping_add(1);
        }
        if affects_proposed {
            self.proposed_revision = self.proposed_revision.wrapping_add(1);
        }
        Ok(())
    }

    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Exact owner membership bounds phase and spent-dep counts; silent saturation would hide invariant drift."
    )]
    fn detach_owner(
        &mut self,
        hash: [u8; 32],
        old: &Arc<Entry>,
        after_parents: Option<&BTreeSet<[u8; 32]>>,
        transition: IndexTransition<'_>,
        queues: &Queues,
        outcome: &mut CommitOutcome,
    ) {
        if WorkStage::for_phase(&old.phase).is_some() {
            queues.remove(old);
        }
        if !transition.preserved.preaccepted && old.preaccepted() {
            self.preaccepted_owners.remove(&hash);
        }
        if matches!(old.phase, Phase::Waiting(_)) {
            self.waiting_owners.remove(&hash);
        }
        if !transition.preserved.deadline
            && let Some(deadline) = old.preaccepted_deadline()
        {
            self.deadlines.remove(&(deadline, hash));
        }
        if !transition.preserved.peer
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
                if transition.before_status != transition.after_status
                    && let Some(status) = transition.before_status
                {
                    self.gap_count -= usize::from(status == Status::Gap);
                    self.proposed_count -= usize::from(status == Status::Proposed);
                }
                if !transition.preserved.timestamp {
                    self.accepted_times.remove(&(accepted.timestamp, hash));
                }
                if !transition.preserved.eviction_key {
                    let key = EvictionKey::new(accepted, old.arrival, hash);
                    self.eviction_bounds.remove(&key);
                }
                if !transition.preserved.resolved_cells {
                    for cell in &accepted.resolution.inputs {
                        let key = OutPointKey::from_out_point(&cell.out_point);
                        if clear_if_owner(&mut self.spenders, key, hash)
                            && self.cell_deps.contains_key(&key)
                        {
                            self.spent_deps_count -= 1;
                        }
                    }
                    for key in accepted.dep_keys() {
                        if remove_reader(&mut self.cell_deps, key, &hash)
                            && self.spenders.contains_key(&key)
                        {
                            self.spent_deps_count -= 1;
                        }
                    }
                }
                for &parent in &accepted.parents {
                    if after_parents.is_none_or(|kept| !kept.contains(&parent)) {
                        remove_reader(&mut self.children, parent, &hash);
                    }
                }
                self.accepted_detach_revision = self.accepted_detach_revision.wrapping_add(1);
            }
            Phase::Waiting(keys) => self.remove_waiter_keys(&hash, keys),
            Phase::Replaced(triggers) => {
                self.history_by_arrival.remove(&(old.arrival, hash));
                self.remove_waiter_keys(&hash, triggers.keys());
            }
            Phase::Resolve | Phase::Verify(_) => {}
        }
        if transition.removing {
            clear_if_owner(&mut self.proposals, proposal_key(&hash), hash);
            if let Some(retired) = self.owners.remove(&hash) {
                outcome.retired.owners.push(retired);
            }
        }
    }

    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Exact owner membership bounds phase and spent-dep counts; silent saturation would hide invariant drift."
    )]
    fn attach_owner(
        &mut self,
        hash: [u8; 32],
        new: Arc<Entry>,
        transition: IndexTransition<'_>,
        queues: &Queues,
        new_wait_entries: &mut Vec<([u8; 32], Arc<Entry>)>,
        outcome: &mut CommitOutcome,
    ) {
        if !transition.preserved.preaccepted && new.preaccepted() {
            self.preaccepted_owners.insert(hash);
        }
        if matches!(new.phase, Phase::Waiting(_)) {
            self.waiting_owners.insert(hash);
        }
        if !transition.preserved.deadline
            && let Some(deadline) = new.preaccepted_deadline()
        {
            self.deadlines.insert((deadline, hash));
        }
        if !transition.preserved.peer
            && let Some(peer) = new.preaccepted_peer()
        {
            self.peer_members.entry(peer).or_default().insert(hash);
        }
        match &new.phase {
            Phase::Accepted(accepted) => {
                let status = transition.after_status;
                if transition.before_status != status
                    && let Some(status) = status
                {
                    self.gap_count += usize::from(status == Status::Gap);
                    self.proposed_count += usize::from(status == Status::Proposed);
                }
                if !transition.preserved.timestamp {
                    self.accepted_times.insert((accepted.timestamp, hash));
                }
                if !transition.preserved.eviction_key {
                    let key = EvictionKey::new(accepted, new.arrival, hash);
                    if status == Some(Status::Pending)
                        && let Some(start) = &mut self.pending_eviction_start
                    {
                        *start = (*start).min(key);
                    }
                    self.eviction_bounds.insert(key);
                }
                if !transition.preserved.resolved_cells {
                    for cell in &accepted.resolution.inputs {
                        let key = OutPointKey::from_out_point(&cell.out_point);
                        let had_spender = self.spenders.insert(key, hash).is_some();
                        if !had_spender && self.cell_deps.contains_key(&key) {
                            self.spent_deps_count += 1;
                        }
                    }
                    for key in accepted.dep_keys() {
                        if insert_reader(&mut self.cell_deps, key, hash)
                            && self.spenders.contains_key(&key)
                        {
                            self.spent_deps_count += 1;
                        }
                    }
                }
                for &parent in &accepted.parents {
                    if transition
                        .before_parents
                        .is_none_or(|kept| !kept.contains(&parent))
                    {
                        insert_reader(&mut self.children, parent, hash);
                    }
                }
            }
            Phase::Waiting(_) | Phase::Replaced(_) => {
                if matches!(new.phase, Phase::Replaced(_)) {
                    self.history_by_arrival.insert((new.arrival, hash));
                }
                new_wait_entries.push((hash, Arc::clone(&new)));
            }
            Phase::Resolve | Phase::Verify(_) => {}
        }
        if transition.is_new {
            self.proposals.insert(proposal_key(&hash), hash);
        }
        if WorkStage::for_phase(&new.phase).is_some() {
            queues.insert(&new);
        }
        if let Some(retired) = self.owners.insert(hash, new) {
            outcome.retired.owners.push(retired);
        }
    }
}
