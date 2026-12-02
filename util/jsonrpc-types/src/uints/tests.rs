macro_rules! test_json_uint {
    ($tests_name:ident, $name:ident, $inner:ident) => {
        mod $tests_name {
            use crate::$name;

            #[test]
            fn serialize() {
                assert_eq!(r#""0xd""#, serde_json::to_string(&$name::from(13)).unwrap());
                assert_eq!(r#""0x0""#, serde_json::to_string(&$name::from(0)).unwrap());
            }

            #[test]
            fn deserialize_hexadecimal() {
                let s = r#""0xa""#;
                let deserialized: $name = serde_json::from_str(s).unwrap();
                assert_eq!(deserialized, $name::from(10));
            }

            #[test]
            fn deserialize_decimal() {
                let s = r#""10""#;
                let ret: Result<$name, _> = serde_json::from_str(s);
                assert!(ret.is_err(), "{:?}", ret);
            }

            #[test]
            fn deserialize_with_redundant_leading_zeros() {
                let cases = vec![r#""0x01""#, r#""0x00""#];
                for s in cases {
                    let ret: Result<$name, _> = serde_json::from_str(s);
                    assert!(ret.is_err(), "{:?}", ret);

                    let err = ret.unwrap_err();
                    assert!(
                        err.to_string().contains("with redundant leading zeros"),
                        "{:?}",
                        err,
                    );
                }
            }

            #[test]
            fn deserialize_with_uppercase() {
                let cases = vec![r#""0xFF""#, r#""0xfF""#];
                for s in cases {
                    let ret: Result<$name, _> = serde_json::from_str(s);
                    assert!(ret.is_ok());
                }
            }

            #[test]
            fn deserialize_too_large() {
                let s = format!(r#""0x{:x}0""#, $inner::MAX);
                let ret: Result<$name, _> = serde_json::from_str(&s);
                assert!(ret.is_err(), "{:?}", ret);

                let err = ret.unwrap_err();
                assert!(
                    err.to_string()
                        .contains("number too large to fit in target type"),
                    "{:?}",
                    err,
                );
            }
        }
    };
}

test_json_uint!(uint32, Uint32, u32);
test_json_uint!(uint64, Uint64, u64);
test_json_uint!(uint128, Uint128, u128);

use super::*;
#[test]
fn test_uint_from_into() {
    let value: Uint32 = Uint32::from(42u32);
    assert_eq!(value.value(), 42u32);
    let packed_value: packed::Uint32 = value.into();
    assert_eq!(Into::<Uint32>::into(packed_value), value);
}
