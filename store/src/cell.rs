use crate::{ChainStore, StoreTransaction};
use ckb_error::Error;
use ckb_types::{
    bytes::Bytes,
    core::{BlockView, TransactionInfo},
    packed,
    prelude::*,
};
use std::collections::HashMap;

#[inline]
fn cell_key(tx_hash: &packed::Byte32, index: usize) -> [u8; 36] {
    let mut key = [0u8; 36];
    key[..32].copy_from_slice(tx_hash.as_slice());
    key[32..].copy_from_slice(&(index as u32).to_be_bytes());
    key
}

fn tx_order_by_hash(tx_hashes: &[packed::Byte32], tx_count: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..tx_count).collect();
    // Stable sorting preserves the final origin for repeated hashes while
    // writing outputs in database-key order.
    order.sort_by(|&left, &right| tx_hashes[left].cmp(&tx_hashes[right]));
    order
}

// Attaching an output and restoring it after a detach must write the same
// origin, payload and data hash for its out point.
fn live_cell(
    tx_hash: &packed::Byte32,
    index: usize,
    (output, data): (packed::CellOutput, Bytes),
    origin: &TransactionInfo,
) -> ([u8; 36], packed::CellEntry, Option<packed::CellDataEntry>) {
    let key = cell_key(tx_hash, index);
    let cell = packed::CellEntry::new_builder()
        .output(output)
        .block_hash(origin.block_hash.clone())
        .block_number(origin.block_number)
        .block_epoch(origin.block_epoch)
        .index(origin.index)
        .data_size(data.len() as u64)
        .build();
    let data = (!data.is_empty()).then(|| {
        let hash = packed::CellOutput::calc_data_hash(&data);
        packed::CellDataEntry::new_builder()
            .output_data(data)
            .output_data_hash(hash)
            .build()
    });
    (key, cell, data)
}

/// Apply the effects of this block on the live cell set.
pub fn attach_block_cell(txn: &StoreTransaction, block: &BlockView) -> Result<(), Error> {
    let block_data = block.data();
    let tx_readers = block_data.as_reader().transactions();
    let tx_hashes = block.tx_hashes();
    let tx_count = block.transactions_iter().len();
    let block_hash = block.hash();
    let block_number = block.number();
    let block_epoch = block.epoch();

    let new_cells = tx_order_by_hash(tx_hashes, tx_count)
        .into_iter()
        .flat_map(|tx_index| {
            let tx = block
                .transaction(tx_index)
                .expect("tx_index within transactions_iter bounds");
            let tx_hash = &tx_hashes[tx_index];
            let origin =
                TransactionInfo::new(block_number, block_epoch, block_hash.clone(), tx_index);
            tx.outputs()
                .into_iter()
                .zip(tx.outputs_data().into_iter().map(|data| data.raw_data()))
                .enumerate()
                .map(move |(index, output)| live_cell(tx_hash, index, output, &origin))
        });
    txn.insert_cell_keys(new_cells)?;

    // mark inputs dead
    // skip cellbase
    let mut deads = Vec::new();
    for tx in tx_readers.iter().take(tx_count).skip(1) {
        for input in tx.raw().inputs().iter() {
            deads.push(input.previous_output().to_cell_key_bytes());
        }
    }
    deads.sort_unstable();
    txn.delete_cell_keys(deads.into_iter())?;

    Ok(())
}

/// Undoes the effects of this block on the live cell set.
pub fn detach_block_cell(txn: &StoreTransaction, block: &BlockView) -> Result<(), Error> {
    let block_data = block.data();
    let tx_readers = block_data.as_reader().transactions();
    let tx_hashes = block.tx_hashes();
    let tx_count = block.transactions_iter().len();
    let mut input_pts: HashMap<packed::Byte32, Vec<usize>> = HashMap::with_capacity(tx_count);

    for tx in tx_readers.iter().take(tx_count).skip(1) {
        for input in tx.raw().inputs().iter() {
            let prev = input.previous_output();
            let tx_hash = prev.tx_hash().to_entity();
            let index: usize = Into::<u32>::into(prev.index()) as usize;
            input_pts.entry(tx_hash).or_default().push(index);
        }
    }

    // Restore inputs in globally ascending database-key order for both
    // transaction reads and live-cell inserts.
    let mut sorted_inputs: Vec<_> = input_pts.into_iter().collect();
    sorted_inputs.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    let undo_deads = sorted_inputs
        .into_iter()
        .filter_map(|(tx_hash, mut indexes)| {
            let (tx, origin) = txn.get_transaction_with_info(&tx_hash)?;
            indexes.sort_unstable();
            Some(indexes.into_iter().filter_map(move |index| {
                let output = tx.output_with_data(index)?;
                Some(live_cell(&tx_hash, index, output, &origin))
            }))
        })
        .flatten();
    txn.insert_cell_keys(undo_deads)?;

    // Undo live cells created by this block in database-key order.
    let undo_cells = tx_order_by_hash(tx_hashes, tx_count)
        .into_iter()
        .flat_map(|tx_index| {
            let tx_hash = &tx_hashes[tx_index];
            let outputs_len = tx_readers.get_unchecked(tx_index).raw().outputs().len();
            (0..outputs_len).map(move |index| cell_key(tx_hash, index))
        });
    txn.delete_cell_keys(undo_cells)?;

    Ok(())
}
