use super::*;

#[test]
fn test_get_binary_upper_boundary_empty() {
    let result = get_binary_upper_boundary(&[]);
    assert_eq!(result, vec![255; 32]);
}

#[test]
fn test_get_binary_upper_boundary_hex_input() {
    let input = hex::decode("b2a8500929d6a1294bf9bf1bf565f549fa4a5f1316a3306ad3d4783e64bcf626")
        .expect("Decoding failed");
    let expected = hex::decode("b2a8500929d6a1294bf9bf1bf565f549fa4a5f1316a3306ad3d4783e64bcf627")
        .expect("Decoding failed");
    let result = get_binary_upper_boundary(&input);
    assert_eq!(result, expected);
}

// Regression test for https://github.com/nervosnetwork/ckb/issues/5165
// Verifies that leading zero bytes are preserved in the upper boundary.
#[test]
fn test_get_binary_upper_boundary_leading_zeros() {
    // Real-world case from the bug report: 22-byte args starting with 0x00
    let input =
        hex::decode("00014cbca1cb3cd2b60550904f16c920cffa7c9f866e").expect("Decoding failed");
    let expected =
        hex::decode("00014cbca1cb3cd2b60550904f16c920cffa7c9f866f").expect("Decoding failed");
    let result = get_binary_upper_boundary(&input);
    assert_eq!(
        result.len(),
        input.len(),
        "Upper boundary must preserve the original byte length"
    );
    assert_eq!(result, expected);
}

#[test]
fn test_get_binary_upper_boundary_multiple_leading_zeros() {
    let input = hex::decode("0000000102").expect("Decoding failed");
    let expected = hex::decode("0000000103").expect("Decoding failed");
    let result = get_binary_upper_boundary(&input);
    assert_eq!(result.len(), input.len());
    assert_eq!(result, expected);
}

#[test]
fn test_get_binary_upper_boundary_single_zero_byte() {
    let result = get_binary_upper_boundary(&[0x00]);
    assert_eq!(result, vec![0x01]);
}

#[test]
fn test_get_binary_upper_boundary_all_ff_overflow() {
    // When all bytes are u8::MAX, no same-length upper bound exists.
    // The function returns a sentinel of u8::MAX bytes one byte longer.
    let result = get_binary_upper_boundary(&[u8::MAX, u8::MAX]);
    assert_eq!(result, vec![u8::MAX; 3]);
}

#[test]
fn test_get_binary_upper_boundary_trailing_ff_carry() {
    // Trailing u8::MAX bytes are truncated; only the incremented byte remains
    let input = vec![0x00, u8::MAX, u8::MAX];
    let result = get_binary_upper_boundary(&input);
    assert_eq!(result, vec![0x01]);
}

#[test]
fn test_get_binary_upper_boundary_short_prefix_with_leading_zero() {
    // Short prefix search case from the bug report: args "0x003d"
    let input = hex::decode("003d").expect("Decoding failed");
    let expected = hex::decode("003e").expect("Decoding failed");
    let result = get_binary_upper_boundary(&input);
    assert_eq!(result.len(), input.len());
    assert_eq!(result, expected);
}
