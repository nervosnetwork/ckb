use crate::error::Error;

use ckb_db_schema::{COLUMN_BLOCK_BODY, Col};
use ckb_store::{ChainStore, Freezer, StoreCache};
use rocksdb::{
    ColumnFamilyDescriptor, DBIterator, DBPinnableSlice, IteratorMode,
    SecondaryDB as SecondaryRocksDB, SecondaryOpenDescriptor, SliceTransform, ops::OpenCF,
    prelude::*,
};
use std::path::Path;
use std::sync::Arc;

/// Open DB as secondary instance with specified column families
//
// When opening DB in secondary mode, you can specify only a subset of column
// families in the database that should be opened. However, you always need
// to specify default column family. The default column family name is
// 'default' and it's stored in ROCKSDB_NAMESPACE::kDefaultColumnFamilyName
//
// Column families created by the primary after the secondary instance starts
// are currently ignored by the secondary instance.  Column families opened
// by secondary and dropped by the primary will be dropped by secondary as
// well (on next invocation of TryCatchUpWithPrimary()). However the user
// of the secondary instance can still access the data of such dropped column
// family as long as they do not destroy the corresponding column family
// handle.
//
// The options argument specifies the options to open the secondary instance.
// Options.max_open_files should be set to -1.
// The name argument specifies the name of the primary db that you have used
// to open the primary instance.
// The secondary_path argument points to a directory where the secondary
// instance stores its info log.
// The column_families argument specifies a list of column families to open.
// If default column family is not specified or if any specified column
// families does not exist, the function returns non-OK status.

// Notice: rust-rocksdb `OpenRaw` handle 'default' column automatically
#[derive(Clone)]
pub struct SecondaryDB {
    inner: Arc<SecondaryRocksDB>,
}

impl SecondaryDB {
    /// Open a SecondaryDB
    pub fn open_cf<P, I, N>(opts: &Options, path: P, cf_names: I, secondary_path: String) -> Self
    where
        P: AsRef<Path>,
        I: IntoIterator<Item = N>,
        N: Into<String>,
    {
        let cf_descriptors: Vec<_> = cf_names
            .into_iter()
            .map(|name| {
                let name = name.into();
                let mut cf_opts = Options::default();
                if name == COLUMN_BLOCK_BODY {
                    cf_opts.set_prefix_extractor(SliceTransform::create_fixed_prefix(40));
                }
                ColumnFamilyDescriptor::new(name, cf_opts)
            })
            .collect();

        let descriptor = SecondaryOpenDescriptor::new(secondary_path);
        let inner = SecondaryRocksDB::open_cf_descriptors_with_descriptor(
            opts,
            path,
            cf_descriptors,
            descriptor,
        )
        .expect("Failed to open SecondaryDB");
        SecondaryDB {
            inner: Arc::new(inner),
        }
    }

    /// Return the value associated with a key using RocksDB's PinnableSlice from the given column
    /// so as to avoid unnecessary memory copy.
    pub fn get_pinned(&self, col: Col, key: &[u8]) -> Result<Option<DBPinnableSlice<'_>>, Error> {
        let cf = self
            .inner
            .cf_handle(col)
            .ok_or_else(|| Error::DB(format!("column {col} not found")))?;
        self.inner.get_pinned_cf(cf, key).map_err(Into::into)
    }

    /// Make the secondary instance catch up with the primary by tailing and
    /// replaying the MANIFEST and WAL of the primary.
    // Column families created by the primary after the secondary instance starts
    // will be ignored unless the secondary instance closes and restarts with the
    // newly created column families.
    // Column families that exist before secondary instance starts and dropped by
    // the primary afterwards will be marked as dropped. However, as long as the
    // secondary instance does not delete the corresponding column family
    // handles, the data of the column family is still accessible to the
    // secondary.
    pub fn try_catch_up_with_primary(&self) -> Result<(), Error> {
        self.inner.try_catch_up_with_primary().map_err(Into::into)
    }

    /// This is used when you want to iterate over a specific ColumnFamily
    fn iter(&self, col: Col, mode: IteratorMode) -> Result<DBIterator<'_>, Error> {
        let opts = ReadOptions::default();
        let cf = self
            .inner
            .cf_handle(col)
            .ok_or_else(|| Error::DB(format!("column {col} not found")))?;
        self.inner
            .iterator_cf_opt(cf, mode, &opts)
            .map_err(Into::into)
    }
}

impl ChainStore for SecondaryDB {
    fn cache(&self) -> Option<&StoreCache> {
        None
    }

    fn freezer(&self) -> Option<&Freezer> {
        None
    }

    fn get(&self, col: Col, key: &[u8]) -> Option<DBPinnableSlice<'_>> {
        self.get_pinned(col, key)
            .expect("db operation should be ok")
    }

    fn get_iter(&self, col: Col, mode: IteratorMode) -> DBIterator<'_> {
        self.iter(col, mode).expect("db operation should be ok")
    }
}

#[test]
fn secondary_reads_flushed_transactions_by_block_prefix() {
    use ckb_db::{RocksDB, Schema};
    use ckb_db_schema::{COLUMN_HASH_INDEX, block_key};
    use ckb_store::ChainDB;
    use ckb_types::{
        core::{BlockBuilder, TransactionBuilder},
        packed::Byte32,
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("primary");
    let primary = ChainDB::new(RocksDB::open_in(&path, Schema::V1), Default::default());
    // Only byte 40 distinguishes the two prefixes.
    let blocks = [0u8, 2].map(|i| {
        let mut hash = [0; 32];
        hash[31] = i;
        let txs = [i, i + 1].map(|v| TransactionBuilder::default().version(u32::from(v)).build());
        BlockBuilder::default()
            .transactions(txs)
            .build()
            .fake_hash(Byte32::new(hash))
    });
    let txn = primary.begin_transaction();
    for block in &blocks {
        txn.insert_block(block).unwrap();
    }
    txn.commit().unwrap();
    drop(txn);
    primary
        .compact_range(COLUMN_BLOCK_BODY, None, None)
        .unwrap();
    let db = primary.db().inner();
    let body = db.cf_handle(COLUMN_BLOCK_BODY).unwrap();
    let bytes = db
        .property_int_value_cf(body, "rocksdb.total-sst-files-size")
        .unwrap();
    assert!(bytes.is_some_and(|n| n > 0));

    let secondary = SecondaryDB::open_cf(
        &crate::indexer_secondary_options(),
        &path,
        [COLUMN_HASH_INDEX, COLUMN_BLOCK_BODY],
        dir.path().join("secondary").to_string_lossy().into_owned(),
    );
    let cf = secondary.inner.cf_handle(COLUMN_BLOCK_BODY).unwrap();
    for block in blocks {
        // ChainStore also bounds its scan in Rust. Verify RocksDB's own prefix boundary.
        let prefix = block_key(block.number(), &block.hash());
        let rows = secondary.inner.prefix_iterator_cf(cf, &prefix).unwrap();
        assert_eq!(rows.count(), 2);
        assert_eq!(
            secondary.get_block_body(&block.hash()),
            block.transactions()
        );
    }
}
