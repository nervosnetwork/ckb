use super::{Batch, IteratorDirection, IteratorItem, Store};
use ckb_indexer_sync::Error;
use rocksdb::{DB, Direction, IteratorMode, WriteBatch, prelude::*};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct RocksdbStore {
    db: Arc<DB>,
}

impl Store for RocksdbStore {
    type Batch = RocksdbBatch;
    type Opts = Options;

    fn new<P>(opts: &Options, path: P) -> Self
    where
        P: AsRef<Path>,
    {
        let db = Arc::new(DB::open(opts, path.as_ref()).expect("Failed to open rocksdb"));
        Self { db }
    }

    fn default_options() -> Self::Opts {
        let mut opts = Options::default();
        opts.create_if_missing(true);
        opts
    }

    fn get<K: AsRef<[u8]>>(&self, key: K) -> Result<Option<Vec<u8>>, Error> {
        self.db
            .get(key.as_ref())
            .map(|v| v.map(|vi| vi.to_vec()))
            .map_err(Into::into)
    }

    fn exists<K: AsRef<[u8]>>(&self, key: K) -> Result<bool, Error> {
        self.db
            .get(key.as_ref())
            .map(|v| v.is_some())
            .map_err(Into::into)
    }

    fn iter<K: AsRef<[u8]>>(
        &self,
        from_key: K,
        mode: IteratorDirection,
    ) -> Result<Box<dyn Iterator<Item = IteratorItem> + '_>, Error> {
        let mode = IteratorMode::From(
            from_key.as_ref(),
            match mode {
                IteratorDirection::Forward => Direction::Forward,
                IteratorDirection::Reverse => Direction::Reverse,
            },
        );
        Ok(Box::new(self.db.iterator(mode)) as Box<_>)
    }

    fn batch(&self) -> Result<Self::Batch, Error> {
        Ok(Self::Batch {
            db: Arc::clone(&self.db),
            wb: WriteBatch::default(),
        })
    }
}

pub(crate) struct RocksdbBatch {
    db: Arc<DB>,
    wb: WriteBatch,
}

impl Batch for RocksdbBatch {
    fn put<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, key: K, value: V) -> Result<(), Error> {
        self.wb.put(key, value)?;
        Ok(())
    }

    fn delete<K: AsRef<[u8]>>(&mut self, key: K) -> Result<(), Error> {
        self.wb.delete(key.as_ref())?;
        Ok(())
    }

    fn commit(self) -> Result<(), Error> {
        self.db.write(&self.wb)?;
        Ok(())
    }
}

impl RocksdbStore {
    pub fn inner(&self) -> &DB {
        &self.db
    }
}

#[cfg(test)]
mod tests;
