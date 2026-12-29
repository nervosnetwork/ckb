use ckb_network::{SupportProtocols, compress::MAX_UNCOMPRESSED_LEN};
use ckb_types::{bytes::Bytes, core::TransactionBuilder, packed, prelude::*};

use crate::fits_in_frame;

/// A highly compressible `SendTransactionsProof` message of exactly `len` bytes.
fn compressible_message(len: usize) -> packed::LightClientMessage {
    let build = |witness_len: usize| {
        let tx = TransactionBuilder::default()
            .witness(Bytes::from(vec![0u8; witness_len]))
            .build();
        let filtered_block = packed::FilteredBlock::new_builder()
            .transactions(vec![tx.data()])
            .build();
        let content = packed::SendTransactionsProof::new_builder()
            .filtered_blocks(vec![filtered_block])
            .build();
        packed::LightClientMessage::new_builder()
            .set(content)
            .build()
    };
    let overhead = build(0).as_slice().len();
    let message = build(len - overhead);
    assert_eq!(message.as_slice().len(), len);
    message
}

#[test]
fn fits_in_frame_accepts_compressible_message_up_to_uncompressed_limit() {
    assert!(MAX_UNCOMPRESSED_LEN > SupportProtocols::LightClient.max_frame_length());
    assert!(fits_in_frame(&compressible_message(MAX_UNCOMPRESSED_LEN)));
}

#[test]
fn fits_in_frame_rejects_message_over_uncompressed_limit_even_if_it_compresses_into_frame() {
    // It compresses well within the frame, but the receiver's decoder rejects
    // anything that decompresses to more than `MAX_UNCOMPRESSED_LEN` bytes.
    let message = compressible_message(MAX_UNCOMPRESSED_LEN + 1);
    assert!(
        ckb_network::compress::compress(message.as_bytes()).len()
            <= SupportProtocols::LightClient.max_frame_length()
    );
    assert!(!fits_in_frame(&message));
}
