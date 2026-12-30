use crate::setup::parse_assume_valid_targets;
use ckb_types::H256;
use std::str::FromStr;

#[test]
fn assume_valid_targets_reject_malformed_entries() {
    for value in ["", "a", "0", "0x", "aé", ",", "0x00,", "00"] {
        assert!(parse_assume_valid_targets(value).is_err(), "{value:?}");
    }
    assert!(parse_assume_valid_targets(&format!("ab{}", "00".repeat(32))).is_err());
}

#[test]
fn assume_valid_targets_accept_prefixed_hashes() {
    let first = format!("0x{}", "ab".repeat(32));
    let second = format!("0x{}", "cd".repeat(32));
    let parsed = parse_assume_valid_targets(&format!("{first},{second}")).unwrap();

    assert_eq!(
        parsed,
        vec![
            H256::from_str(&"ab".repeat(32)).unwrap(),
            H256::from_str(&"cd".repeat(32)).unwrap(),
        ]
    );
}
