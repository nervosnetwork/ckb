//! Admission validation gates executed against `AuthorityState`:
//! - Post-verification cycle-aware minimum fee-rate check,
//! - Input double-spend discovery and cycle-aware RBF validation (`rbf`),
//! - Pool-cell backing and symmetric read-before-spend (`cell_dep`/`dep_group`)
//!   checks (`validate_backing`, `validate_read_before_spend_backing`, `validate_order`),
//! - Per-root removable family budget enforcement (`validate_family_budget`).

use super::{
    component_limit,
    graph::{accepted, overflow, state_ancestors},
};
use crate::{
    authority::{
        jobs::Verified,
        model::{Accepted, Entry, Error, OutPointKey, hash_key},
        packing,
        state::AuthorityState,
    },
    constants::MAX_POOL_MUTATION_CANDIDATES,
    error::Reject,
    util::{FastHashSet, OutPointSet},
};
use ckb_app_config::TxPoolConfig;
use ckb_types::{
    core::{Capacity, FeeRate, error::OutPointError, tx_pool::get_transaction_weight},
    packed::OutPoint,
};
use std::collections::BTreeSet;

/// Input-conflict RBF victims and shared spent inputs. Only shared inputs block
/// replacement recovery; descendants can lose a producer without sharing an input.
#[derive(Default)]
pub(super) struct RbfConflicts {
    pub(super) inputs: OutPointSet<OutPointKey>,
    pub(super) victims: FastHashSet<[u8; 32]>,
}

/// Enforce the cycle-aware minimum fee rate using verified script cycles.
///
/// Pre-verification resolution can only check serialized bytes; once VM
/// execution proves the transaction's cycle cost, we enforce the exact
/// `get_transaction_weight(size, cycles)` floor here.
pub(super) fn enforce_post_verify_min_fee_rate(
    verified: &Verified,
    config: &TxPoolConfig,
) -> Result<(), Error> {
    if config.min_fee_rate <= FeeRate::zero() {
        return Ok(());
    }
    let weight = get_transaction_weight(verified.serialized_size(), verified.cycles());
    let min_fee = config.min_fee_rate.fee(weight);
    let fee = verified.resolved().fee;
    if fee < min_fee {
        return Err(Reject::LowFeeRate(config.min_fee_rate, min_fee.as_u64(), fee.as_u64()).into());
    }
    Ok(())
}

fn find_direct_conflicts(
    state: &AuthorityState,
    candidate: &Entry,
) -> (
    FastHashSet<[u8; 32]>,
    OutPointSet<OutPointKey>,
    Option<OutPoint>,
) {
    let mut direct = FastHashSet::default();
    let mut inputs = OutPointSet::default();
    let mut first_point = None;
    for point in candidate.transaction.input_pts_iter() {
        let key = OutPointKey::from_out_point(&point);
        if let Some(hash) = state.spenders.get(&key) {
            direct.insert(*hash);
            inputs.insert(key);
            first_point.get_or_insert(point);
        }
    }
    (direct, inputs, first_point)
}

fn validate_rbf_topology(
    state: &AuthorityState,
    candidate: &Entry,
    verified: &Verified,
    direct: &FastHashSet<[u8; 32]>,
    conflict_inputs: &OutPointSet<OutPointKey>,
    removed: &FastHashSet<[u8; 32]>,
    max_ancestors_count: usize,
) -> Result<(), Error> {
    let is_removed_descendant = |hash: &[u8; 32]| removed.contains(hash) && !direct.contains(hash);
    let mut producers = FastHashSet::default();
    for point in candidate.transaction.input_pts_iter() {
        let key = OutPointKey::from_out_point(&point);
        if verified.resolved().pool_cells.contains(&point) && !conflict_inputs.contains(&key) {
            return Err(Reject::RBFRejected("new Tx contains unconfirmed inputs".into()).into());
        }
        let producer = *key.tx_hash();
        if is_removed_descendant(&producer) {
            return Err(Reject::RBFRejected(
                "new Tx contains inputs in descendants of to be replaced Tx".into(),
            )
            .into());
        }
        if state
            .owner(&producer)
            .is_some_and(|e| e.accepted().is_some())
        {
            producers.insert(producer);
        }
    }
    if !producers.is_empty() {
        let ancestor_limit = producers
            .len()
            .checked_mul(max_ancestors_count)
            .ok_or_else(overflow)?;
        if state_ancestors(state, producers, None, ancestor_limit)?
            .iter()
            .any(is_removed_descendant)
        {
            return Err(Reject::RBFRejected(
                "Tx ancestors have common with conflict Tx descendants".into(),
            )
            .into());
        }
    }
    for point in verified.resolved().transaction.related_dep_out_points() {
        if removed.contains(&hash_key(&point.tx_hash())) {
            return Err(
                Reject::RBFRejected("new Tx contains cell deps from conflicts".into()).into(),
            );
        }
    }
    Ok(())
}

fn validate_rbf_fee(
    state: &AuthorityState,
    verified: &Verified,
    removed: &FastHashSet<[u8; 32]>,
    config: &TxPoolConfig,
) -> Result<(), Error> {
    let fee_error = || {
        Error::Rejected(Reject::RBFRejected(
            "calculate_min_replace_fee failed".into(),
        ))
    };
    let total = removed.iter().try_fold(Capacity::zero(), |sum, hash| {
        sum.safe_add(accepted(state.owner(hash).ok_or(Error::Stale)?)?.fee)
            .map_err(|_| fee_error())
    })?;
    let weight = get_transaction_weight(verified.serialized_size(), verified.cycles());
    let required = total
        .safe_add(config.min_rbf_rate.fee(weight))
        .map_err(|_| fee_error())?;
    if verified.resolved().fee < required {
        return Err(Reject::RBFRejected(format!(
            "Tx's current fee is {}, expect it to >= {required} to replace old txs",
            verified.resolved().fee
        ))
        .into());
    }
    Ok(())
}

/// Discover direct input conflicts and validate all RBF rules, pricing the
/// replacement fee increment by cycle-aware `get_transaction_weight`.
pub(super) fn rbf(
    state: &AuthorityState,
    candidate: &Entry,
    verified: &Verified,
    config: &TxPoolConfig,
) -> Result<RbfConflicts, Error> {
    if !verified.resolved().premises.has_spent() {
        return Ok(RbfConflicts::default());
    }
    let (direct, inputs, conflict_point) = find_direct_conflicts(state, candidate);
    if direct.is_empty() {
        return Ok(RbfConflicts::default());
    }
    if config.min_rbf_rate <= config.min_fee_rate {
        return Err(
            Reject::Resolve(OutPointError::Dead(conflict_point.ok_or(Error::Stale)?)).into(),
        );
    }
    let Some(removed) =
        state.descendants_of_roots(direct.iter().copied(), None, MAX_POOL_MUTATION_CANDIDATES)?
    else {
        return Err(Reject::RBFRejected(format!(
            "Tx conflict with too many txs, conflict txs count: {}, expect <= {} (count is a lower bound)",
            MAX_POOL_MUTATION_CANDIDATES.saturating_add(1),
            MAX_POOL_MUTATION_CANDIDATES
        ))
        .into());
    };
    validate_rbf_topology(
        state,
        candidate,
        verified,
        &direct,
        &inputs,
        &removed,
        config.max_ancestors_count,
    )?;
    validate_rbf_fee(state, verified, &removed, config)?;
    Ok(RbfConflicts {
        inputs,
        victims: removed,
    })
}

/// Validate that none of the candidate's resolved pool producers were removed
/// as RBF victims, and collect all surviving accepted pool parents in one pass.
/// Independent on-chain transactions (`pool_cells.is_empty()`) skip `state.owners`.
pub(super) fn resolve_pool_parents(
    state: &AuthorityState,
    verified: &Verified,
    removed: &FastHashSet<[u8; 32]>,
) -> Result<BTreeSet<[u8; 32]>, Error> {
    let mut parents = BTreeSet::new();
    for point in &verified.resolved().pool_cells {
        let producer = *OutPointKey::from_out_point(point).tx_hash();
        if !removed.is_empty() && removed.contains(&producer) {
            return Err(Reject::Resolve(OutPointError::Dead(point.clone())).into());
        }
        if state
            .owner(&producer)
            .is_some_and(|e| e.accepted().is_some())
        {
            parents.insert(producer);
        }
    }
    Ok(parents)
}

/// Enforce CKB consensus read-before-spend (`cell_dep` / `dep_group`) admission
/// invariants symmetrically regardless of arrival order:
/// - Self-read-spend (`reader == spender`) is consensus-valid.
/// - A causal ancestor spending a cell read by its descendant is permanently
///   unexecutable and rejected with `OutPointError::Dead`.
/// - Non-ancestor spenders and readers coexist symmetrically in the pool and
///   are ordered lazily during post-selection block packing.
pub(super) fn validate_read_before_spend_backing(
    state: &AuthorityState,
    verified: &Verified,
    candidate_ancestors: &FastHashSet<[u8; 32]>,
    late_descendants: &FastHashSet<[u8; 32]>,
) -> Result<(), Error> {
    let resolved = verified.resolved();
    // Both `candidate_ancestors` and `late_descendants` already exclude
    // `removed` and `candidate_hash` by construction.
    if resolved.premises.has_spent() && !candidate_ancestors.is_empty() {
        for point in resolved.transaction.related_dep_out_points() {
            let key = OutPointKey::from_out_point(point);
            if let Some(spender) = state.spenders.get(&key)
                && candidate_ancestors.contains(spender)
            {
                return Err(Reject::Resolve(OutPointError::Dead(point.clone())).into());
            }
        }
    }
    if !late_descendants.is_empty() {
        check_inputs_against_late_readers(
            state,
            &resolved.transaction.resolved_inputs,
            late_descendants,
        )?;
        // Transitive bridge check: when `anc` is a causal ancestor of
        // `candidate` and `candidate` becomes a parent of `late_desc`, `anc`
        // becomes a strict causal ancestor of `late_desc` and cannot spend a
        // cell that `late_desc` reads as a `cell_dep`.
        for anc_hash in candidate_ancestors {
            let anc_accepted = accepted(state.owner(anc_hash).ok_or(Error::Stale)?)?;
            check_inputs_against_late_readers(
                state,
                &anc_accepted.resolution.inputs,
                late_descendants,
            )?;
        }
    }
    Ok(())
}

fn check_inputs_against_late_readers(
    state: &AuthorityState,
    inputs: &[ckb_types::core::cell::CellMeta],
    late_descendants: &FastHashSet<[u8; 32]>,
) -> Result<(), Error> {
    for cell in inputs {
        let key = OutPointKey::from_out_point(&cell.out_point);
        if let Some(readers) = state.cell_deps.get(&key) {
            for reader in readers.iter() {
                if late_descendants.contains(reader) {
                    return Err(Reject::Resolve(OutPointError::Dead(cell.out_point.clone())).into());
                }
            }
        }
    }
    Ok(())
}

/// Reject joins or late-producer bridges whose mandatory causal ancestor set
/// contains a cycle across causal and read-before-spend edges (permanently
/// unexecutable in any block).
pub(super) fn validate_order<'a>(
    members: &FastHashSet<[u8; 32]>,
    mut lookup: impl FnMut(&[u8; 32]) -> Result<&'a Accepted, Error>,
) -> Result<(), Error> {
    let owners: Vec<_> = members
        .iter()
        .map(|hash| lookup(hash).map(|accepted| (*hash, accepted)))
        .collect::<Result<Vec<_>, Error>>()?;
    if !packing::executable(&owners)? {
        return Err(Reject::Invalidated(
            "required transactions have incompatible cell read and spend order".into(),
        )
        .into());
    }
    Ok(())
}

/// Ensure every surviving causal family stays removable in a single bounded
/// mutation (`<= MAX_POOL_MUTATION_CANDIDATES`), preventing structural pinning
/// where a root cannot be evicted or replaced in one transaction.
pub(super) fn validate_family_budget(
    state: &AuthorityState,
    ancestors: &FastHashSet<[u8; 32]>,
    late: &FastHashSet<[u8; 32]>,
    removed: &FastHashSet<[u8; 32]>,
) -> Result<(), Error> {
    let extra = late
        .iter()
        .filter(|h| !removed.contains(*h))
        .count()
        .saturating_add(1);
    if extra > MAX_POOL_MUTATION_CANDIDATES {
        return Err(component_limit());
    }
    // In a finite DAG, every surviving ancestor's family is a subset of at
    // least one surviving causal root's family, so checking only surviving
    // roots is both necessary and sufficient.
    for root in ancestors {
        let root_accepted = accepted(state.owner(root).ok_or(Error::Stale)?)?;
        let is_surviving_root = if removed.is_empty() {
            root_accepted.parents.is_empty()
        } else {
            root_accepted
                .parents
                .iter()
                .all(|parent| removed.contains(parent))
        };
        if !is_surviving_root {
            continue;
        }
        let known = state.descendants.get(root).map_or(1, |agg| agg.count);
        if known.saturating_add(extra) <= MAX_POOL_MUTATION_CANDIDATES {
            continue;
        }
        if late.is_empty() && removed.is_empty() {
            return Err(component_limit());
        }
        let Some(family) = state.descendants_of_roots(
            [*root],
            Some(removed),
            MAX_POOL_MUTATION_CANDIDATES.saturating_sub(1),
        )?
        else {
            return Err(component_limit());
        };
        let others = family.iter().filter(|hash| !late.contains(*hash)).count();
        if others.saturating_add(extra) > MAX_POOL_MUTATION_CANDIDATES {
            return Err(component_limit());
        }
    }
    Ok(())
}
