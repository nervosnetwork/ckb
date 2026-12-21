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

#[derive(Clone, Copy)]
enum DeltaKind {
    Released,
    Acquired,
}

#[derive(Clone, Copy, Default)]
struct AccountDelta {
    released: Amount,
    acquired: Amount,
}

impl AccountDelta {
    fn single(amount: Amount, kind: DeltaKind) -> Self {
        match kind {
            DeltaKind::Released => Self {
                released: amount,
                acquired: Amount::default(),
            },
            DeltaKind::Acquired => Self {
                released: Amount::default(),
                acquired: amount,
            },
        }
    }

    fn add(&mut self, amount: Amount, kind: DeltaKind) -> Result<(), Error> {
        let target = match kind {
            DeltaKind::Released => &mut self.released,
            DeltaKind::Acquired => &mut self.acquired,
        };
        *target = target
            .checked_add(amount)
            .ok_or(Error::Full("quota arithmetic".into()))?;
        Ok(())
    }

    fn is_nonzero(self) -> bool {
        self.released != Amount::default() || self.acquired != Amount::default()
    }
}

enum PeerDeltas {
    None,
    One(PeerIndex, AccountDelta),
    Many(FastHashMap<PeerIndex, AccountDelta>),
}

impl PeerDeltas {
    fn add(&mut self, peer: PeerIndex, amount: Amount, kind: DeltaKind) -> Result<(), Error> {
        match self {
            Self::None => {
                *self = Self::One(peer, AccountDelta::single(amount, kind));
                Ok(())
            }
            Self::One(first, delta) if *first == peer => delta.add(amount, kind),
            Self::One(first, first_delta) => {
                let mut map = fast_hash_map(4);
                map.insert(*first, *first_delta);
                map.insert(peer, AccountDelta::single(amount, kind));
                *self = Self::Many(map);
                Ok(())
            }
            Self::Many(map) => map.entry(peer).or_default().add(amount, kind),
        }
    }
}

enum PeerTransitions {
    None,
    One(PeerIndex, Amount),
    Many(Vec<(PeerIndex, Amount)>),
}

/// Verified net account balances produced during preflight and applied
/// infallibly during commit.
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
        delta: AccountDelta,
        limits: &Limits,
    ) -> Result<(Amount, bool), Error> {
        let next = current
            .checked_sub(delta.released)
            .ok_or(Error::Fault("quota counter"))?
            .checked_add(delta.acquired)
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
        let mut fixed = [AccountDelta::default(); 4];
        let mut peer_deltas = PeerDeltas::None;
        let mut accumulate = |entry: &Entry, kind: DeltaKind| -> Result<(), Error> {
            for (account, amount) in owner_accounts(entry).into_iter().flatten() {
                match account {
                    Account::Accepted => fixed[0].add(amount, kind)?,
                    Account::Pipeline => fixed[1].add(amount, kind)?,
                    Account::Remote => fixed[2].add(amount, kind)?,
                    Account::History => fixed[3].add(amount, kind)?,
                    Account::Peer(peer) => peer_deltas.add(peer, amount, kind)?,
                }
            }
            Ok(())
        };
        for edit in edits {
            if edit.is_noop() {
                continue;
            }
            if let Some(before) = edit.before.as_deref() {
                accumulate(before, DeltaKind::Released)?;
            }
            if let Some(after) = edit.after.as_deref() {
                accumulate(after, DeltaKind::Acquired)?;
            }
        }
        let mut returned_capacity = false;
        for (slot, (account, delta)) in next_fixed
            .iter_mut()
            .zip(FIXED_ACCOUNTS.into_iter().zip(fixed))
        {
            if delta.is_nonzero() {
                let (next, returned) = Self::project_account(*slot, account, delta, limits)?;
                *slot = next;
                returned_capacity |= returned;
            }
        }
        let peers = match peer_deltas {
            PeerDeltas::None => PeerTransitions::None,
            PeerDeltas::One(peer, delta) => {
                let current = self.get(Account::Peer(peer));
                let (next, returned) =
                    Self::project_account(current, Account::Peer(peer), delta, limits)?;
                returned_capacity |= returned;
                if next == current {
                    PeerTransitions::None
                } else {
                    PeerTransitions::One(peer, next)
                }
            }
            PeerDeltas::Many(map) => {
                let mut transitions = Vec::with_capacity(map.len());
                for (peer, delta) in map {
                    let current = self.get(Account::Peer(peer));
                    let (next, returned) =
                        Self::project_account(current, Account::Peer(peer), delta, limits)?;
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
