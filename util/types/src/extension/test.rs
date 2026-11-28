use crate::{h256, packed, prelude::*};
#[test]
fn empty_extra_hash() {
    let block = packed::Block::new_builder().build();
    let expect = h256!("0x0");
    assert_eq!(block.calc_extra_hash().extra_hash(), expect.into());
}
