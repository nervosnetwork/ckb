//! One packing run owns candidate queues, block limits and ordered selection.

use super::graph::Graph;
use super::ordering::CausalOrder;
use super::{
    Links, PackageAggregate, PackageOrderKey, PackingError, Selection, Status,
    TemplatePackingLimits, leaf_order_key, package_order_key,
};
use std::{
    borrow::Cow,
    cmp::Reverse,
    collections::{BTreeSet, BinaryHeap},
};

/// Reusable generational DFS scratch storage owned by [`PackingRun`].
struct Traversal {
    marks: Vec<usize>,
    generation: usize,
    stack: Vec<usize>,
    #[cfg(test)]
    peak_stack: usize,
}

struct TraversalPass<'a> {
    marks: &'a mut [usize],
    generation: usize,
    stack: &'a mut Vec<usize>,
    #[cfg(test)]
    peak_stack: &'a mut usize,
}

impl Traversal {
    fn new(len: usize) -> Self {
        Self {
            marks: vec![0; len],
            generation: 0,
            stack: Vec::new(),
            #[cfg(test)]
            peak_stack: 0,
        }
    }

    fn begin(&mut self) -> Result<TraversalPass<'_>, PackingError> {
        self.stack.clear();
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(PackingError::Arithmetic)?;
        Ok(TraversalPass {
            marks: &mut self.marks,
            generation: self.generation,
            stack: &mut self.stack,
            #[cfg(test)]
            peak_stack: &mut self.peak_stack,
        })
    }
}

impl TraversalPass<'_> {
    /// Mark `index` on first discovery in this pass and push it onto the DFS
    /// stack, bounding stack size strictly to `O(V)`.
    fn push(&mut self, index: usize) -> bool {
        let Some(mark) = self.marks.get_mut(index) else {
            return false;
        };
        if *mark == self.generation {
            return false;
        }
        *mark = self.generation;
        self.stack.push(index);
        #[cfg(test)]
        {
            *self.peak_stack = (*self.peak_stack).max(self.stack.len());
        }
        true
    }

    fn pop(&mut self) -> Option<usize> {
        self.stack.pop()
    }
}

/// Authoritative cross-limit validity domain produced by the packing algorithm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::authority) enum PackingCompleteness {
    /// Every eligible `Proposed` transaction was packed before conditional
    /// ordering (`used_bytes`/`used_cycles` are the exact pre-ordering totals).
    /// Any `limits >= (used_bytes, used_cycles)` produces the same initial heap,
    /// zero capacity failures, and identical output.
    AllEligiblePacked { used_bytes: usize, used_cycles: u64 },
    /// At least one eligible `Proposed` transaction was excluded by entry
    /// filtering, remaining capacity, or failure/tail bounds. Reuse is sound
    /// only when `limits == built_limits`.
    ExactLimitsOnly,
}

impl PackingCompleteness {
    pub(super) fn from_counts(
        selected_count: usize,
        eligible_count: usize,
        used_bytes: usize,
        used_cycles: u64,
    ) -> Self {
        if selected_count == eligible_count {
            Self::AllEligiblePacked {
                used_bytes,
                used_cycles,
            }
        } else {
            Self::ExactLimitsOnly
        }
    }

    pub(super) fn matches_other_limits(self, limits: TemplatePackingLimits) -> bool {
        match self {
            Self::AllEligiblePacked {
                used_bytes,
                used_cycles,
            } => used_bytes <= limits.serialized_bytes && used_cycles <= limits.cycles,
            Self::ExactLimitsOnly => false,
        }
    }
}

pub(super) struct PackOutcome {
    pub(super) selected: Vec<usize>,
    pub(super) completeness: PackingCompleteness,
}

/// Stack-inlined resource accounting shared by independent and DAG packing runs.
#[derive(Clone, Copy)]
struct PackingBudget {
    limits: TemplatePackingLimits,
    minimum_bytes: usize,
    max_consecutive_failures: usize,
    selected_bytes: usize,
    selected_cycles: u64,
    consecutive_failures: usize,
}

impl PackingBudget {
    #[inline]
    fn new(
        limits: TemplatePackingLimits,
        minimum_bytes: usize,
        max_consecutive_failures: usize,
    ) -> Self {
        Self {
            limits,
            minimum_bytes,
            max_consecutive_failures,
            selected_bytes: 0,
            selected_cycles: 0,
            consecutive_failures: 0,
        }
    }

    #[inline]
    fn remaining(&self) -> Result<TemplatePackingLimits, PackingError> {
        Ok(TemplatePackingLimits::new(
            self.limits
                .serialized_bytes
                .checked_sub(self.selected_bytes)
                .ok_or(PackingError::Projection)?,
            self.limits
                .cycles
                .checked_sub(self.selected_cycles)
                .ok_or(PackingError::Projection)?,
        ))
    }

    #[inline]
    fn check_projected(&self, aggregate: PackageAggregate) -> Result<(), PackingError> {
        // Preserve projected arithmetic rejection even for synthetic limits.
        self.selected_bytes
            .checked_add(aggregate.serialized_bytes)
            .ok_or(PackingError::Arithmetic)?;
        self.selected_cycles
            .checked_add(aggregate.cycles)
            .ok_or(PackingError::Arithmetic)?;
        Ok(())
    }

    #[inline]
    fn try_accept_leaf(&mut self, bytes: usize, cycles: u64) -> Result<bool, PackingError> {
        let next_bytes = self
            .selected_bytes
            .checked_add(bytes)
            .ok_or(PackingError::Arithmetic)?;
        let next_cycles = self
            .selected_cycles
            .checked_add(cycles)
            .ok_or(PackingError::Arithmetic)?;
        if next_bytes > self.limits.serialized_bytes || next_cycles > self.limits.cycles {
            return Ok(false);
        }
        self.selected_bytes = next_bytes;
        self.selected_cycles = next_cycles;
        self.consecutive_failures = 0;
        Ok(true)
    }

    #[inline]
    fn record_selected(&mut self, actual: PackageAggregate) -> Result<(), PackingError> {
        self.selected_bytes = self
            .selected_bytes
            .checked_add(actual.serialized_bytes)
            .ok_or(PackingError::Arithmetic)?;
        self.selected_cycles = self
            .selected_cycles
            .checked_add(actual.cycles)
            .ok_or(PackingError::Arithmetic)?;
        self.consecutive_failures = 0;
        Ok(())
    }

    #[inline]
    fn record_failure(&mut self) -> Result<bool, PackingError> {
        self.consecutive_failures = self
            .consecutive_failures
            .checked_add(1)
            .ok_or(PackingError::Arithmetic)?;
        Ok(self.consecutive_failures > self.max_consecutive_failures)
    }

    #[inline]
    fn is_full_for_minimum(&self) -> bool {
        // Every remaining package contains a queued candidate's own bytes,
        // even after selected ancestors are subtracted. Keep checked-add
        // errors observable when synthetic limits approach integer bounds.
        self.limits
            .serialized_bytes
            .saturating_sub(self.selected_bytes)
            < self.minimum_bytes
            && self
                .selected_bytes
                .checked_add(self.limits.serialized_bytes)
                .is_some()
            && self
                .selected_cycles
                .checked_add(self.limits.cycles)
                .is_some()
    }

    #[inline]
    fn completeness(&self, selected_count: usize, eligible_count: usize) -> PackingCompleteness {
        PackingCompleteness::from_counts(
            selected_count,
            eligible_count,
            self.selected_bytes,
            self.selected_cycles,
        )
    }
}

/// Fast greedy packing for parent-free populations (`no_pool_parents` or zero
/// causal edges), using a single priority heap without DAG traversal or
/// descendant repricing.
pub(super) fn pack_independent(
    selection: &Selection<'_>,
    limits: TemplatePackingLimits,
    max_consecutive_failures: usize,
) -> Result<PackOutcome, PackingError> {
    let mut eligible_proposed = 0usize;
    let mut heap_items = Vec::new();
    let mut minimum_bytes = usize::MAX;
    for (index, candidate) in selection.candidates.iter().enumerate() {
        if candidate.status != Status::Proposed {
            continue;
        }
        eligible_proposed = eligible_proposed.saturating_add(1);
        let aggregate = PackageAggregate::one(candidate);
        if aggregate.fits(limits) {
            minimum_bytes = minimum_bytes.min(candidate.accepted.size);
            heap_items.push(leaf_order_key(index, candidate));
        }
    }
    if heap_items.is_empty() {
        return Ok(PackOutcome {
            selected: Vec::new(),
            completeness: PackingCompleteness::from_counts(0, eligible_proposed, 0, 0),
        });
    }
    let mut heap = BinaryHeap::from(heap_items);
    let mut selected = Vec::new();
    let mut budget = PackingBudget::new(limits, minimum_bytes, max_consecutive_failures);
    while let Some((_, Reverse(index))) = heap.pop() {
        let candidate = selection
            .candidates
            .get(index)
            .ok_or(PackingError::Projection)?;
        if !budget.try_accept_leaf(candidate.accepted.size, candidate.accepted.scripts.cycles())? {
            if budget.record_failure()? {
                break;
            }
            continue;
        }
        selected.push(index);
        if budget.is_full_for_minimum() {
            break;
        }
    }
    Ok(PackOutcome {
        completeness: budget.completeness(selected.len(), eligible_proposed),
        selected,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CandidatePackingState {
    Ineligible,
    Original,
    Modified,
    Repricing,
    Failed,
    Selected,
}
impl CandidatePackingState {
    fn queued(self) -> bool {
        matches!(self, Self::Original | Self::Modified | Self::Repricing)
    }
}

/// Candidate membership, residual scores and descendant uses for one block.
pub(super) struct PackingRun<'selection, 'owner> {
    selection: &'selection Selection<'owner>,
    graph: &'selection Graph,
    order: &'selection CausalOrder,
    limits: TemplatePackingLimits,
    aggregates: Cow<'selection, [PackageAggregate]>,
    states: Vec<CandidatePackingState>,
    original: BinaryHeap<PackageOrderKey<'selection>>,
    modified: BTreeSet<PackageOrderKey<'selection>>,
    live_children: Vec<usize>,
    minimum_bytes: usize,
    traversal: Traversal,
    package: Vec<usize>,
    changed: Vec<usize>,
}

#[expect(
    clippy::indexing_slicing,
    reason = "The compiled graph defines every candidate, edge and overlay index; all queues are populated from those indices."
)]
impl<'selection, 'owner> PackingRun<'selection, 'owner> {
    pub(super) fn new(
        selection: &'selection Selection<'owner>,
        order: &'selection CausalOrder,
        limits: TemplatePackingLimits,
    ) -> Result<Option<Self>, PackingError> {
        let Some(graph) = selection.dag() else {
            return Err(PackingError::Projection);
        };
        let eligible = &order.eligible;
        if eligible.is_empty() {
            return Ok(None);
        }
        let len = selection.candidates.len();
        let aggregates = Cow::Borrowed(graph.ancestors.as_slice());
        let mut states = vec![CandidatePackingState::Ineligible; len];
        let mut original = Vec::with_capacity(eligible.len());
        let mut minimum_bytes = usize::MAX;
        let mut live_children = vec![0usize; len];
        let has_parents = !graph.parents.is_empty();
        // `eligible` is ancestor-closed and ancestor aggregates are monotone,
        // so the initial fitting subset is ancestor-closed as well; counting
        // parents here produces exact `live_children` without a reverse pass.
        for &index in eligible {
            if aggregates[index].fits(limits) {
                minimum_bytes = minimum_bytes.min(selection.candidates[index].accepted.size);
                states[index] = CandidatePackingState::Original;
                original.push(package_order_key(
                    index,
                    &selection.candidates[index],
                    aggregates[index],
                ));
                if has_parents {
                    for &parent in &graph.parents[index] {
                        live_children[parent] = live_children[parent]
                            .checked_add(1)
                            .ok_or(PackingError::Arithmetic)?;
                    }
                }
            }
        }
        if original.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            selection,
            graph,
            order,
            limits,
            aggregates,
            states,
            original: BinaryHeap::from(original),
            modified: BTreeSet::new(),
            live_children,
            minimum_bytes,
            traversal: Traversal::new(len),
            package: Vec::new(),
            changed: Vec::new(),
        }))
    }

    pub(super) fn pack(
        mut self,
        max_consecutive_failures: usize,
    ) -> Result<PackOutcome, PackingError> {
        let eligible_count = self.order.eligible.len();
        let mut selected = Vec::with_capacity(eligible_count);
        let mut budget =
            PackingBudget::new(self.limits, self.minimum_bytes, max_consecutive_failures);
        while let Some((index, aggregate)) = self.next_candidate()? {
            let remaining = budget.remaining()?;
            budget.check_projected(aggregate)?;
            if !aggregate.fits(remaining) {
                self.finish_candidate(index, CandidatePackingState::Failed)?;
                if budget.record_failure()? {
                    break;
                }
                continue;
            }
            let Some(actual) = self.collect_package(index, remaining)? else {
                self.finish_candidate(index, CandidatePackingState::Failed)?;
                self.package.clear();
                if budget.record_failure()? {
                    break;
                }
                continue;
            };
            debug_assert_eq!(
                actual, aggregate,
                "collected package aggregate must match maintained residual aggregate"
            );
            // Finish the entire package before visiting its remaining consumers.
            for position in (0..self.package.len()).rev() {
                self.finish_candidate(self.package[position], CandidatePackingState::Selected)?;
            }
            selected.extend_from_slice(&self.package);
            budget.record_selected(actual)?;
            if budget.is_full_for_minimum() {
                break;
            }
            self.reprice_descendants()?;
        }
        Ok(PackOutcome {
            completeness: budget.completeness(selected.len(), eligible_count),
            selected,
        })
    }

    /// Expand only the remaining causal ancestors of this package.
    /// A previously failed root may still fit after a shared parent was selected.
    fn collect_package(
        &mut self,
        index: usize,
        limits: TemplatePackingLimits,
    ) -> Result<Option<PackageAggregate>, PackingError> {
        self.package.clear();
        if self.graph.parents[index].is_empty() {
            return match self.states[index] {
                CandidatePackingState::Selected => Ok(Some(PackageAggregate::default())),
                CandidatePackingState::Ineligible => Ok(None),
                _ => {
                    let aggregate = PackageAggregate::one(&self.selection.candidates[index]);
                    if !aggregate.fits(limits) {
                        return Ok(None);
                    }
                    self.package.push(index);
                    Ok(Some(aggregate))
                }
            };
        }
        let mut pass = self.traversal.begin()?;
        if self.states[index] != CandidatePackingState::Selected {
            pass.push(index);
        }
        let mut aggregate = PackageAggregate::default();
        while let Some(member) = pass.pop() {
            if self.states[member] == CandidatePackingState::Ineligible {
                return Ok(None);
            }
            aggregate = aggregate
                .checked_add(PackageAggregate::one(&self.selection.candidates[member]))
                .ok_or(PackingError::Arithmetic)?;
            if !aggregate.fits(limits) {
                return Ok(None);
            }
            self.package.push(member);
            for &parent in &self.graph.parents[member] {
                if self.states[parent] != CandidatePackingState::Selected {
                    pass.push(parent);
                }
            }
        }
        self.order.order_package(&mut self.package);
        Ok(Some(aggregate))
    }

    /// Inspect the highest live score. Its queue use remains until settlement,
    /// so collection needs no intermediate candidate state.
    fn next_candidate(&mut self) -> Result<Option<(usize, PackageAggregate)>, PackingError> {
        while self.original.peek().is_some_and(|(_, Reverse(index))| {
            self.states[*index] != CandidatePackingState::Original
        }) {
            self.original.pop();
        }
        let key = match (self.original.peek(), self.modified.last()) {
            (None, None) => return Ok(None),
            (Some(initial), Some(updated)) if updated > initial => updated,
            (None, Some(updated)) => updated,
            (Some(initial), _) => initial,
        };
        let (_, Reverse(index)) = key;
        let index = *index;
        let aggregate = self.aggregates[index];
        debug_assert!(
            self.states[index].queued()
                && key == &package_order_key(index, &self.selection.candidates[index], aggregate),
            "queued packing candidate must match its stored aggregate"
        );
        Ok(Some((index, aggregate)))
    }

    fn finish_candidate(
        &mut self,
        index: usize,
        state: CandidatePackingState,
    ) -> Result<(), PackingError> {
        let previous = self.states[index];
        if previous == CandidatePackingState::Modified
            && !self.modified.remove(&package_order_key(
                index,
                &self.selection.candidates[index],
                self.aggregates[index],
            ))
        {
            return Err(PackingError::Projection);
        }
        self.states[index] = state;
        if previous.queued() {
            retire_candidate(
                index,
                &self.states,
                &mut self.live_children,
                &self.graph.parents,
                &mut self.traversal.stack,
            )?;
        }
        Ok(())
    }

    /// Subtract selected members directly from each live descendant's residual
    /// aggregate, detaching any prior `modified` key on first touch and
    /// reinserting updated keys after all package members have been applied.
    fn reprice_descendants(&mut self) -> Result<(), PackingError> {
        for &member in &self.package {
            if self.live_children[member] == 0 {
                continue;
            }
            debug_assert_eq!(self.states[member], CandidatePackingState::Selected);
            let delta = PackageAggregate::one(&self.selection.candidates[member]);
            let mut pass = self.traversal.begin()?;
            pass.push(member);
            while let Some(descendant) = pass.pop() {
                if self.live_children[descendant] > 0 {
                    for &child in &self.graph.children[descendant] {
                        if self.states[child].queued() || self.live_children[child] > 0 {
                            pass.push(child);
                        }
                    }
                }
                match self.states[descendant] {
                    CandidatePackingState::Original => {
                        self.states[descendant] = CandidatePackingState::Repricing;
                        self.changed.push(descendant);
                    }
                    CandidatePackingState::Modified => {
                        if !self.modified.remove(&package_order_key(
                            descendant,
                            &self.selection.candidates[descendant],
                            self.aggregates[descendant],
                        )) {
                            return Err(PackingError::Projection);
                        }
                        self.states[descendant] = CandidatePackingState::Repricing;
                        self.changed.push(descendant);
                    }
                    CandidatePackingState::Repricing => {}
                    CandidatePackingState::Ineligible
                    | CandidatePackingState::Failed
                    | CandidatePackingState::Selected => continue,
                }
                let aggregates = self.aggregates.to_mut();
                aggregates[descendant] = aggregates[descendant]
                    .checked_sub(delta)
                    .ok_or(PackingError::Projection)?;
            }
        }
        for descendant in self.changed.drain(..) {
            self.states[descendant] = CandidatePackingState::Modified;
            if !self.modified.insert(package_order_key(
                descendant,
                &self.selection.candidates[descendant],
                self.aggregates[descendant],
            )) {
                return Err(PackingError::Projection);
            }
        }
        Ok(())
    }
}

/// Called only when a queued candidate permanently loses its own
/// queue use. Child uses are monotone, so every retiring edge is visited once.
#[expect(
    clippy::indexing_slicing,
    reason = "All parents and overlay indices belong to the same compiled graph."
)]
fn retire_candidate(
    index: usize,
    states: &[CandidatePackingState],
    live_children: &mut [usize],
    parents: &Links,
    stack: &mut Vec<usize>,
) -> Result<(), PackingError> {
    if live_children[index] != 0 {
        return Ok(());
    }
    stack.clear();
    stack.push(index);
    while let Some(retired) = stack.pop() {
        for &parent in &parents[retired] {
            live_children[parent] = live_children[parent]
                .checked_sub(1)
                .ok_or(PackingError::Projection)?;
            if live_children[parent] == 0 && !states[parent].queued() {
                stack.push(parent);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/authority/packing_run.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/authority/packing_traversal.rs"]
mod traversal_tests;
