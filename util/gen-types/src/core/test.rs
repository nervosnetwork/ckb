use crate::core::ScriptHashType;
#[test]
fn test_into_u8() {
    assert_eq!(Into::<u8>::into(ScriptHashType::Data), 0u8);
    assert_eq!(Into::<u8>::into(ScriptHashType::Data1), 2u8);
    assert_eq!(Into::<u8>::into(ScriptHashType::Data2), 4u8);
    assert_eq!(Into::<u8>::into(ScriptHashType::Data3), 6u8);
    assert_eq!(Into::<u8>::into(ScriptHashType::Data127), 254u8);
}

#[test]
fn test_from_u8() {
    assert!(ScriptHashType::try_from(3).is_err());
    assert_eq!(ScriptHashType::try_from(2), Ok(ScriptHashType::Data1));
    assert_eq!(ScriptHashType::try_from(4), Ok(ScriptHashType::Data2));
    assert_eq!(ScriptHashType::try_from(6), Ok(ScriptHashType::Data3));
    assert_eq!(ScriptHashType::try_from(254), Ok(ScriptHashType::Data127));
}

#[test]
fn test_verify_value() {
    assert!(ScriptHashType::verify_value(0b0000_0000));
    assert!(ScriptHashType::verify_value(0b0000_0001));
    assert!(ScriptHashType::verify_value(0b1010_1010));

    // invalid
    assert!(!ScriptHashType::verify_value(0b0000_0011));
    assert!(!ScriptHashType::verify_value(0b1000_0001));
    assert!(!ScriptHashType::verify_value(0b1111_1111));
    assert!(!ScriptHashType::verify_value(0b0000_0010 | 0b0000_0001));
}
