//! Layer 2 `policy` admission, preview, and wake fixtures over `core::store::Store`
//! with zero `runtime` or `service` coupling.

use super::{
    store::{AcceptSpec, entry, verification_fixture, verification_fixture_spec},
    txs::config,
};
use crate::{
    core::{
        entry::{Entry, Error, OutPointKey, Phase, Source, Status, Verified},
        outbox::Batch,
        store::Store,
    },
    error::Reject,
    policy::{ingress::BoundedTransaction, membership, waiting},
};
use ckb_app_config::TxPoolConfig;
use ckb_types::{core::TransactionView, packed::Byte32};
use std::sync::Arc;

pub(crate) fn bounded(tx: TransactionView) -> BoundedTransaction {
    BoundedTransaction::try_new(tx).unwrap()
}

/// Seed accepted ownership with exact target metadata in one single commit.
pub(crate) fn accept_spec(store: &Store, transaction: TransactionView, spec: AcceptSpec) -> Byte32 {
    let arrival = store.next_arrival().unwrap();
    let candidate =
        Entry::try_new(Arc::new(transaction), arrival, spec.source, Phase::Resolve).unwrap();
    let before = store.point(&candidate.hash()).1;
    let verified = verification_fixture_spec(store, &candidate, spec);
    let receipt = membership::PreparedAdmissionInput::new(&candidate, &verified, &config())
        .unwrap()
        .commit(store, before)
        .unwrap();
    assert!(
        receipt.verdict.is_ok(),
        "fixture admission rejected: {:?}",
        receipt.verdict.err()
    );
    candidate.hash()
}

/// Commit admission with synthetic verification; membership policy is production code.
pub(crate) fn commit_admission(
    store: &Store,
    candidate: &Arc<Entry>,
    fee: u64,
    cycles: u64,
    status: Status,
    config: &TxPoolConfig,
) -> Result<(Option<Arc<Batch>>, Option<Reject>), Error> {
    let before = store.point(&candidate.hash()).1;
    let verified = verification_fixture(store, candidate, fee, cycles, status);
    let receipt = membership::PreparedAdmissionInput::new(candidate, &verified, config)?
        .commit(store, before)?;
    Ok((receipt.notice, receipt.verdict.err()))
}

/// Test selector for [`commit_verified`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Commit,
    Preview,
    Plug,
}

/// Commit or preview an already-verified candidate in one shot.
pub(crate) fn commit_verified(
    store: &Store,
    candidate: &Arc<Entry>,
    before: Option<Arc<Entry>>,
    verified: &Verified,
    config: &TxPoolConfig,
    admission: Admission,
) -> Result<(Option<Arc<Batch>>, Option<Reject>), Error> {
    let mut prepared = membership::PreparedAdmissionInput::new(candidate, verified, config)?;
    match admission {
        Admission::Commit => {
            let receipt = prepared.commit(store, before)?;
            Ok((receipt.notice, receipt.verdict.err()))
        }
        Admission::Preview => Ok((None, prepared.preview(store, before)?.err())),
        Admission::Plug => {
            let receipt = prepared.plug(store, before)?;
            Ok((receipt.notice, receipt.verdict.err()))
        }
    }
}

/// Preview admission without mutating live pool state or queuing effects.
pub(crate) fn preview_admission(
    store: &Store,
    candidate: &Arc<Entry>,
    fee: u64,
    cycles: u64,
    status: Status,
    config: &TxPoolConfig,
) -> Result<Option<Reject>, Error> {
    let before = store.point(&candidate.hash()).1;
    let verified = verification_fixture(store, candidate, fee, cycles, status);
    let (_, reject) = commit_verified(
        store,
        candidate,
        before,
        &verified,
        config,
        Admission::Preview,
    )?;
    Ok(reject)
}

/// Seed accepted ownership through the real admission and commit paths.
pub(crate) fn accept(
    store: &Store,
    transaction: TransactionView,
    fee: u64,
    cycles: u64,
    status: Status,
) -> Byte32 {
    let candidate = entry(store, transaction, Source::Local);
    let (_, reject) = commit_admission(store, &candidate, fee, cycles, status, &config()).unwrap();
    assert!(reject.is_none(), "fixture admission rejected: {reject:?}");
    candidate.hash()
}

/// Seed an accepted transaction stamped with the current wall-clock timestamp
/// in one single commit so maintenance expiry tasks treat it as live.
pub(crate) fn accept_live(
    store: &Store,
    transaction: TransactionView,
    fee: u64,
    cycles: u64,
    status: Status,
) -> Byte32 {
    accept_spec(
        store,
        transaction,
        AcceptSpec::new(fee, cycles).status(status).live(),
    )
}

/// Accept a fixture transaction in one commit whose proposal status follows the
/// live `ProposalView` (no forced status override).
pub(crate) fn accept_unforced(
    store: &Store,
    transaction: TransactionView,
    fee: u64,
    cycles: u64,
) -> Byte32 {
    accept_spec(store, transaction, AcceptSpec::new(fee, cycles).unforced())
}

pub(crate) fn commit_wake_sync(
    store: &Store,
    cursor: &mut Option<OutPointKey>,
) -> Result<bool, Error> {
    use ckb_types::core::cell::{CellProvider, CellStatus};
    waiting::commit_wake(store, cursor, |snapshot, point| {
        matches!(snapshot.cell(point, false), CellStatus::Live(_))
    })
}

impl Store {
    pub(crate) fn accept_pending(&self, tx: TransactionView) -> Byte32 {
        accept(self, tx, 1, 1, Status::Pending)
    }

    pub(crate) fn accept_proposed(&self, tx: TransactionView) -> Byte32 {
        accept(self, tx, 1, 1, Status::Proposed)
    }

    pub(crate) fn accept_fee(&self, tx: TransactionView, fee: u64, status: Status) -> Byte32 {
        accept(self, tx, fee, 1, status)
    }

    pub(crate) fn accept_status(&self, tx: TransactionView, status: Status) -> Byte32 {
        accept(self, tx, 1, 1, status)
    }
}
