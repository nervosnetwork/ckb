use crate::constants::ResidencyLimits;
use ckb_app_config::TxPoolConfig;
use ckb_error::{AnyError, OtherError};
use ckb_snapshot::Snapshot;
use ckb_types::{
    bytes::Bytes,
    core::{DepType, TransactionView},
    packed::{Byte32, OutPoint, TransactionVec, TransactionVecReader},
    prelude::*,
};
use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::{BufWriter, Read as _, Write as _},
    path::{Path, PathBuf},
};

pub(crate) const VERSION: u32 = 2;
const LEGACY_VERSION: u32 = 1;
const MAGIC: &[u8; 8] = b"CKBTPV2\0";
/// Fixed container-overhead allowance (1 MiB) added to the persistence read bound
/// so small pools can still load v2 framing and vector headers.
const PERSISTENCE_READ_ALLOWANCE: usize = 1024 * 1024;
/// Multiplier covering both accepted and recovery partitions plus Molecule framing
/// overhead when deriving the maximum persisted file size from residency ceilings.
const PERSISTENCE_READ_FACTOR: usize = 2;

#[derive(Clone, Debug, Default)]
pub(crate) struct PersistenceSnapshot {
    /// Accepted replay prefix produced by `Selection::replay_transactions`.
    /// Preserve that order: raw bodies cannot reconstruct expanded cell-dep constraints.
    pub(crate) accepted: Vec<TransactionView>,
    pub(crate) recovery: Vec<TransactionView>,
    /// Legacy v1 files store one unordered transaction vector in `accepted`,
    /// which still requires dependency sorting (including `DepGroup` expansion).
    is_legacy_v1: bool,
}

impl PersistenceSnapshot {
    pub(crate) fn new(accepted: Vec<TransactionView>, recovery: Vec<TransactionView>) -> Self {
        Self {
            accepted,
            recovery,
            is_legacy_v1: false,
        }
    }

    fn from_legacy_v1(accepted: Vec<TransactionView>) -> Self {
        Self {
            accepted,
            recovery: Vec::new(),
            is_legacy_v1: true,
        }
    }
}

/// Accepted-first replay input whose recovery partition has been ordered and
/// deduplicated. Default represents no persisted input; replay consumes it once.
#[derive(Default)]
pub(crate) struct PreparedReplay(Vec<TransactionView>);

impl IntoIterator for PreparedReplay {
    type Item = TransactionView;
    type IntoIter = std::vec::IntoIter<TransactionView>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl PersistenceSnapshot {
    /// Startup validates every persisted payload again. Accepted ownership
    /// wins a defensive full-hash duplicate. Recovery includes mid-reorg work
    /// and retained replacement history; neither bypasses admission on restart.
    /// Finish fallible input preparation before starting pool workers. A failed
    /// recovery attempt can then be discarded without faulting a live pool.
    #[cfg(test)]
    pub(crate) fn prepare_replay(self) -> Result<PreparedReplay, AnyError> {
        self.prepare_replay_with_cell_data(|_| None)
    }

    /// Prepare startup replay using live chain `snapshot` cells (in addition to
    /// the persisted accepted/recovery partitions) to expand `DepType::DepGroup`
    /// member dependencies before topologically ordering the recovery partition.
    pub(crate) fn prepare_replay_with_snapshot(
        self,
        snapshot: &Snapshot,
    ) -> Result<PreparedReplay, AnyError> {
        self.prepare_replay_with_cell_data(|point| {
            crate::dependency_sort::snapshot_live_cell_data(snapshot, point)
        })
    }

    pub(crate) fn prepare_replay_with_cell_data(
        mut self,
        external_cell_data: impl Fn(&OutPoint) -> Option<Bytes>,
    ) -> Result<PreparedReplay, AnyError> {
        if self.is_legacy_v1 {
            crate::dependency_sort::sort_by_dependencies_with_cell_data(
                &mut self.accepted,
                |tx| tx,
                &external_cell_data,
            )?;
        }
        if self.recovery.is_empty() {
            return Ok(PreparedReplay(self.accepted));
        }
        let mut seen = self
            .accepted
            .iter()
            .map(TransactionView::hash)
            .collect::<HashSet<_>>();
        self.recovery.retain(|tx| seen.insert(tx.hash()));

        if self.recovery.len() > 1 {
            let dep_group_type = DepType::DepGroup.into();
            let has_dep_group = self.recovery.iter().any(|tx| {
                tx.cell_deps_iter()
                    .any(|dep| dep.dep_type() == dep_group_type)
            });
            let accepted_producers: HashMap<Byte32, usize> = if has_dep_group {
                self.accepted
                    .iter()
                    .enumerate()
                    .filter(|(_, tx)| !tx.outputs().is_empty())
                    .map(|(idx, tx)| (tx.hash(), idx))
                    .collect()
            } else {
                HashMap::new()
            };
            let accepted = &self.accepted;
            crate::dependency_sort::sort_by_dependencies_with_cell_data(
                &mut self.recovery,
                |tx| tx,
                |point| {
                    let output: u32 = point.index().unpack();
                    accepted_producers
                        .get(&point.tx_hash())
                        .and_then(|&idx| accepted.get(idx))
                        .and_then(|tx| tx.outputs_data().get(output as usize))
                        .map(|bytes| bytes.raw_data())
                        .or_else(|| external_cell_data(point))
                },
            )?;
        }
        self.accepted.extend(self.recovery);
        Ok(PreparedReplay(self.accepted))
    }
}

fn versioned_path(base: &Path, version: u32) -> PathBuf {
    let mut path = base.to_path_buf();
    path.set_extension(format!("v{version}"));
    path
}

fn temp_path(path: &Path, version: u32) -> PathBuf {
    path.with_extension(format!("v{version}.tmp"))
}

fn broken(path: &Path, detail: impl std::fmt::Display) -> AnyError {
    OtherError::new(format!(
        "The tx-pool persisted data file [{path:?}] is broken, cause: {detail}"
    ))
    .into()
}

fn read_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, AnyError> {
    let file = OpenOptions::new().read(true).open(path).map_err(|err| {
        OtherError::new(format!(
            "Failed to open the tx-pool persisted data file [{path:?}], cause: {err}"
        ))
    })?;
    let length = file
        .metadata()
        .map_err(|err| {
            OtherError::new(format!(
                "Failed to stat the tx-pool persisted data file [{path:?}], cause: {err}"
            ))
        })?
        .len();
    let max_bytes_u64 = u64::try_from(max_bytes).map_err(|_| {
        broken(
            path,
            "configured read bound does not fit the file-size domain",
        )
    })?;
    if length > max_bytes_u64 {
        return Err(broken(
            path,
            format!("file size {length} exceeds bound {max_bytes}"),
        ));
    }
    let length = usize::try_from(length)
        .map_err(|_| broken(path, "file length does not fit this platform"))?;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(length)
        .map_err(|err| broken(path, format!("cannot reserve persisted payload: {err}")))?;
    let read_limit = max_bytes_u64.checked_add(1).ok_or_else(|| {
        broken(
            path,
            "configured read bound cannot carry an overflow sentinel",
        )
    })?;
    file.take(read_limit)
        .read_to_end(&mut buffer)
        .map_err(|err| {
            OtherError::new(format!(
                "Failed to read the tx-pool persisted data file [{path:?}], cause: {err}"
            ))
        })?;
    if buffer.len() > max_bytes {
        return Err(broken(
            path,
            format!("file grew beyond bound {max_bytes} while being read"),
        ));
    }
    Ok(buffer)
}

fn persistence_read_bound(config: &TxPoolConfig) -> Result<usize, AnyError> {
    let residency = ResidencyLimits::from_pool_size(config.max_tx_pool_size)
        .ok_or_else(|| OtherError::new("tx-pool residency bound overflow"))?;
    config
        .max_tx_pool_size
        .checked_add(residency.pipeline)
        .and_then(|bytes| bytes.checked_mul(PERSISTENCE_READ_FACTOR))
        .and_then(|bytes| bytes.checked_add(PERSISTENCE_READ_ALLOWANCE))
        .ok_or_else(|| OtherError::new("tx-pool persistence read bound overflow").into())
}

fn decode_transactions(path: &Path, bytes: &[u8]) -> Result<Vec<TransactionView>, AnyError> {
    Ok(TransactionVecReader::from_slice(bytes)
        .map_err(|err| broken(path, err))?
        .to_entity()
        .into_iter()
        .map(|tx| tx.into_view())
        .collect())
}

fn decode_v2(path: &Path, bytes: &[u8]) -> Result<PersistenceSnapshot, AnyError> {
    let (magic, bytes) = bytes
        .split_first_chunk::<8>()
        .ok_or_else(|| broken(path, "invalid v2 header"))?;
    if magic != MAGIC {
        return Err(broken(path, "invalid v2 header"));
    }
    let (accepted_len, bytes) = bytes
        .split_first_chunk::<8>()
        .ok_or_else(|| broken(path, "missing accepted length"))?;
    let accepted_len = usize::try_from(u64::from_le_bytes(*accepted_len))
        .map_err(|_| broken(path, "accepted vector length does not fit this platform"))?;
    let (accepted, recovery) = bytes
        .split_at_checked(accepted_len)
        .ok_or_else(|| broken(path, "declared accepted section exceeds file length"))?;
    let accepted = decode_transactions(path, accepted)?;
    let recovery = decode_transactions(path, recovery)?;
    Ok(PersistenceSnapshot::new(accepted, recovery))
}

pub(crate) fn write_snapshot(base: &Path, snapshot: PersistenceSnapshot) -> Result<(), AnyError> {
    let accepted = TransactionVec::new_builder()
        .extend(snapshot.accepted.iter().map(|tx| tx.data()))
        .build();
    let recovery = TransactionVec::new_builder()
        .extend(snapshot.recovery.iter().map(|tx| tx.data()))
        .build();
    let accepted_len = u64::try_from(accepted.as_slice().len())
        .map_err(|_| OtherError::new("accepted persistence vector is too large".to_owned()))?;

    let path = versioned_path(base, VERSION);
    let tmp = temp_path(&path, VERSION);
    let write_result = (|| -> Result<(), AnyError> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|err| {
                OtherError::new(format!(
                    "Failed to open temp file [{tmp:?}] for tx-pool persistence, cause: {err}"
                ))
            })?;
        let mut file = BufWriter::new(file);
        file.write_all(MAGIC)?;
        file.write_all(&accepted_len.to_le_bytes())?;
        file.write_all(accepted.as_slice())?;
        file.write_all(recovery.as_slice())?;
        file.flush()?;
        file.get_ref().sync_all().map_err(|err| {
            OtherError::new(format!("Failed to sync temp file [{tmp:?}], cause: {err}"))
        })?;
        drop(file);
        std::fs::rename(&tmp, &path).map_err(|err| {
            OtherError::new(format!(
                "Failed to rename temp file [{tmp:?}] to [{path:?}], cause: {err}"
            ))
        })?;
        // The committed v2 snapshot supersedes migration input. Leaving v1
        // behind would resurrect it if an operator later clears only v2.
        let legacy = versioned_path(base, LEGACY_VERSION);
        if let Err(error) = std::fs::remove_file(&legacy)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(OtherError::new(format!(
                "Failed to remove migrated tx-pool file [{legacy:?}]: {error}"
            ))
            .into());
        }
        // Persist the rename and migration cleanup in their shared directory.
        #[cfg(unix)]
        {
            let directory = path
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            std::fs::File::open(directory)
                .and_then(|dir| dir.sync_all())
                .map_err(|err| {
                    OtherError::new(format!(
                        "Failed to sync tx-pool directory [{directory:?}]: {err}"
                    ))
                })?;
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
}

pub(crate) fn load_persistence_snapshot(
    config: &TxPoolConfig,
) -> Result<PersistenceSnapshot, AnyError> {
    let v2 = versioned_path(&config.persisted_data, VERSION);
    let v1 = versioned_path(&config.persisted_data, LEGACY_VERSION);
    let max_bytes = persistence_read_bound(config)?;
    let v2_tmp = temp_path(&v2, VERSION);
    let v1_tmp = temp_path(&v1, LEGACY_VERSION);
    let _ = std::fs::remove_file(v2_tmp);
    let _ = std::fs::remove_file(v1_tmp);
    if v2.exists() {
        return decode_v2(&v2, &read_bounded(&v2, max_bytes)?);
    }
    if v1.exists() {
        let accepted = decode_transactions(&v1, &read_bounded(&v1, max_bytes)?)?;
        return Ok(PersistenceSnapshot::from_legacy_v1(accepted));
    }
    Ok(PersistenceSnapshot::default())
}

#[cfg(test)]
#[path = "tests/persisted.rs"]
mod tests;
