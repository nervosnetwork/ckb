use super::*;

#[test]
fn test_key_roundtrip() {
    let key = TorSecretKeyV3::generate();
    let public = key.public();
    let address = public.get_onion_address();
    let s = address.to_string();
    assert!(s.ends_with(".onion"));
    assert_eq!(s.len() - ".onion".len(), 56);

    let key2: TorSecretKeyV3 = key.as_bytes().into();
    assert_eq!(key2.public().0, public.0);
}

#[test]
fn test_generated_key_clamping() {
    for _ in 0..10 {
        let key = TorSecretKeyV3::generate();
        let bytes = key.as_bytes();
        assert_eq!(bytes[0] & 0b0000_0111, 0, "byte 0 low 3 bits must be clear");
        assert_eq!(
            bytes[31] & 0b1100_0000,
            0b0100_0000,
            "byte 31 clamping wrong"
        );
    }
}

#[test]
fn test_public_key_consistency() {
    let key = TorSecretKeyV3::generate();
    let pk1 = key.public();
    let pk2 = key.public();
    assert_eq!(pk1, pk2, "public key should be deterministic");
}

#[test]
fn test_different_keys_different_public() {
    let k1 = TorSecretKeyV3::generate();
    let k2 = TorSecretKeyV3::generate();
    assert_ne!(k1.public(), k2.public(), "two random keys should differ");
}

#[test]
fn test_address_consistency() {
    let key = TorSecretKeyV3::generate();
    let pk = key.public();
    let addr1 = pk.get_onion_address();
    let addr2 = pk.get_onion_address();
    assert_eq!(addr1, addr2, "address must be deterministic");
}

#[test]
fn test_address_format() {
    let key = TorSecretKeyV3::generate();
    let addr_str = key.public().get_onion_address().to_string();
    assert!(addr_str.ends_with(".onion"));
    let host = &addr_str[..addr_str.len() - ".onion".len()];
    assert_eq!(host.len(), 56, "host part should be 56 chars");
    assert!(host
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() && ('2'..='7').contains(&c)));
}

#[test]
fn test_address_display_and_without_dot_onion() {
    let addr = TorSecretKeyV3::generate().public().get_onion_address();
    let full = addr.to_string();
    let without = addr.get_address_without_dot_onion();
    assert_eq!(full, format!("{}.onion", without));
}

#[test]
fn test_base64_encoding_roundtrip() {
    let key = TorSecretKeyV3::generate();
    let encoded = key.as_tor_proto_encoded();
    let decoded = data_encoding::BASE64
        .decode(encoded.as_bytes())
        .expect("base64 decode should succeed");
    assert_eq!(decoded.len(), TORV3_SECRET_KEY_LENGTH);
    assert_eq!(decoded.as_slice(), &key.as_bytes());
}

#[test]
fn test_onion_address_known_vector() {
    let seed = b"test onion key v3  1234";
    let hash = Sha512::digest(seed);
    let mut seed_bytes = [0u8; SECRET_KEY_LENGTH];
    seed_bytes.copy_from_slice(&hash[..SECRET_KEY_LENGTH]);

    let expanded = expand_secret_key(&seed_bytes);
    let secret = TorSecretKeyV3::from(expanded);

    let public = secret.public();
    let addr = public.get_onion_address();
    let addr_str = addr.to_string();

    assert_eq!(
        addr_str, "j3n6m6tyw5wrjcettpas6kvipurmappput67tljimrufpam7gh4tx4id.onion",
        "address should match independently computed one"
    );
}

#[test]
fn test_checksum_embedded_correctly() {
    let pk = TorSecretKeyV3::generate().public();
    let addr = pk.get_onion_address();

    let embedded_checksum = [addr.0[32], addr.0[33]];

    let mut hasher = Sha3::v256();
    hasher.update(ONION_CHECKSUM_PREFIX);
    hasher.update(&pk.0);
    hasher.update(b"\x03");
    let mut computed = [0u8; 32];
    hasher.finalize(&mut computed);

    assert_eq!(
        embedded_checksum,
        [computed[0], computed[1]],
        "checksum mismatch"
    );
}

#[test]
fn test_expand_preserves_hash_suffix() {
    let mut rng = rand::thread_rng();
    let mut seed = [0u8; SECRET_KEY_LENGTH];
    rng.fill_bytes(&mut seed);
    let full_hash = Sha512::digest(seed);
    let expanded = expand_secret_key(&seed);
    assert_eq!(&expanded[32..], &full_hash[32..]);
}
