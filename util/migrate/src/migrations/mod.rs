mod add_block_extension_cf;
mod add_block_filter;
mod add_block_filter_hash;
mod add_chain_root_mmr;
mod add_extra_data_hash;
mod add_number_hash_mapping;
mod cell;
mod rebuild_epoch_index;
mod set_2019_block_cycle_zero;
mod table_to_struct;

pub use add_block_extension_cf::AddBlockExtensionColumnFamily;
pub use add_block_filter::AddBlockFilterColumnFamily;
pub use add_block_filter_hash::AddBlockFilterHash;
pub use add_chain_root_mmr::AddChainRootMMR;
pub use add_extra_data_hash::AddExtraDataHash;
pub use add_number_hash_mapping::AddNumberHashMapping;
pub use cell::CellMigration;
pub use rebuild_epoch_index::RebuildEpochIndex;
pub use set_2019_block_cycle_zero::BlockExt2019ToZero;
pub use table_to_struct::ChangeMoleculeTableToStruct;

use ckb_db::Result;
use ckb_db_schema::{COLUMN_META, META_TIP_HEADER_KEY};
use ckb_error::InternalErrorKind;
use ckb_store::{ChainDB, ChainStore};
use ckb_types::{core::HeaderView, packed::Byte32};

fn canonical_tip(store: &ChainDB) -> Result<Option<HeaderView>> {
    let tip = store.get_tip_header();
    if tip.is_none() && store.get(COLUMN_META, META_TIP_HEADER_KEY).is_some() {
        return Err(InternalErrorKind::DataCorrupted
            .other("missing canonical tip header")
            .into());
    }
    Ok(tip)
}

// Each block's epoch key is the hash of the last block in its previous epoch.
fn previous_epoch_tail(store: &ChainDB, block: &Byte32) -> Result<Byte32> {
    store.get_block_epoch_index(block).ok_or_else(|| {
        InternalErrorKind::DataCorrupted
            .other(format!("missing epoch index for block {block}"))
            .into()
    })
}
