use super::CompactBlockMedianTimeView;
use crate::relayer::tests::helper::build_chain;
use ckb_store::ChainStore;
use ckb_traits::HeaderFieldsProvider;
use ckb_verification::HeaderVerifier;
use ckb_verification_traits::Verifier;

#[test]
fn verified_parent_is_still_available_after_header_map_removal() {
    let (_chain, relayer, _) = build_chain(2);
    let shared = relayer.shared();
    let tip = shared.active_chain().tip_header();
    let stored = shared.store().get_block_header(&tip.parent_hash()).unwrap();
    let parent = stored
        .as_advanced_builder()
        .nonce(stored.nonce() ^ 1)
        .build();
    let child = tip.as_advanced_builder().parent_hash(parent.hash()).build();
    shared.insert_valid_header(1.into(), &parent).unwrap();
    let index = shared.get_header_index_view(&parent.hash(), false).unwrap();
    shared.shared().header_map().remove(&parent.hash());
    assert!(shared.get_header_fields(&parent.hash()).is_none());

    let pending = Default::default();
    let context = CompactBlockMedianTimeView {
        parent: &index,
        pending: &pending,
        shared,
    };
    HeaderVerifier::new(&context, shared.consensus())
        .verify(&child)
        .unwrap();
}
