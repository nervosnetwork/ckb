//! Proposal eligibility follows causal parents. A cell reader precedes its
//! spender only in an execution order containing both transactions.

use super::{Graph, Links, PackingError, Selection, SplitLinks, Status, package_order_key};
use crate::{
    core::graph::{TopologicalOrder, conditional_edges},
    util::fast_hash_map,
};
use std::cmp::Reverse;

/// Maximum single-drop cycle-breaking rounds before falling back to retaining
/// only the earliest selected root of each remaining cyclic component.
const MAX_CONDITIONAL_CYCLE_ROUNDS: usize = 64;

pub(super) struct CausalOrder {
    positions: Vec<usize>,
    pub(super) eligible: Vec<usize>,
}

impl CausalOrder {
    #[expect(
        clippy::indexing_slicing,
        reason = "CausalOrder::positions is sized to candidates.len() and package contains only validated candidate indices."
    )]
    pub(super) fn order_package(&self, package: &mut [usize]) {
        package.sort_unstable_by_key(|&member| self.positions[member]);
    }
}

impl Selection<'_> {
    /// Rank `Proposed` candidates whose entire causal ancestor closure is
    /// `Proposed`. Because `graph` is an acyclic causal DAG, non-`Proposed`
    /// parents never enter `ready` and keep every descendant's indegree
    /// positive.
    #[expect(
        clippy::indexing_slicing,
        reason = "Boundary check verifies graph.{parents,children,ancestors}.len() == candidates.len() and Links invariants bound every index to 0..len."
    )]
    pub(super) fn causal_order(&self, graph: &Graph) -> Result<CausalOrder, PackingError> {
        let len = self.candidates.len();
        if graph.parents.len() != len || graph.children.len() != len || graph.ancestors.len() != len
        {
            return Err(PackingError::Projection);
        }
        let indegree: Vec<usize> = graph.parents.iter().map(<[usize]>::len).collect();
        let proposed_count = self
            .candidates
            .iter()
            .filter(|candidate| candidate.status == Status::Proposed)
            .count();
        let eligible = TopologicalOrder::from_indegree(
            |index| self.candidates[index].status == Status::Proposed,
            &graph.children,
            None,
            indegree,
            proposed_count,
            |index| package_order_key(index, &self.candidates[index], graph.ancestors[index]).0,
        )?
        .ordered;
        let mut positions = vec![0; len];
        for (position, &member) in eligible.iter().enumerate() {
            let slot = positions.get_mut(member).ok_or(PackingError::Projection)?;
            *slot = position;
        }
        Ok(CausalOrder {
            eligible,
            positions,
        })
    }

    /// Keep the selected fee order unless a selected reader would follow its
    /// spender. Conditional edges and the induced execution graph are derived
    /// exclusively over `selected` in local coordinates `0..selected.len()`.
    pub(super) fn order_selected(&self, selected: Vec<usize>) -> Result<Vec<usize>, PackingError> {
        let count = selected.len();
        if self.no_spent_deps || count < 2 {
            return Ok(selected);
        }
        let mut edges = conditional_edges(selected.iter().enumerate().map(|(pos, &index)| {
            self.candidates
                .get(index)
                .map(|candidate| (pos, candidate.accepted))
                .ok_or(PackingError::Projection)
        }))?;
        if !edges.iter().any(|&(reader, spender)| reader > spender) {
            return Ok(selected);
        }
        // Deduplicate conditional edges first so `SplitLinks` packs each node's
        // conditional prefix and causal suffix into one compact adjacency table
        // and allows the raw edge list to drop before traversal.
        edges.sort_unstable();
        edges.dedup();
        let causal_start = edges.len();
        if let Some(dag) = self.dag().filter(|dag| !dag.parents.is_empty()) {
            let mut local_pos = fast_hash_map(count);
            for (pos, &index) in selected.iter().enumerate() {
                local_pos.insert(index, pos);
            }
            for (pos, &index) in selected.iter().enumerate() {
                for &parent in &dag.parents[index] {
                    let parent_pos = *local_pos.get(&parent).ok_or(PackingError::Projection)?;
                    edges.push((parent_pos, pos));
                }
            }
        }
        let (conditional, causal) = edges
            .split_at_checked(causal_start)
            .ok_or(PackingError::Projection)?;
        let graph = SplitLinks::from_parts(count, conditional, causal)?;
        drop(edges);
        let ordered = TopologicalOrder::from_active(count, |_| true, graph.links(), Reverse)?;
        let final_positions = if ordered.complete {
            ordered.ordered
        } else {
            let mut active = vec![true; count];
            CycleBreaker::break_cycles(&graph, &mut active, &ordered.ordered)?
        };
        final_positions
            .into_iter()
            .map(|pos| selected.get(pos).copied().ok_or(PackingError::Projection))
            .collect()
    }
}

/// Reusable scratch state for breaking conditional cycles via monotonic SCC
/// shrinking strictly inside the unemitted residual subgraph `V \ emitted`.
///
/// Deleting nodes and incident edges can only split or dissolve existing
/// strongly connected components — never merge components or pull acyclic
/// singleton components back into a cycle. Each round therefore prunes every
/// singleton SCC from the cycle-search mask (while keeping it `active` for the
/// final block), drops chosen cycle roots together with their full causal
/// closure across `active`, and restricts the next round strictly to surviving
/// members of nontrivial SCCs. Once acyclic, one final full-block priority sort
/// restores exact deterministic order for unlocked higher-priority transactions.
struct CycleBreaker {
    visited: Vec<bool>,
    dfs_stack: Vec<(usize, usize)>,
    finish: Vec<usize>,
    stack: Vec<usize>,
    dropped: Vec<usize>,
}

#[expect(
    clippy::indexing_slicing,
    reason = "Links validates every endpoint; masks, node lists, and scratch buffers are checked against graph length before indexing."
)]
impl CycleBreaker {
    fn new(node_count: usize, residual_len: usize) -> Self {
        Self {
            visited: vec![false; node_count],
            dfs_stack: Vec::with_capacity(residual_len),
            finish: Vec::with_capacity(residual_len),
            stack: Vec::with_capacity(residual_len),
            dropped: Vec::new(),
        }
    }

    fn break_cycles(
        graph: &SplitLinks,
        active: &mut [bool],
        emitted: &[usize],
    ) -> Result<Vec<usize>, PackingError> {
        Self::break_cycles_inner(
            graph,
            active,
            emitted,
            MAX_CONDITIONAL_CYCLE_ROUNDS,
            #[cfg(test)]
            None,
        )
    }

    fn break_cycles_inner(
        graph: &SplitLinks,
        active: &mut [bool],
        emitted: &[usize],
        max_single_drop_rounds: usize,
        #[cfg(test)] mut round_drops: Option<&mut Vec<Vec<usize>>>,
    ) -> Result<Vec<usize>, PackingError> {
        let links = graph.links();
        let count = links.len();
        if active.len() != count {
            return Err(PackingError::Projection);
        }
        let mut in_cycle_search = active.to_vec();
        for &pos in emitted {
            if pos >= count {
                return Err(PackingError::Projection);
            }
            in_cycle_search[pos] = false;
        }
        let mut cycle_candidates: Vec<usize> =
            (0..count).filter(|&pos| in_cycle_search[pos]).collect();
        if cycle_candidates.is_empty() {
            return Err(PackingError::Projection);
        }
        let parents = links.reversed_subset(&in_cycle_search, &cycle_candidates)?;
        let mut breaker = Self::new(count, cycle_candidates.len());

        // Up to `max_single_drop_rounds` single-drop passes plus 1 bulk
        // root-retaining fallback pass; final priority order runs once below.
        for round in 1..=max_single_drop_rounds.saturating_add(1) {
            let keep_root_only = round > max_single_drop_rounds;
            let has_cycles = breaker.find_drop_roots(
                &mut in_cycle_search,
                &cycle_candidates,
                links,
                &parents,
                keep_root_only,
            )?;
            if !has_cycles {
                if round == 1 {
                    return Err(PackingError::Projection);
                }
                break;
            }
            #[cfg(test)]
            let before_drop = round_drops.is_some().then(|| active.to_vec());
            breaker.drop_descendants(active, Some(&mut in_cycle_search), |node| {
                graph.causal_children(node)
            })?;
            #[cfg(test)]
            if let (Some(log), Some(before)) = (round_drops.as_deref_mut(), before_drop) {
                log.push(
                    (0..count)
                        .filter(|&node| before[node] && !active[node])
                        .collect(),
                );
            }
            if keep_root_only {
                // Bulk fallback retains at most one root per nontrivial SCC, so
                // no cycles can remain after dropping its causal closure.
                break;
            }
            cycle_candidates.retain(|&node| in_cycle_search[node]);
            if cycle_candidates.len() < 2 {
                break;
            }
        }

        let final_order = TopologicalOrder::from_active(count, |pos| active[pos], links, Reverse)?;
        if !final_order.complete {
            return Err(PackingError::Projection);
        }
        Ok(final_order.ordered)
    }

    /// Iterative Kosaraju traversal strictly over `nodes` (`in_search` mask),
    /// pruning resolved 1- and 2-node SCC survivors from `in_search` and
    /// extracting cycle drop roots directly into `self.dropped`.
    ///
    /// `self.visited` hands off state directly between Pass 1 and Pass 2:
    /// Pass 1 marks discovered nodes `true` as it pushes them onto `finish`,
    /// and Pass 2 visits only `true` nodes while clearing each mark back to
    /// `false`, leaving `self.visited` all-`false` for the next round without
    /// explicit reset passes.
    fn find_drop_roots(
        &mut self,
        in_search: &mut [bool],
        nodes: &[usize],
        children: &Links,
        parents: &Links,
        keep_root_only: bool,
    ) -> Result<bool, PackingError> {
        let len = children.len();
        if in_search.len() != len
            || parents.len() != len
            || self.visited.len() != len
            || nodes.iter().any(|&node| node >= len)
        {
            return Err(PackingError::Projection);
        }
        debug_assert!(self.visited.iter().all(|&seen| !seen));
        self.finish.clear();
        self.dfs_stack.clear();
        // Per-node neighbor cursor offset keeps Pass-1 DFS stack strictly
        // O(|nodes|) with zero per-round reallocation.
        for &start in nodes {
            if !in_search[start] || self.visited[start] {
                continue;
            }
            self.visited[start] = true;
            self.dfs_stack.push((start, 0));
            while let Some((node, cursor)) = self.dfs_stack.last_mut() {
                let node = *node;
                let row = &children[node];
                let mut pushed = false;
                while let Some(&child) = row.get(*cursor) {
                    *cursor = cursor.saturating_add(1);
                    if in_search[child] && !self.visited[child] {
                        self.visited[child] = true;
                        self.dfs_stack.push((child, 0));
                        pushed = true;
                        break;
                    }
                }
                if !pushed {
                    self.dfs_stack.pop();
                    self.finish.push(node);
                }
            }
        }

        self.dropped.clear();
        self.stack.clear();
        for &start in self.finish.iter().rev() {
            if !self.visited[start] {
                continue;
            }
            self.visited[start] = false;
            self.stack.push(start);
            let base = self.dropped.len();
            let mut count = 0usize;
            let mut min_node = start;
            let mut min_pos = base;
            let mut max_node = start;
            while let Some(index) = self.stack.pop() {
                count = count.saturating_add(1);
                if keep_root_only {
                    let pos = self.dropped.len();
                    self.dropped.push(index);
                    if index < min_node {
                        min_node = index;
                        min_pos = pos;
                    }
                } else {
                    min_node = min_node.min(index);
                    max_node = max_node.max(index);
                }
                for &parent in parents[index].iter().rev() {
                    // Only nodes discovered in Pass 1 (`in_search` and not yet
                    // assigned to an earlier SCC) still carry `visited == true`.
                    let pending = &mut self.visited[parent];
                    if *pending {
                        *pending = false;
                        self.stack.push(parent);
                    }
                }
            }
            match count {
                1 => {
                    // Singleton SCC cannot be part of any remaining cycle.
                    if keep_root_only {
                        self.dropped.truncate(base);
                    }
                    in_search[start] = false;
                }
                2 if !keep_root_only => {
                    // Dropping `max_node` leaves only `min_node`, which cannot
                    // re-enter any cycle once its sole SCC partner exits.
                    self.dropped.push(max_node);
                    in_search[min_node] = false;
                }
                _ if keep_root_only => {
                    self.dropped.swap_remove(min_pos);
                }
                _ => {
                    self.dropped.push(max_node);
                }
            }
        }
        debug_assert!(self.visited.iter().all(|&seen| !seen));
        Ok(!self.dropped.is_empty())
    }

    fn drop_descendants<'a>(
        &mut self,
        active: &mut [bool],
        mut mirror: Option<&mut [bool]>,
        children_of: impl Fn(usize) -> &'a [usize],
    ) -> Result<(), PackingError> {
        if self.dropped.is_empty()
            || mirror.as_ref().is_some_and(|m| m.len() != active.len())
            || self
                .dropped
                .iter()
                .any(|root| active.get(*root) != Some(&true))
        {
            return Err(PackingError::Projection);
        }
        // Mark all roots before traversing, then mark each discovered child
        // across `active` (even if it already exited `mirror`/cycle-search) so
        // the full causal closure is removed and shared descendants queue once.
        for &root in &self.dropped {
            active[root] = false;
            if let Some(m) = mirror.as_deref_mut() {
                m[root] = false;
            }
        }
        while let Some(index) = self.dropped.pop() {
            for &child in children_of(index) {
                if active[child] {
                    active[child] = false;
                    if let Some(m) = mirror.as_deref_mut() {
                        m[child] = false;
                    }
                    self.dropped.push(child);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/authority/packing_ordering.rs"]
mod tests;
