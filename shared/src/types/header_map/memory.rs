use crate::types::HeaderIndexView;
use ckb_types::{
    U256,
    core::{BlockNumber, EpochNumberWithFraction},
    packed::Byte32,
};
use ckb_util::{LinkedHashMap, RwLock, shrink_to_fit};
use std::default;

const SHRINK_THRESHOLD: usize = 300;

#[derive(Clone, Debug, PartialEq, Eq)]
struct HeaderIndexViewInner {
    number: BlockNumber,
    epoch: EpochNumberWithFraction,
    timestamp: u64,
    parent_hash: Byte32,
    total_difficulty: U256,
    skip_hash: Option<Byte32>,
}

impl From<(Byte32, HeaderIndexViewInner)> for HeaderIndexView {
    fn from((hash, inner): (Byte32, HeaderIndexViewInner)) -> Self {
        let HeaderIndexViewInner {
            number,
            epoch,
            timestamp,
            parent_hash,
            total_difficulty,
            skip_hash,
        } = inner;
        Self {
            hash,
            number,
            epoch,
            timestamp,
            parent_hash,
            total_difficulty,
            skip_hash,
        }
    }
}

impl From<HeaderIndexView> for (Byte32, HeaderIndexViewInner) {
    fn from(view: HeaderIndexView) -> Self {
        let HeaderIndexView {
            hash,
            number,
            epoch,
            timestamp,
            parent_hash,
            total_difficulty,
            skip_hash,
        } = view;
        (
            hash,
            HeaderIndexViewInner {
                number,
                epoch,
                timestamp,
                parent_hash,
                total_difficulty,
                skip_hash,
            },
        )
    }
}

pub(crate) struct MemoryMap(RwLock<LinkedHashMap<Byte32, HeaderIndexViewInner>>);

impl default::Default for MemoryMap {
    fn default() -> Self {
        Self(RwLock::new(default::Default::default()))
    }
}

impl MemoryMap {
    #[cfg(feature = "stats")]
    pub(crate) fn len(&self) -> usize {
        self.0.read().len()
    }

    /// Keep memory stable while checking the backend on a miss.
    pub(super) fn on_miss<T>(&self, key: &Byte32, lookup: impl FnOnce() -> T) -> Option<T> {
        let entries = self.0.read();
        (!entries.contains_key(key)).then(lookup)
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, key: &Byte32) -> bool {
        self.0.read().contains_key(key)
    }

    #[cfg(test)]
    pub(super) fn can_write(&self) -> bool {
        self.0.try_write().is_some()
    }

    pub(crate) fn get_refresh(&self, key: &Byte32) -> Option<HeaderIndexView> {
        let mut guard = self.0.write();
        guard
            .get_refresh(key)
            .cloned()
            .map(|inner| (key.clone(), inner).into())
    }

    pub(crate) fn insert(&self, header: HeaderIndexView) -> Option<()> {
        let mut guard = self.0.write();
        let (key, value) = header.into();
        let ret = guard.insert(key, value);
        if ret.is_none()
            && let Some(metrics) = ckb_metrics::handle()
        {
            metrics.ckb_header_map_memory_count.inc();
        }
        ret.map(|_| ())
    }

    pub(crate) fn remove(&self, key: &Byte32, shrink_to_fit: bool) -> Option<HeaderIndexView> {
        let mut guard = self.0.write();
        let ret = guard.remove(key);

        if shrink_to_fit {
            shrink_to_fit!(guard, SHRINK_THRESHOLD);
        }
        ret.map(|inner| {
            if let Some(metrics) = ckb_metrics::handle() {
                metrics.ckb_header_map_memory_count.dec();
            }

            (key.clone(), inner).into()
        })
    }

    pub(crate) fn front_n(&self, size_limit: usize) -> Option<Vec<HeaderIndexView>> {
        let guard = self.0.read();
        let size = guard.len();
        if size > size_limit {
            let num = size - size_limit;
            Some(
                guard
                    .iter()
                    .take(num)
                    .map(|(key, value)| (key.clone(), value.clone()).into())
                    .collect(),
            )
        } else {
            None
        }
    }

    /// Returns the entries of `values` that are still in memory with the same content.
    pub(crate) fn filter_unchanged(&self, values: &[HeaderIndexView]) -> Vec<HeaderIndexView> {
        let guard = self.0.read();
        values
            .iter()
            .filter(|value| {
                let (key, inner) = (*value).clone().into();
                guard.get(&key) == Some(&inner)
            })
            .cloned()
            .collect()
    }

    /// Removes the entries that are still equal to `values`. Returns the hashes of the entries
    /// that were removed or replaced since `values` was taken, these are kept as is.
    pub(crate) fn remove_batch_if_unchanged(
        &self,
        values: &[HeaderIndexView],
        shrink_to_fit: bool,
    ) -> Vec<Byte32> {
        let mut guard = self.0.write();
        let mut keys_count = 0;
        let mut changed = Vec::new();
        for value in values {
            let (key, inner) = value.clone().into();
            if guard.get(&key) == Some(&inner) {
                guard.remove(&key);
                keys_count += 1;
            } else {
                changed.push(key);
            }
        }

        if let Some(metrics) = ckb_metrics::handle() {
            metrics.ckb_header_map_memory_count.sub(keys_count)
        }

        if shrink_to_fit {
            shrink_to_fit!(guard, SHRINK_THRESHOLD);
        }
        changed
    }
}
