//! Inline owner accounting stored directly inside `AuthorityState`.

use super::{Account, AccountSnapshot, Amount, Limits, owner_accounts};
use crate::authority::model::{Entry, Error};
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

    fn sub_account(&mut self, account: Account, delta: Amount) -> Result<(), Error> {
        let next = self
            .get(account)
            .checked_sub(delta)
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

    fn check_account_delta(
        &self,
        account: Account,
        removed: Amount,
        added: Amount,
        limits: &Limits,
    ) -> Result<(), Error> {
        let projected = self
            .get(account)
            .checked_sub(removed)
            .ok_or(Error::Fault("quota counter"))?
            .checked_add(added);
        if projected.is_none_or(|amount| !amount.fits(limits.for_account(account))) {
            return Err(Error::Full(account.full_reason()));
        }
        Ok(())
    }

    /// Check whether replacing `before` with `after` fits all account limits
    /// without mutating live usage.
    ///
    /// Tracks the four fixed accounts inline on the stack so non-peer commits
    /// (local admissions, RBF, evictions, reorgs) perform zero heap allocations.
    pub(in crate::authority) fn check_delta<'a>(
        &self,
        before: impl Iterator<Item = &'a Entry>,
        after: impl Iterator<Item = &'a Entry>,
        limits: &Limits,
    ) -> Result<(), Error> {
        const FIXED_ACCOUNTS: [Account; 4] = [
            Account::Accepted,
            Account::Pipeline,
            Account::Remote,
            Account::History,
        ];
        let mut fixed = [(Amount::default(), Amount::default()); 4];
        let mut peers: Vec<(PeerIndex, Amount, Amount)> = Vec::new();
        let mut accumulate = |entry: &Entry, is_after: bool| -> Result<(), Error> {
            for (account, amount) in owner_accounts(entry).into_iter().flatten() {
                let slot = match account {
                    Account::Accepted => {
                        if is_after {
                            &mut fixed[0].1
                        } else {
                            &mut fixed[0].0
                        }
                    }
                    Account::Pipeline => {
                        if is_after {
                            &mut fixed[1].1
                        } else {
                            &mut fixed[1].0
                        }
                    }
                    Account::Remote => {
                        if is_after {
                            &mut fixed[2].1
                        } else {
                            &mut fixed[2].0
                        }
                    }
                    Account::History => {
                        if is_after {
                            &mut fixed[3].1
                        } else {
                            &mut fixed[3].0
                        }
                    }
                    Account::Peer(peer) => {
                        let entry = match peers.iter_mut().find(|(p, _, _)| *p == peer) {
                            Some(found) => found,
                            None => {
                                peers.push((peer, Amount::default(), Amount::default()));
                                // Just pushed above; always present.
                                peers
                                    .last_mut()
                                    .ok_or(Error::Full("quota arithmetic".into()))?
                            }
                        };
                        if is_after { &mut entry.2 } else { &mut entry.1 }
                    }
                };
                *slot = slot
                    .checked_add(amount)
                    .ok_or(Error::Full("quota arithmetic".into()))?;
            }
            Ok(())
        };
        for entry in before {
            accumulate(entry, false)?;
        }
        for entry in after {
            accumulate(entry, true)?;
        }
        for (account, (old, new)) in FIXED_ACCOUNTS.into_iter().zip(fixed) {
            if old != new {
                self.check_account_delta(
                    account,
                    old.positive_difference(new),
                    new.positive_difference(old),
                    limits,
                )?;
            }
        }
        for (peer, old, new) in peers {
            if old != new {
                self.check_account_delta(
                    Account::Peer(peer),
                    old.positive_difference(new),
                    new.positive_difference(old),
                    limits,
                )?;
            }
        }
        Ok(())
    }

    /// Fast O(1) check for a single owner edit without allocating a map.
    pub(in crate::authority) fn check_single(
        &self,
        before: Option<&Entry>,
        after: Option<&Entry>,
        limits: &Limits,
    ) -> Result<(), Error> {
        let old_accounts = before.map(owner_accounts).unwrap_or_default();
        let new_accounts = after.map(owner_accounts).unwrap_or_default();
        for (account, new_amount) in new_accounts.into_iter().flatten() {
            let old_amount = old_accounts
                .iter()
                .flatten()
                .find(|(a, _)| *a == account)
                .map_or(Amount::default(), |(_, amount)| *amount);
            let added = new_amount.positive_difference(old_amount);
            if added != Amount::default() {
                self.check_account_delta(
                    account,
                    old_amount.positive_difference(new_amount),
                    added,
                    limits,
                )?;
            }
        }
        Ok(())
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

    /// Apply one validated owner edit to live usage.
    pub(in crate::authority) fn apply_edit(
        &mut self,
        before: Option<&Entry>,
        after: Option<&Entry>,
    ) -> Result<(), Error> {
        if let Some(before) = before {
            for (account, amount) in owner_accounts(before).into_iter().flatten() {
                self.sub_account(account, amount)?;
            }
        }
        if let Some(after) = after {
            for (account, amount) in owner_accounts(after).into_iter().flatten() {
                self.add_account(account, amount)?;
            }
        }
        Ok(())
    }

    /// Compare live usage against a pre-transition snapshot so maintenance wakes
    /// only when net capacity was returned (not on equal-sized replacements).
    pub(in crate::authority) fn has_returned_capacity_since(
        &self,
        before_fixed: [Amount; 4],
        mut before_peers: impl Iterator<Item = (PeerIndex, Amount)>,
    ) -> bool {
        let after_fixed = [self.accepted, self.pipeline, self.remote, self.history];
        if before_fixed
            .into_iter()
            .zip(after_fixed)
            .any(|(old, new)| old.positive_difference(new) != Amount::default())
        {
            return true;
        }
        before_peers.any(|(peer, old)| {
            let new = self.peers.get(&peer).copied().unwrap_or_default();
            old.positive_difference(new) != Amount::default()
        })
    }

    /// Snapshot the four fixed accounts before a transition for
    /// [`Self::has_returned_capacity_since`].
    pub(in crate::authority) fn fixed_snapshot(&self) -> [Amount; 4] {
        [self.accepted, self.pipeline, self.remote, self.history]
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
