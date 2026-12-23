//! Inline owner accounting stored directly inside `AuthorityState`.

use super::change::OwnerEdit;
use crate::{
    core::{
        entry::{Amount, Entry, Error, Phase},
        limits::{Account, AccountSnapshot, Limits},
    },
    util::{FastHashMap, fast_hash_map},
};
use ckb_network::PeerIndex;
use std::collections::HashMap;

/// Map one live owner's phase and source onto up to three charged accounts.
///
/// - `Accepted`: `Accepted` only.
/// - `Replaced`: `History` + `Pipeline`.
/// - Preaccepted (`Resolve`/`Verify`/`Waiting`): `Pipeline` plus optional
///   `Remote` and `Peer(p)`.
pub(in crate::core) fn owner_accounts(entry: &Entry) -> [Option<(Account, Amount)>; 3] {
    let amount = entry.charge();
    match &entry.phase {
        Phase::Accepted(_) => [Some((Account::Accepted, amount)), None, None],
        Phase::Replaced(_) => [
            Some((Account::History, amount)),
            Some((Account::Pipeline, amount)),
            None,
        ],
        Phase::Resolve | Phase::Verify(_) | Phase::Waiting(_) => {
            match entry.source.residency_peer() {
                Some(peer) => [
                    Some((Account::Pipeline, amount)),
                    Some((Account::Remote, amount)),
                    Some((Account::Peer(peer), amount)),
                ],
                None => [Some((Account::Pipeline, amount)), None, None],
            }
        }
    }
}

/// Inline owner accounting owned directly by `AuthorityState`.
///
/// The four fixed accounts sit inline with zero map lookups; peer subquotas
/// live in a compact map cleaned up whenever a peer reaches zero.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AccountUsage {
    pub(crate) accepted: Amount,
    pub(in crate::core) pipeline: Amount,
    pub(in crate::core) remote: Amount,
    pub(crate) history: Amount,
    pub(in crate::core) peers: HashMap<PeerIndex, Amount>,
}

#[derive(Clone, Copy, Default)]
struct AccountDelta {
    released: Amount,
    acquired: Amount,
}

impl AccountDelta {
    fn add(&mut self, amount: Amount, acquired: bool) -> Result<(), Error> {
        let target = if acquired {
            &mut self.acquired
        } else {
            &mut self.released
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
    fn add(&mut self, peer: PeerIndex, amount: Amount, acquired: bool) -> Result<(), Error> {
        match self {
            Self::None => {
                let mut delta = AccountDelta::default();
                delta.add(amount, acquired)?;
                *self = Self::One(peer, delta);
                Ok(())
            }
            Self::One(first, delta) if *first == peer => delta.add(amount, acquired),
            Self::One(first, first_delta) => {
                let mut map = fast_hash_map(4);
                map.insert(*first, *first_delta);
                map.entry(peer).or_default().add(amount, acquired)?;
                *self = Self::Many(map);
                Ok(())
            }
            Self::Many(map) => map.entry(peer).or_default().add(amount, acquired),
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
pub(crate) struct UsageTransition {
    next_fixed: [Amount; 4],
    peers: PeerTransitions,
    returned_capacity: bool,
}

impl AccountUsage {
    pub(in crate::core) fn get(&self, account: Account) -> Amount {
        match account {
            Account::Accepted => self.accepted,
            Account::Pipeline => self.pipeline,
            Account::Remote => self.remote,
            Account::History => self.history,
            Account::Peer(peer) => self.peers.get(&peer).copied().unwrap_or_default(),
        }
    }

    /// Try charging `entry` against all of its routed accounts under `limits`.
    /// Returns `false` without mutating `self` if any account would overflow or
    /// exceed its finite limit.
    pub(in crate::core) fn try_add_entry(&mut self, entry: &Entry, limits: &Limits) -> bool {
        let mut staged = [None; 3];
        for (slot, (account, charge)) in staged
            .iter_mut()
            .zip(owner_accounts(entry).into_iter().flatten())
        {
            let Some(projected) = self
                .get(account)
                .checked_add(charge)
                .filter(|amount| amount.fits(limits.for_account(account)))
            else {
                return false;
            };
            *slot = Some((account, projected));
        }
        for (account, next) in staged.into_iter().flatten() {
            self.set(account, next);
        }
        true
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
    pub(crate) fn plan_edits(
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
        let mut accumulate = |entry: &Entry, acquired: bool| -> Result<(), Error> {
            for (account, amount) in owner_accounts(entry).into_iter().flatten() {
                match account {
                    Account::Accepted => fixed[0].add(amount, acquired)?,
                    Account::Pipeline => fixed[1].add(amount, acquired)?,
                    Account::Remote => fixed[2].add(amount, acquired)?,
                    Account::History => fixed[3].add(amount, acquired)?,
                    Account::Peer(peer) => peer_deltas.add(peer, amount, acquired)?,
                }
            }
            Ok(())
        };
        for edit in edits {
            if let Some(before) = edit.before() {
                accumulate(before, false)?;
            }
            if let Some(after) = edit.after() {
                accumulate(after, true)?;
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
    pub(in crate::core) fn apply_transition(&mut self, transition: UsageTransition) -> bool {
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

    /// A submission can release its own pipeline and history reservations, and
    /// retiring older recovery records releases their exact charges from both
    /// `History` and `Pipeline` before adding the new history records.
    pub(crate) fn history_fits(
        &self,
        added: Amount,
        released_history: Amount,
        before: Option<&Entry>,
        limits: &Limits,
    ) -> bool {
        let released = before.map(owner_accounts).unwrap_or_default();
        [Account::History, Account::Pipeline]
            .into_iter()
            .all(|account| {
                let before_credit = released
                    .iter()
                    .flatten()
                    .find(|(key, _)| *key == account)
                    .map_or(Amount::default(), |(_, amount)| *amount);
                let Some(credit) = before_credit.checked_add(released_history) else {
                    return false;
                };
                self.get(account)
                    .checked_sub(credit)
                    .and_then(|used| used.checked_add(added))
                    .is_some_and(|used| used.fits(limits.for_account(account)))
            })
    }

    pub(crate) fn rejection_snapshot(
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
}
