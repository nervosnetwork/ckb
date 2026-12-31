use crate::{
    borrow::ToOwned,
    packed::{self, Bytes, CellOutput},
    prelude::*,
};

#[cfg(test)]
fn append_extra_field(entity: &[u8], field_count: usize, extra_field: &[u8]) -> Vec<u8> {
    let old_total_size = molecule::unpack_number(entity) as usize;
    let new_offset_size = molecule::NUMBER_SIZE;
    let new_total_size = old_total_size + new_offset_size + extra_field.len();
    let extra_field_start = old_total_size + new_offset_size;

    let mut data = Vec::with_capacity(new_total_size);
    data.extend_from_slice(&molecule::pack_number(new_total_size as molecule::Number));

    for index in 0..field_count {
        let offset_index = molecule::NUMBER_SIZE * (index + 1);
        let offset = molecule::unpack_number(&entity[offset_index..]) as usize;
        data.extend_from_slice(&molecule::pack_number(
            (offset + new_offset_size) as molecule::Number,
        ));
    }
    data.extend_from_slice(&molecule::pack_number(
        extra_field_start as molecule::Number,
    ));
    data.extend_from_slice(&entity[molecule::NUMBER_SIZE * (field_count + 1)..]);
    data.extend_from_slice(extra_field);
    data
}

#[cfg(test)]
fn append_malformed_bytes_extra_field(entity: &[u8], field_count: usize) -> Vec<u8> {
    append_extra_field(entity, field_count, &[2, 0, 0, 0, 0])
}

fn create_transaction(
    outputs: &[&packed::CellOutput],
    outputs_data: &[&[u8]],
    cell_deps: &[&packed::CellDep],
) -> packed::Transaction {
    let outputs_iter: Vec<CellOutput> = outputs.iter().map(|d| d.to_owned().to_owned()).collect();
    let outputs_data_iter: Vec<Bytes> = outputs_data
        .iter()
        .map(|d| Into::<Bytes>::into(d.to_owned()))
        .collect();
    let cell_deps_iter: Vec<packed::CellDep> =
        cell_deps.iter().map(|d| d.to_owned().to_owned()).collect();
    let raw = packed::RawTransaction::new_builder()
        .outputs(outputs_iter)
        .outputs_data(outputs_data_iter)
        .cell_deps(cell_deps_iter)
        .build();
    packed::Transaction::new_builder().raw(raw).build()
}

fn test_check_data_via_transaction(
    expected: bool,
    outputs: &[&packed::CellOutput],
    outputs_data: &[&[u8]],
    cell_deps: &[&packed::CellDep],
) {
    let tx = create_transaction(outputs, outputs_data, cell_deps);
    assert_eq!(tx.as_reader().check_data(), expected);
}

#[test]
fn send_block_check_data_rejects_malformed_block_extension() {
    let block = packed::Block::default();
    let block_with_malformed_extension =
        append_malformed_bytes_extra_field(block.as_slice(), packed::Block::FIELD_COUNT);
    let send_block = packed::SendBlock::new_builder()
        .block(packed::Block::new_unchecked(
            block_with_malformed_extension.into(),
        ))
        .build();

    let reader = packed::SendBlockReader::from_compatible_slice(send_block.as_slice()).unwrap();
    assert!(!reader.check_data());
}

#[test]
fn compact_block_check_data_rejects_malformed_extension() {
    let compact_block = packed::CompactBlock::default();
    let compact_block_with_malformed_extension = append_malformed_bytes_extra_field(
        compact_block.as_slice(),
        packed::CompactBlock::FIELD_COUNT,
    );
    let reader =
        packed::CompactBlockReader::from_compatible_slice(&compact_block_with_malformed_extension)
            .unwrap();

    assert!(!reader.check_data());
}

#[test]
fn compact_block_check_data_checks_prefilled_transaction_data() {
    let output = packed::CellOutput::default();
    let invalid_tx = create_transaction(&[&output], &[], &[]);
    let prefilled = packed::IndexTransaction::new_builder()
        .index(0u32)
        .transaction(invalid_tx)
        .build();
    let compact_block = packed::CompactBlock::new_builder()
        .prefilled_transactions(vec![prefilled])
        .build();

    assert!(!compact_block.as_reader().check_data());
}

#[cfg(test)]
fn non_canonical_transaction_variants() -> Vec<(&'static str, packed::Transaction)> {
    let valid_script = packed::Script::new_builder().hash_type(0).build();
    let extra_script = packed::Script::new_unchecked(
        append_extra_field(valid_script.as_slice(), packed::Script::FIELD_COUNT, &[]).into(),
    );

    let canonical_output = packed::CellOutput::new_builder()
        .lock(valid_script.clone())
        .type_(
            packed::ScriptOpt::new_builder()
                .set(Some(valid_script.clone()))
                .build(),
        )
        .build();
    let canonical_tx = create_transaction(&[&canonical_output], &[&[]], &[]);

    let tx_with_extra_on_tx = packed::Transaction::new_unchecked(
        append_extra_field(
            canonical_tx.as_slice(),
            packed::Transaction::FIELD_COUNT,
            &[],
        )
        .into(),
    );

    let raw_with_extra = packed::RawTransaction::new_unchecked(
        append_extra_field(
            canonical_tx.raw().as_slice(),
            packed::RawTransaction::FIELD_COUNT,
            &[],
        )
        .into(),
    );
    let tx_with_extra_on_raw = packed::Transaction::new_builder()
        .raw(raw_with_extra)
        .build();

    let output_with_extra = packed::CellOutput::new_unchecked(
        append_extra_field(
            canonical_output.as_slice(),
            packed::CellOutput::FIELD_COUNT,
            &[],
        )
        .into(),
    );
    let tx_with_extra_on_output = create_transaction(&[&output_with_extra], &[&[]], &[]);

    let output_with_extra_lock = packed::CellOutput::new_builder()
        .lock(extra_script.clone())
        .build();
    let tx_with_extra_on_lock = create_transaction(&[&output_with_extra_lock], &[&[]], &[]);

    let output_with_extra_type = packed::CellOutput::new_builder()
        .lock(valid_script)
        .type_(
            packed::ScriptOpt::new_builder()
                .set(Some(extra_script))
                .build(),
        )
        .build();
    let tx_with_extra_on_type = create_transaction(&[&output_with_extra_type], &[&[]], &[]);

    vec![
        ("Transaction", tx_with_extra_on_tx),
        ("RawTransaction", tx_with_extra_on_raw),
        ("CellOutput", tx_with_extra_on_output),
        ("CellOutput.lock(Script)", tx_with_extra_on_lock),
        ("CellOutput.type_(ScriptOpt)", tx_with_extra_on_type),
    ]
}

#[test]
fn send_block_check_data_accepts_valid_v0_and_v1_blocks() {
    let valid_script = packed::Script::new_builder().hash_type(0).build();
    let valid_output = packed::CellOutput::new_builder()
        .lock(valid_script.clone())
        .type_(
            packed::ScriptOpt::new_builder()
                .set(Some(valid_script))
                .build(),
        )
        .build();
    let tx = create_transaction(&[&valid_output], &[&[]], &[]);

    let v0_block = packed::Block::new_builder()
        .transactions(vec![tx.clone()])
        .build();
    let v0_send_block = packed::SendBlock::new_builder().block(v0_block).build();
    let v0_reader =
        packed::SendBlockReader::from_compatible_slice(v0_send_block.as_slice()).unwrap();
    assert!(v0_reader.check_data());

    let v1_block = packed::BlockV1::new_builder()
        .transactions(vec![tx])
        .extension(packed::Bytes::default())
        .build()
        .as_v0();
    let v1_send_block = packed::SendBlock::new_builder().block(v1_block).build();
    let v1_reader =
        packed::SendBlockReader::from_compatible_slice(v1_send_block.as_slice()).unwrap();
    assert!(v1_reader.check_data());
}

#[test]
fn send_block_check_data_rejects_extra_fields_on_nested_tables() {
    // Extra field on SendBlock itself
    let send_block_extra = append_extra_field(
        packed::SendBlock::default().as_slice(),
        packed::SendBlock::FIELD_COUNT,
        &[],
    );
    let reader = packed::SendBlockReader::from_compatible_slice(&send_block_extra).unwrap();
    assert!(!reader.check_data());

    // Two extra fields on Block (exceeds BlockV1)
    let block_v1 = packed::BlockV1::default().as_v0();
    let block_two_extras =
        append_extra_field(block_v1.as_slice(), packed::BlockV1::FIELD_COUNT, &[]);
    let send_block_two_extras = packed::SendBlock::new_builder()
        .block(packed::Block::new_unchecked(block_two_extras.into()))
        .build();
    let reader =
        packed::SendBlockReader::from_compatible_slice(send_block_two_extras.as_slice()).unwrap();
    assert!(!reader.check_data());

    // Extra field on UncleBlock (both V0 and V1)
    let extra_uncle = packed::UncleBlock::new_unchecked(
        append_extra_field(
            packed::UncleBlock::default().as_slice(),
            packed::UncleBlock::FIELD_COUNT,
            &[],
        )
        .into(),
    );
    for block in [
        packed::Block::new_builder()
            .uncles(vec![extra_uncle.clone()])
            .build(),
        packed::BlockV1::new_builder()
            .uncles(vec![extra_uncle])
            .extension(packed::Bytes::default())
            .build()
            .as_v0(),
    ] {
        let send_block = packed::SendBlock::new_builder().block(block).build();
        let reader = packed::SendBlockReader::from_compatible_slice(send_block.as_slice()).unwrap();
        assert!(!reader.check_data(), "UncleBlock extra field must fail");
    }

    // Extra field on every nested transaction/script table (both V0 and V1)
    for (name, bad_tx) in non_canonical_transaction_variants() {
        assert!(
            !packed::TransactionReader::from_compatible_slice(bad_tx.as_slice())
                .unwrap()
                .check_data(),
            "TransactionReader::check_data must reject extra field on {name}"
        );

        for (label, block) in [
            (
                "V0",
                packed::Block::new_builder()
                    .transactions(vec![bad_tx.clone()])
                    .build(),
            ),
            (
                "V1",
                packed::BlockV1::new_builder()
                    .transactions(vec![bad_tx])
                    .extension(packed::Bytes::default())
                    .build()
                    .as_v0(),
            ),
        ] {
            let send_block = packed::SendBlock::new_builder().block(block).build();
            let reader =
                packed::SendBlockReader::from_compatible_slice(send_block.as_slice()).unwrap();
            assert!(
                !reader.check_data(),
                "SendBlock({label})::check_data must reject extra field on {name}"
            );
        }
    }
}

#[test]
fn compact_block_check_data_accepts_valid_v0_and_v1() {
    let valid_script = packed::Script::new_builder().hash_type(0).build();
    let valid_output = packed::CellOutput::new_builder()
        .lock(valid_script.clone())
        .type_(
            packed::ScriptOpt::new_builder()
                .set(Some(valid_script))
                .build(),
        )
        .build();
    let tx = create_transaction(&[&valid_output], &[&[]], &[]);
    let prefilled = packed::IndexTransaction::new_builder()
        .index(0u32)
        .transaction(tx)
        .build();

    let v0 = packed::CompactBlock::new_builder()
        .prefilled_transactions(vec![prefilled.clone()])
        .build();
    assert!(
        packed::CompactBlockReader::from_compatible_slice(v0.as_slice())
            .unwrap()
            .check_data()
    );

    let v1 = packed::CompactBlockV1::new_builder()
        .prefilled_transactions(vec![prefilled])
        .extension(packed::Bytes::default())
        .build()
        .as_v0();
    assert!(
        packed::CompactBlockReader::from_compatible_slice(v1.as_slice())
            .unwrap()
            .check_data()
    );
}

#[test]
fn compact_block_check_data_rejects_extra_fields_on_nested_tables() {
    // Two extra fields on CompactBlock (exceeds CompactBlockV1)
    let cb_v1 = packed::CompactBlockV1::default().as_v0();
    let cb_two_extras =
        append_extra_field(cb_v1.as_slice(), packed::CompactBlockV1::FIELD_COUNT, &[]);
    let reader = packed::CompactBlockReader::from_compatible_slice(&cb_two_extras).unwrap();
    assert!(!reader.check_data());

    // Extra field on IndexTransaction (both V0 and V1)
    let canonical_prefilled = packed::IndexTransaction::new_builder()
        .index(0u32)
        .transaction(create_transaction(&[], &[], &[]))
        .build();
    let extra_prefilled = packed::IndexTransaction::new_unchecked(
        append_extra_field(
            canonical_prefilled.as_slice(),
            packed::IndexTransaction::FIELD_COUNT,
            &[],
        )
        .into(),
    );
    for cb in [
        packed::CompactBlock::new_builder()
            .prefilled_transactions(vec![extra_prefilled.clone()])
            .build(),
        packed::CompactBlockV1::new_builder()
            .prefilled_transactions(vec![extra_prefilled])
            .extension(packed::Bytes::default())
            .build()
            .as_v0(),
    ] {
        let reader = packed::CompactBlockReader::from_compatible_slice(cb.as_slice()).unwrap();
        assert!(
            !reader.check_data(),
            "IndexTransaction extra field must fail"
        );
    }

    // Extra field on every nested transaction/script table inside prefilled_transactions (both V0 and V1)
    for (name, bad_tx) in non_canonical_transaction_variants() {
        let prefilled = packed::IndexTransaction::new_builder()
            .index(0u32)
            .transaction(bad_tx)
            .build();
        for (label, cb) in [
            (
                "V0",
                packed::CompactBlock::new_builder()
                    .prefilled_transactions(vec![prefilled.clone()])
                    .build(),
            ),
            (
                "V1",
                packed::CompactBlockV1::new_builder()
                    .prefilled_transactions(vec![prefilled])
                    .extension(packed::Bytes::default())
                    .build()
                    .as_v0(),
            ),
        ] {
            let reader = packed::CompactBlockReader::from_compatible_slice(cb.as_slice()).unwrap();
            assert!(
                !reader.check_data(),
                "CompactBlock({label})::check_data must reject extra field on {name}"
            );
        }
    }
}

#[test]
fn network_messages_check_data_rejects_extra_fields() {
    let bad_tx = non_canonical_transaction_variants().remove(0).1;

    let block_txs = packed::BlockTransactions::new_builder()
        .transactions(vec![bad_tx.clone()])
        .build();
    assert!(
        !packed::BlockTransactionsReader::from_compatible_slice(block_txs.as_slice())
            .unwrap()
            .check_data()
    );

    let block_proposal = packed::BlockProposal::new_builder()
        .transactions(vec![bad_tx.clone()])
        .build();
    assert!(
        !packed::BlockProposalReader::from_compatible_slice(block_proposal.as_slice())
            .unwrap()
            .check_data()
    );

    let relay_tx = packed::RelayTransaction::new_builder()
        .transaction(bad_tx)
        .build();
    let relay_txs = packed::RelayTransactions::new_builder()
        .transactions(vec![relay_tx])
        .build();
    assert!(
        !packed::RelayTransactionsReader::from_compatible_slice(relay_txs.as_slice())
            .unwrap()
            .check_data()
    );
}

#[test]
fn sync_message_from_wire_slice_accepts_strict_v0_v1_and_rejects_malformed() {
    assert_eq!(
        crate::extension::check_data::SYNC_SEND_BLOCK_ITEM_ID,
        packed::SyncMessageUnionReader::SendBlock(packed::SendBlockReader::new_unchecked(&[]))
            .item_id(),
    );
    assert_eq!(
        crate::extension::check_data::RELAY_COMPACT_BLOCK_ITEM_ID,
        packed::RelayMessageUnionReader::CompactBlock(packed::CompactBlockReader::new_unchecked(
            &[]
        ))
        .item_id(),
    );

    let valid_script = packed::Script::new_builder().hash_type(0).build();
    let valid_output = packed::CellOutput::new_builder()
        .lock(valid_script.clone())
        .type_(
            packed::ScriptOpt::new_builder()
                .set(Some(valid_script))
                .build(),
        )
        .build();
    let tx = create_transaction(&[&valid_output], &[&[]], &[]);

    // Valid V0 SendBlock, valid V1 SendBlock, and valid non-SendBlock messages
    let v0_send = packed::SyncMessage::new_builder()
        .set(
            packed::SendBlock::new_builder()
                .block(
                    packed::Block::new_builder()
                        .transactions(vec![tx.clone()])
                        .build(),
                )
                .build(),
        )
        .build();
    assert!(packed::SyncMessageReader::from_wire_slice(v0_send.as_slice()).is_ok());

    let v1_send = packed::SyncMessage::new_builder()
        .set(
            packed::SendBlock::new_builder()
                .block(
                    packed::BlockV1::new_builder()
                        .transactions(vec![tx])
                        .extension(packed::Bytes::default())
                        .build()
                        .as_v0(),
                )
                .build(),
        )
        .build();
    assert!(packed::SyncMessageReader::from_wire_slice(v1_send.as_slice()).is_ok());

    let get_headers = packed::SyncMessage::new_builder()
        .set(packed::GetHeaders::default())
        .build();
    assert!(packed::SyncMessageReader::from_wire_slice(get_headers.as_slice()).is_ok());

    // Reject extra field on non-SendBlock message
    let extra_get_headers = packed::GetHeaders::new_unchecked(
        append_extra_field(
            packed::GetHeaders::default().as_slice(),
            packed::GetHeaders::FIELD_COUNT,
            &[],
        )
        .into(),
    );
    let bad_non_block = packed::SyncMessage::new_builder()
        .set(extra_get_headers)
        .build();
    assert!(packed::SyncMessageReader::from_wire_slice(bad_non_block.as_slice()).is_err());

    // Reject extra field on SendBlock wrapper itself
    let extra_send_block = packed::SendBlock::new_unchecked(
        append_extra_field(
            packed::SendBlock::default().as_slice(),
            packed::SendBlock::FIELD_COUNT,
            &[],
        )
        .into(),
    );
    let msg_extra_send = packed::SyncMessage::new_builder()
        .set(extra_send_block)
        .build();
    assert!(packed::SyncMessageReader::from_wire_slice(msg_extra_send.as_slice()).is_err());

    // Reject Block with 2 extra fields (exceeds BlockV1)
    let block_v1 = packed::BlockV1::default().as_v0();
    let block_two_extras =
        append_extra_field(block_v1.as_slice(), packed::BlockV1::FIELD_COUNT, &[]);
    let msg_two_extras = packed::SyncMessage::new_builder()
        .set(
            packed::SendBlock::new_builder()
                .block(packed::Block::new_unchecked(block_two_extras.into()))
                .build(),
        )
        .build();
    assert!(packed::SyncMessageReader::from_wire_slice(msg_two_extras.as_slice()).is_err());

    // Reject malformed BlockV1 extension bytes
    let block_bad_ext = append_malformed_bytes_extra_field(
        packed::Block::default().as_slice(),
        packed::Block::FIELD_COUNT,
    );
    let msg_bad_ext = packed::SyncMessage::new_builder()
        .set(
            packed::SendBlock::new_builder()
                .block(packed::Block::new_unchecked(block_bad_ext.into()))
                .build(),
        )
        .build();
    assert!(packed::SyncMessageReader::from_wire_slice(msg_bad_ext.as_slice()).is_err());

    // Reject extra field on UncleBlock and every nested tx/script table (V0 and V1)
    let extra_uncle = packed::UncleBlock::new_unchecked(
        append_extra_field(
            packed::UncleBlock::default().as_slice(),
            packed::UncleBlock::FIELD_COUNT,
            &[],
        )
        .into(),
    );
    for block in [
        packed::Block::new_builder()
            .uncles(vec![extra_uncle.clone()])
            .build(),
        packed::BlockV1::new_builder()
            .uncles(vec![extra_uncle])
            .extension(packed::Bytes::default())
            .build()
            .as_v0(),
    ] {
        let msg = packed::SyncMessage::new_builder()
            .set(packed::SendBlock::new_builder().block(block).build())
            .build();
        assert!(packed::SyncMessageReader::from_wire_slice(msg.as_slice()).is_err());
    }

    for (name, bad_tx) in non_canonical_transaction_variants() {
        for block in [
            packed::Block::new_builder()
                .transactions(vec![bad_tx.clone()])
                .build(),
            packed::BlockV1::new_builder()
                .transactions(vec![bad_tx])
                .extension(packed::Bytes::default())
                .build()
                .as_v0(),
        ] {
            let msg = packed::SyncMessage::new_builder()
                .set(packed::SendBlock::new_builder().block(block).build())
                .build();
            assert!(
                packed::SyncMessageReader::from_wire_slice(msg.as_slice()).is_err(),
                "SyncMessageReader::from_wire_slice must reject extra field on {name}"
            );
        }
    }

    // Reject truncated / corrupt headers and unknown union IDs
    for bad_bytes in [
        &[][..],
        &[3, 0, 0][..],
        &[99, 0, 0, 0][..],
        &[3, 0, 0, 0][..],
        &[3, 0, 0, 0, 8, 0, 0, 0][..],
        &[3, 0, 0, 0, 8, 0, 0, 0, 8, 0, 0, 0][..],
        &[3, 0, 0, 0, 12, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0][..],
        &[3, 0, 0, 0, 12, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0][..],
    ] {
        assert!(packed::SyncMessageReader::from_wire_slice(bad_bytes).is_err());
    }
}

#[test]
fn relay_message_from_wire_slice_accepts_strict_v0_v1_and_rejects_malformed() {
    let valid_script = packed::Script::new_builder().hash_type(0).build();
    let valid_output = packed::CellOutput::new_builder()
        .lock(valid_script.clone())
        .type_(
            packed::ScriptOpt::new_builder()
                .set(Some(valid_script))
                .build(),
        )
        .build();
    let tx = create_transaction(&[&valid_output], &[&[]], &[]);
    let prefilled = packed::IndexTransaction::new_builder()
        .index(0u32)
        .transaction(tx)
        .build();

    // Valid V0 CompactBlock, valid V1 CompactBlock, and valid non-CompactBlock message
    let v0_msg = packed::RelayMessage::new_builder()
        .set(
            packed::CompactBlock::new_builder()
                .prefilled_transactions(vec![prefilled.clone()])
                .build(),
        )
        .build();
    assert!(packed::RelayMessageReader::from_wire_slice(v0_msg.as_slice()).is_ok());

    let v1_msg = packed::RelayMessage::new_builder()
        .set(
            packed::CompactBlockV1::new_builder()
                .prefilled_transactions(vec![prefilled.clone()])
                .extension(packed::Bytes::default())
                .build()
                .as_v0(),
        )
        .build();
    assert!(packed::RelayMessageReader::from_wire_slice(v1_msg.as_slice()).is_ok());

    let hashes_msg = packed::RelayMessage::new_builder()
        .set(packed::RelayTransactionHashes::default())
        .build();
    assert!(packed::RelayMessageReader::from_wire_slice(hashes_msg.as_slice()).is_ok());

    // Reject extra field on non-CompactBlock relay message
    let extra_hashes = packed::RelayTransactionHashes::new_unchecked(
        append_extra_field(
            packed::RelayTransactionHashes::default().as_slice(),
            packed::RelayTransactionHashes::FIELD_COUNT,
            &[],
        )
        .into(),
    );
    let bad_non_cb = packed::RelayMessage::new_builder()
        .set(extra_hashes)
        .build();
    assert!(packed::RelayMessageReader::from_wire_slice(bad_non_cb.as_slice()).is_err());

    // Reject CompactBlock with 2 extra fields (exceeds CompactBlockV1)
    let cb_v1 = packed::CompactBlockV1::default().as_v0();
    let cb_two_extras =
        append_extra_field(cb_v1.as_slice(), packed::CompactBlockV1::FIELD_COUNT, &[]);
    let msg_two_extras = packed::RelayMessage::new_builder()
        .set(packed::CompactBlock::new_unchecked(cb_two_extras.into()))
        .build();
    assert!(packed::RelayMessageReader::from_wire_slice(msg_two_extras.as_slice()).is_err());

    // Reject malformed CompactBlockV1 extension bytes
    let cb_bad_ext = append_malformed_bytes_extra_field(
        packed::CompactBlock::default().as_slice(),
        packed::CompactBlock::FIELD_COUNT,
    );
    let msg_bad_ext = packed::RelayMessage::new_builder()
        .set(packed::CompactBlock::new_unchecked(cb_bad_ext.into()))
        .build();
    assert!(packed::RelayMessageReader::from_wire_slice(msg_bad_ext.as_slice()).is_err());

    // Reject extra field on IndexTransaction and every nested tx/script table (V0 and V1)
    let extra_prefilled = packed::IndexTransaction::new_unchecked(
        append_extra_field(
            prefilled.as_slice(),
            packed::IndexTransaction::FIELD_COUNT,
            &[],
        )
        .into(),
    );
    for cb in [
        packed::CompactBlock::new_builder()
            .prefilled_transactions(vec![extra_prefilled.clone()])
            .build(),
        packed::CompactBlockV1::new_builder()
            .prefilled_transactions(vec![extra_prefilled])
            .extension(packed::Bytes::default())
            .build()
            .as_v0(),
    ] {
        let msg = packed::RelayMessage::new_builder().set(cb).build();
        assert!(packed::RelayMessageReader::from_wire_slice(msg.as_slice()).is_err());
    }

    for (name, bad_tx) in non_canonical_transaction_variants() {
        let bad_prefilled = packed::IndexTransaction::new_builder()
            .index(0u32)
            .transaction(bad_tx)
            .build();
        for cb in [
            packed::CompactBlock::new_builder()
                .prefilled_transactions(vec![bad_prefilled.clone()])
                .build(),
            packed::CompactBlockV1::new_builder()
                .prefilled_transactions(vec![bad_prefilled])
                .extension(packed::Bytes::default())
                .build()
                .as_v0(),
        ] {
            let msg = packed::RelayMessage::new_builder().set(cb).build();
            assert!(
                packed::RelayMessageReader::from_wire_slice(msg.as_slice()).is_err(),
                "RelayMessageReader::from_wire_slice must reject extra field on {name}"
            );
        }
    }

    // Reject truncated / corrupt headers and unknown union IDs
    for bad_bytes in [
        &[][..],
        &[0, 0, 0][..],
        &[99, 0, 0, 0][..],
        &[0, 0, 0, 0][..],
        &[0, 0, 0, 0, 8, 0, 0, 0][..],
        &[0, 0, 0, 0, 12, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0][..],
        &[0, 0, 0, 0, 12, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0][..],
    ] {
        assert!(packed::RelayMessageReader::from_wire_slice(bad_bytes).is_err());
    }
}

#[test]
fn check_data() {
    for ht in 0..4 {
        if ht != 3 {
            for dt in 0..2 {
                let ht_right = ht;
                let dt_right = dt;
                let ht_error = 3;
                let dt_error = 2;

                let script_right = packed::Script::new_builder().hash_type(ht_right).build();
                let script_error = packed::Script::new_builder().hash_type(ht_error).build();

                let script_opt_right = packed::ScriptOpt::new_builder()
                    .set(Some(script_right.clone()))
                    .build();
                let script_opt_error = packed::ScriptOpt::new_builder()
                    .set(Some(script_error.clone()))
                    .build();

                let output_right1 = packed::CellOutput::new_builder()
                    .lock(script_right.clone())
                    .build();
                let output_right2 = packed::CellOutput::new_builder()
                    .type_(script_opt_right.clone())
                    .build();
                let output_error1 = packed::CellOutput::new_builder()
                    .lock(script_error.clone())
                    .build();
                let output_error2 = packed::CellOutput::new_builder()
                    .type_(script_opt_error.clone())
                    .build();
                let output_error3 = packed::CellOutput::new_builder()
                    .lock(script_right)
                    .type_(script_opt_error)
                    .build();
                let output_error4 = packed::CellOutput::new_builder()
                    .lock(script_error)
                    .type_(script_opt_right)
                    .build();

                let cell_dep_right = packed::CellDep::new_builder().dep_type(dt_right).build();
                let cell_dep_error = packed::CellDep::new_builder().dep_type(dt_error).build();

                test_check_data_via_transaction(true, &[], &[], &[]);
                test_check_data_via_transaction(
                    true,
                    &[&output_right1],
                    &[&[]],
                    &[&cell_dep_right],
                );
                test_check_data_via_transaction(
                    true,
                    &[&output_right1, &output_right2],
                    &[&[], &[]],
                    &[&cell_dep_right, &cell_dep_right],
                );
                test_check_data_via_transaction(false, &[&output_error1], &[&[]], &[]);
                test_check_data_via_transaction(false, &[&output_error2], &[&[]], &[]);
                test_check_data_via_transaction(false, &[&output_error3], &[&[]], &[]);
                test_check_data_via_transaction(false, &[&output_error4], &[&[]], &[]);
                test_check_data_via_transaction(false, &[], &[], &[&cell_dep_error]);
                test_check_data_via_transaction(
                    false,
                    &[
                        &output_right1,
                        &output_right2,
                        &output_error1,
                        &output_error2,
                        &output_error3,
                        &output_error4,
                    ],
                    &[&[], &[], &[], &[], &[], &[]],
                    &[&cell_dep_right, &cell_dep_error],
                );
                test_check_data_via_transaction(false, &[&output_right1], &[], &[&cell_dep_right]);
                test_check_data_via_transaction(false, &[], &[&[]], &[&cell_dep_right]);
            }
        }
    }
}
