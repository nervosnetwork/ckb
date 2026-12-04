use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::bytes::JsonBytes;

#[test]
fn json_bytes_serialize_as_prefixed_lowercase_hex() {
    for len in [0, 1, 32, 65, 66, 256] {
        let value = JsonBytes::from_vec(vec![0xab; len]);
        let json = format!(r#""0x{}""#, "ab".repeat(len));
        assert_eq!(serde_json::to_string(&value).unwrap(), json);
        assert_eq!(serde_json::from_str::<JsonBytes>(&json).unwrap(), value);
    }
}

#[test]
fn test_de_error() {
    #[derive(Deserialize, Serialize, Debug)]
    struct Test {
        bytes: JsonBytes,
    }

    #[allow(clippy::enum_variant_names)]
    #[derive(Debug, Clone, Copy)]
    enum ErrorKind {
        InvalidValue,
        InvalidLength,
        InvalidCharacter,
    }

    fn format_error_pattern(kind: ErrorKind, input: &str) -> String {
        let num_pattern = "[1-9][0-9]*";
        match kind {
            ErrorKind::InvalidValue => format!(
                "invalid value: string \"{input}\", \
                     expected a 0x-prefixed hex string at line {num_pattern} column {num_pattern}"
            ),
            ErrorKind::InvalidLength => format!(
                "invalid length {num_pattern}, \
                     expected even length at line {num_pattern} column {num_pattern}"
            ),
            ErrorKind::InvalidCharacter => {
                format!("Invalid character at line {num_pattern} column {num_pattern}")
            }
        }
    }

    fn test_de_error_for(kind: ErrorKind, input: &str) {
        let full_string = format!(r#"{{"bytes": "{input}"}}"#);
        let full_error_pattern = format_error_pattern(kind, input);
        let error = serde_json::from_str::<Test>(&full_string)
            .unwrap_err()
            .to_string();
        let re = Regex::new(&full_error_pattern).unwrap();
        assert!(
            re.is_match(&error),
            "kind = {kind:?}, input = {input}, error = {error}"
        );
    }

    let testcases = vec![
        (ErrorKind::InvalidValue, "1234"),
        (ErrorKind::InvalidValue, "测试非 ASCII 字符不会 panic"),
        (ErrorKind::InvalidLength, "0x0"),
        (ErrorKind::InvalidLength, "0x测试非 ASCII 字符不会 panic~"),
        (ErrorKind::InvalidCharacter, "0x0z"),
        (ErrorKind::InvalidCharacter, "0x测试非 ASCII 字符不会 panic"),
    ];

    for (kind, input) in testcases.into_iter() {
        test_de_error_for(kind, input);
    }
}

#[test]
fn fixed_hex_types_serialize_as_prefixed_lowercase_hex() {
    let byte32 = crate::Byte32::new([0xab; 32]);
    let byte32_json = format!(r#""0x{}""#, "ab".repeat(32));
    assert_eq!(serde_json::to_string(&byte32).unwrap(), byte32_json);
    assert_eq!(
        serde_json::from_str::<crate::Byte32>(&byte32_json).unwrap(),
        byte32
    );

    let proposal = crate::ProposalShortId::new([0xcd; 10]);
    let proposal_json = format!(r#""0x{}""#, "cd".repeat(10));
    assert_eq!(serde_json::to_string(&proposal).unwrap(), proposal_json);
    assert_eq!(
        serde_json::from_str::<crate::ProposalShortId>(&proposal_json).unwrap(),
        proposal
    );
}

#[test]
fn test_fixed_hex_invalid_character() {
    let byte32 = serde_json::json!(format!("0x{}g0", "00".repeat(31)));
    let proposal = serde_json::json!(format!("0x{}g0", "00".repeat(9)));
    for error in [
        serde_json::from_value::<crate::Byte32>(byte32).unwrap_err(),
        serde_json::from_value::<crate::ProposalShortId>(proposal).unwrap_err(),
    ] {
        assert_eq!(error.to_string(), "Invalid character");
    }
}
