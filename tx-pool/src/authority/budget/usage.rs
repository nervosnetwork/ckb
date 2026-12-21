//! Inline owner accounting stored directly inside `AuthorityState`.

use super::{Account, AccountSnapshot, Amount, Limits, owner_accounts};
use crate::{
    authority::{
        model::{Entry, Error},
        state::OwnerEdit,
    },
    util::{FastHashMap, fast_hash_map},
};
use ckb_network::PeerIndex;
#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::HashMap;

/// Inline owner accounting owned directly by `AuthorityState`.
///
/// The four fixed accounts sit inline with zero map lookups; peer subquotas
/// live in a compact map cleaned up whenever a peer reaches zero.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::authority) struct AccountUsage {
    pub(in crate::authority) accepted: Amount,
    pub(in crate::authority) pipeline: Amount,
    pub(in crate::authority) remote: Amount,
    pub(in crate::authority) history: Amount,
    pub(in crate::authority) peers: HashMap<PeerIndex, Amount>,
}

enum PeerDeltas {
    None,
    One(PeerIndex, Amount, Amount),
    Many(FastHashMap<PeerIndex, (Amount, Amount)>),
}

impl PeerDeltas {
    fn add(&mut self, peer: PeerIndex, amount: Amount, is_after: bool) -> Result<(), Error> {
        let initial = if is_after {
            (Amount::default(), amount)
        } else {
            (amount, Amount::default())
        };
        match self {
            Self::None => {
                *self = Self::One(peer, initial.0, initial.1);
                Ok(())
            }
            Self::One(first, old, new) if *first == peer => {
                let target = if is_after { new } else { old };
                *target = target
                    .checked_add(amount)
                    .ok_or(Error::Full("quota arithmetic".into()))?;
                Ok(())
            }
            Self::One(first, old, new) => {
                let mut map = fast_hash_map(4);
                map.insert(*first, (*old, *new));
                map.insert(peer, initial);
                *self = Self::Many(map);
                Ok(())
            }
            Self::Many(map) => {
                let (old, new) = map.entry(peer).or_default();
                let target = if is_after { new } else { old };
                *target = target
                    .checked_add(amount)
                    .ok_or(Error::Full("quota arithmetic".into()))?;
                Ok(())
            }
        }
    }
}

enum PeerTransitions {
    None,
    One(PeerIndex, Amount),
    Many(Vec<(PeerIndex, Amount)>),
}

/// Verified net account balances produced once during preflight and applied
/// infallibly during commit, eliminating duplicate per-edit accounting and
/// pre/post capacity snapshots.
pub(in crate::authority) struct UsageTransition {
    next_fixed: [Amount; 4],
    peers: PeerTransitions,
    returned_capacity: bool,
}

impl AccountUsage {
    pub(in crate::authority) fn get(&self, account: Account) -> Amount {
        match account {
            Account::Accepted => self.accepted,
            Account::Pipeline => self.pipeline,
            Account::Remote => self.remote,
            Account::History => self.history,
            Account::Peer(peer) => self.peers.get(&peer).copied().unwrap_or_default(),
        }
    }

    pub(super) fn add_account(&mut self, account: Account, delta: Amount) -> Result<(), Error> {
        let next = self
            .get(account)
            .checked_add(delta)
            .ok_or(Error::Fault("quota counter"))?;
        self.set(account, next);
        Ok(())
    }

    fn set(&mut self, account: Account, value: Amount) {
        match account {
            Account::Accepted => self.accepted = value,
            Account::Pipeline => self.pipeline = value,
            Account::Remote => self.remote = value,
            Account::History => self.history = value,
            Account::Peer(peer) => {
                if value == Amount::default() {
                    self.peers.remove(&peer);
                } else {
                    self.peers.insert(peer, value);
                }
            }
        }
    }

    fn project_account(
        current: Amount,
        account: Account,
        old: Amount,
        new: Amount,
        limits: &Limits,
    ) -> Result<(Amount, bool), Error> {
        let next = current
            .checked_sub(old)
            .ok_or(Error::Fault("quota counter"))?
            .checked_add(new)
            .filter(|amount| amount.fits(limits.for_account(account)))
            .ok_or_else(|| Error::Full(account.full_reason()))?;
        Ok((next, current.positive_difference(next) != Amount::default()))
    }

    /// Validate `edits` against `limits` without mutating live usage and return
    /// the verified post-commit account balances plus whether net capacity is
    /// returned in any coordinate.
    ///
    /// Tracks the four fixed accounts and a single peer inline on the stack so
    /// both local and single-peer remote commits perform zero heap allocations;
    /// multi-peer batches aggregate in O(P) via `FastHashMap`.
    pub(in crate::authority) fn plan_edits(
        &self,
        edits: &[OwnerEdit],
        limits: &Limits,
    ) -> Result<UsageTransition, Error> {
        const FIXED_ACCOUNTS: [Account; 4] = [
            Account::Accepted,
            Account::Pipeline,
            Account::Remote,
            Account::History,
        ];
        let mut next_fixed = [self.accepted, self.pipeline, self.remote, self.history];
        let mut fixed = [(Amount::default(), Amount::default()); 4];
        let mut peer_deltas = PeerDeltas::None;
        let mut accumulate = |entry: &Entry, is_after: bool| -> Result<(), Error> {
            for (account, amount) in owner_accounts(entry).into_iter().flatten() {
                let slot = match account {
                    Account::Accepted => &mut fixed[0],
                    Account::Pipeline => &mut fixed[1],
                    Account::Remote => &mut fixed[2],
                    Account::History => &mut fixed[3],
                    Account::Peer(peer) => {
                        peer_deltas.add(peer, amount, is_after)?;
                        continue;
                    }
                };
                let target = if is_after { &mut slot.1 } else { &mut slot.0 };
                *target = target
                    .checked_add(amount)
                    .ok_or(Error::Full("quota arithmetic".into()))?;
            }
            Ok(())
        };
        for edit in edits {
            if edit.is_noop() {
                continue;
            }
            if let Some(before) = edit.before.as_deref() {
                accumulate(before, false)?;
            }
            if let Some(after) = edit.after.as_deref() {
                accumulate(after, true)?;
            }
        }
        let mut returned_capacity = false;
        for (slot, (account, (old, new))) in next_fixed
            .iter_mut()
            .zip(FIXED_ACCOUNTS.into_iter().zip(fixed))
        {
            if old != Amount::default() || new != Amount::default() {
                let (next, returned) = Self::project_account(*slot, account, old, new, limits)?;
                *slot = next;
                returned_capacity |= returned;
            }
        }
        let peers = match peer_deltas {
            PeerDeltas::None => PeerTransitions::None,
            PeerDeltas::One(peer, old, new) => {
                let current = self.get(Account::Peer(peer));
                let (next, returned) =
                    Self::project_account(current, Account::Peer(peer), old, new, limits)?;
                returned_capacity |= returned;
                if next == current {
                    PeerTransitions::None
                } else {
                    PeerTransitions::One(peer, next)
                }
            }
            PeerDeltas::Many(map) => {
                let mut transitions = Vec::with_capacity(map.len());
                for (peer, (old, new)) in map {
                    let current = self.get(Account::Peer(peer));
                    let (next, returned) =
                        Self::project_account(current, Account::Peer(peer), old, new, limits)?;
                    returned_capacity |= returned;
                    if next != current {
                        transitions.push((peer, next));
                    }
                }
                PeerTransitions::Many(transitions)
            }
        };
        Ok(UsageTransition {
            next_fixed,
            peers,
            returned_capacity,
        })
    }

    /// Install a preflight-verified [`UsageTransition`] in O(1) for fixed
    /// accounts and single-peer updates, returning `true` if net capacity was
    /// freed in any account.
    pub(in crate::authority) fn apply_transition(&mut self, transition: UsageTransition) -> bool {
        let [accepted, pipeline, remote, history] = transition.next_fixed;
        self.accepted = accepted;
        self.pipeline = pipeline;
        self.remote = remote;
        self.history = history;
        match transition.peers {
            PeerTransitions::None => {}
            PeerTransitions::One(peer, next) => self.set(Account::Peer(peer), next),
            PeerTransitions::Many(peers) => {
                for (peer, next) in peers {
                    self.set(Account::Peer(peer), next);
                }
            }
        }
        transition.returned_capacity
    }

    /// A submission can release its own pipeline and history reservations.
    /// Retiring a prior recovery record offsets both charges equally.
    pub(in crate::authority) fn history_fits(
        &self,
        added: Amount,
        before: Option<&Entry>,
        limits: &Limits,
    ) -> bool {
        let released = before.map(owner_accounts).unwrap_or_default();
        [Account::History, Account::Pipeline]
            .into_iter()
            .all(|account| {
                let credit = released
                    .iter()
                    .flatten()
                    .find(|(key, _)| *key == account)
                    .map_or(Amount::default(), |(_, amount)| *amount);
                self.get(account)
                    .checked_sub(credit)
                    .and_then(|used| used.checked_add(added))
                    .is_some_and(|used| used.fits(limits.for_account(account)))
            })
    }

    pub(in crate::authority) fn rejection_snapshot(
        &self,
        limits: &Limits,
        peer: Option<PeerIndex>,
    ) -> [Option<AccountSnapshot>; 5] {
        [
            Some(("accepted", Account::Accepted)),
            Some(("pipeline", Account::Pipeline)),
            Some(("remote", Account::Remote)),
            peer.map(|peer| ("peer", Account::Peer(peer))),
            Some(("history", Account::History)),
        ]
        .map(|account| {
            account.map(|(account, key)| AccountSnapshot {
                account,
                usage: self.get(key),
                limit: limits.for_account(key),
            })
        })
    }

    #[cfg(test)]
    pub(in crate::authority) fn to_owner_usage(&self) -> OwnerUsage {
        OwnerUsage {
            accepted: self.accepted,
            pipeline: self.pipeline,
            remote: self.remote,
            history: self.history,
            peers: self.peers.iter().map(|(k, v)| (*k, *v)).collect(),
        }
    }
}

#[cfg(test)]
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::authority) struct OwnerUsage {
    pub(in crate::authority) accepted: Amount,
    pub(in crate::authority) pipeline: Amount,
    pub(in crate::authority) remote: Amount,
    pub(in crate::authority) history: Amount,
    pub(in crate::authority) peers: BTreeMap<PeerIndex, Amount>,
}
