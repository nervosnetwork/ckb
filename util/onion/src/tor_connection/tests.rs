use super::*;

#[test]
fn test_quote_unquote() {
    let s = b"hello world";
    let quoted = quote_string(s);
    assert_eq!(quoted, b"\"hello world\"");
    assert_eq!(unquote_string(&quoted).unwrap(), s);

    let s = b"a\"b\\c\n";
    let quoted = quote_string(s);
    assert_eq!(quoted, b"\"a\\\"b\\\\c\n\"");
    assert_eq!(unquote_string(&quoted).unwrap(), s);

    let s: &[u8] = b"";
    let quoted = quote_string(s);
    assert_eq!(quoted, b"\"\"");
    assert_eq!(unquote_string(&quoted).unwrap(), s);

    // Control characters are included verbatim in a QuotedString.
    let s: &[u8] = b"\x00\x01\x02";
    let quoted = quote_string(s);
    assert_eq!(quoted, b"\"\x00\x01\x02\"");
    assert_eq!(unquote_string(&quoted).unwrap(), s);

    // Non-ASCII UTF-8 bytes are included verbatim and roundtrip.
    let s = "中文".as_bytes();
    let quoted = quote_string(s);
    assert_eq!(quoted, "\"中文\"".as_bytes());
    assert_eq!(unquote_string(&quoted).unwrap(), s);

    // C-style escapes from buggy/legacy Tor output are decoded.
    assert_eq!(unquote_string(b"\"a\\nb\"").unwrap(), b"a\nb");
    assert_eq!(unquote_string(b"\"a\\tb\"").unwrap(), b"a\tb");
    assert_eq!(unquote_string(b"\"a\\rb\"").unwrap(), b"a\rb");
    assert_eq!(unquote_string(b"\"a\\0b\"").unwrap(), b"a\0b");
    assert_eq!(unquote_string(b"\"a\\40b\"").unwrap(), b"a b");
    assert_eq!(unquote_string(b"\"a\\377b\"").unwrap(), b"a\xffb");
    assert_eq!(unquote_string(b"\"a\\\\b\"").unwrap(), b"a\\b");
    assert_eq!(unquote_string(b"\"a\\\"b\"").unwrap(), b"a\"b");
    assert_eq!(unquote_string(b"\"a\\xb\"").unwrap(), b"axb");

    assert_eq!(unquote_string(b"\"a\\00b\"").unwrap(), b"a\0b");
    assert_eq!(unquote_string(b"\"a\\000b\"").unwrap(), b"a\0b");
    assert_eq!(unquote_string(b"\"a\\400b\"").unwrap(), b"a 0b");
    assert_eq!(unquote_string(b"\"a\\0123\"").unwrap(), b"a\n3");

    assert_eq!(unquote_string(b"\"a\\z\\?\\k\"").unwrap(), b"az?k");

    assert!(unquote_string(b"").is_err());
    assert!(unquote_string(b"\"").is_err());
    assert!(unquote_string(b"hello").is_err());
    assert!(unquote_string(b"\"hello").is_err());
    assert!(unquote_string(b"\"hello\\\"").is_err());
    assert!(unquote_string(b"\"hello\\").is_err());

    assert_eq!(unquote_string(b"\"a\\\\b\"").unwrap(), b"a\\b");
    assert!(unquote_string(b"\"a\\").is_err());
}

#[test]
fn test_parse_protocol_info() {
    let lines = vec![
        "PROTOCOLINFO 1".to_string(),
        "AUTH METHODS=COOKIE,SAFECOOKIE COOKIEFILE=\"/path/to/cookie\"".to_string(),
        "VERSION Tor=\"0.4.5.6\"".to_string(),
        "OK".to_string(),
    ];
    let info = parse_protocol_info(&lines).unwrap();
    assert!(info.auth_methods.contains(&TorAuthMethod::Cookie));
    assert!(info.auth_methods.contains(&TorAuthMethod::SafeCookie));
    assert_eq!(info.cookie_file, Some("/path/to/cookie".to_string()));
    assert_eq!(info.version, "0.4.5.6");
}

#[test]
fn test_protocol_info_missing_ok() {
    let lines = vec![
        "PROTOCOLINFO 1".to_string(),
        "AUTH METHODS=NULL".to_string(),
        "VERSION Tor=\"0.4.5.6\"".to_string(),
    ];
    assert!(parse_protocol_info(&lines).is_err());
}

#[test]
fn test_protocol_info_unknown_method() {
    let lines = vec![
        "PROTOCOLINFO 1".to_string(),
        "AUTH METHODS=UNKNOWN,COOKIE".to_string(),
        "VERSION Tor=\"0.4.5.6\"".to_string(),
        "OK".to_string(),
    ];
    let info = parse_protocol_info(&lines).unwrap();
    assert!(!info.auth_methods.contains(&TorAuthMethod::Null));
    assert!(info.auth_methods.contains(&TorAuthMethod::Cookie));
}

#[test]
fn test_parse_auth_challenge_response() {
    let hash = "a".repeat(64);
    let nonce = "b".repeat(64);
    let lines = vec![format!(
        "AUTHCHALLENGE SERVERHASH={} SERVERNONCE={}",
        hash, nonce
    )];
    let (h, n) = parse_auth_challenge_response(&lines).unwrap();
    assert_eq!(h.as_slice(), &[0xaa; 32]);
    assert_eq!(n.as_slice(), &[0xbb; 32]);
}

#[test]
fn test_auth_challenge_bad_format() {
    let lines = vec!["AUTHCHALLENGE BAD".to_string()];
    assert!(parse_auth_challenge_response(&lines).is_err());

    let lines = vec!["AUTHCHALLENGE SERVERHASH=abcd".to_string()];
    assert!(parse_auth_challenge_response(&lines).is_err());
}
