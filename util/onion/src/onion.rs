use ed25519_dalek::hazmat::ExpandedSecretKey;
use ed25519_dalek::VerifyingKey;
use rand::RngCore;
use sha2::{Digest as _, Sha512};
use tiny_keccak::{Hasher, Sha3};

// Tor rend-spec-v3.txt, Section "ONIONADDRESS"
pub(crate) const ONION_CHECKSUM_PREFIX: &[u8] = b".onion checksum";
// Ed25519 keys are 32 bytes, then SHA-512 expanded to 64 bytes.
pub(crate) const SECRET_KEY_LENGTH: usize = 32;
pub(crate) const TORV3_SECRET_KEY_LENGTH: usize = ed25519_dalek::EXPANDED_SECRET_KEY_LENGTH;
pub(crate) const TORV3_PUBLIC_KEY_LENGTH: usize = ed25519_dalek::PUBLIC_KEY_LENGTH;

/// 32 public key bytes + 2 bytes of checksum = 34
/// (in onion address v3 there is one more byte - version eq to 3)
/// Checksum is embedded in order not to recompute it.
///
/// This variable denotes byte length of OnionAddressV3.
pub(crate) const TORV3_ONION_ADDRESS_LENGTH_BYTES: usize = 34;

/// Onion v3 service secret key (64-byte expanded Ed25519 key).
///
/// This matches the format expected by Tor's `ADD_ONION ED25519-V3` command.
#[derive(Clone)]
pub struct TorSecretKeyV3([u8; TORV3_SECRET_KEY_LENGTH]);

impl From<[u8; TORV3_SECRET_KEY_LENGTH]> for TorSecretKeyV3 {
    fn from(value: [u8; TORV3_SECRET_KEY_LENGTH]) -> Self {
        Self(value)
    }
}

impl std::fmt::Debug for TorSecretKeyV3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TorSecretKeyV3")
            .field(&"<redacted>")
            .finish()
    }
}

impl TorSecretKeyV3 {
    /// Generate a new onion secret key.
    pub fn generate() -> Self {
        let mut secret_key = [0u8; SECRET_KEY_LENGTH];
        rand::thread_rng().fill_bytes(&mut secret_key);
        Self(expand_secret_key(&secret_key))
    }

    /// Return the raw 64-byte expanded secret key.
    pub fn as_bytes(&self) -> [u8; TORV3_SECRET_KEY_LENGTH] {
        self.0
    }

    /// Return the corresponding public key.
    pub fn public(&self) -> TorPublicKeyV3 {
        let expanded = ExpandedSecretKey::from_bytes(&self.0);
        TorPublicKeyV3(VerifyingKey::from(&expanded).to_bytes())
    }

    /// Encode the key as Tor expects in the `ADD_ONION` command.
    pub fn as_tor_proto_encoded(&self) -> String {
        data_encoding::BASE64.encode(&self.0)
    }
}

fn expand_secret_key(secret_key: &[u8; SECRET_KEY_LENGTH]) -> [u8; TORV3_SECRET_KEY_LENGTH] {
    let hash = Sha512::digest(secret_key);
    let mut expanded = [0u8; TORV3_SECRET_KEY_LENGTH];
    expanded.copy_from_slice(&hash);
    // Ed25519 clamping, applied to the first 32 bytes of the SHA-512 hash.
    expanded[0] &= 248;
    expanded[31] &= 127;
    expanded[31] |= 64;
    expanded
}

/// Onion v3 service public key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TorPublicKeyV3([u8; TORV3_PUBLIC_KEY_LENGTH]);

impl std::fmt::Debug for TorPublicKeyV3 {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> Result<(), std::fmt::Error> {
        write!(
            f,
            "TorPublicKey({})",
            data_encoding::BASE32_NOPAD.encode(&self.0)
        )
    }
}

impl TorPublicKeyV3 {
    /// Derive the onion address from this public key.
    pub fn get_onion_address(&self) -> OnionAddressV3 {
        let mut buf = [0u8; 34];
        buf[..32].copy_from_slice(&self.0);

        let mut hasher = Sha3::v256();
        hasher.update(ONION_CHECKSUM_PREFIX);
        hasher.update(&self.0);
        hasher.update(b"\x03");
        let mut checksum = [0u8; 32];
        hasher.finalize(&mut checksum);

        buf[32] = checksum[0];
        buf[33] = checksum[1];

        OnionAddressV3(buf)
    }
}

/// Onion v3 address.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OnionAddressV3([u8; TORV3_ONION_ADDRESS_LENGTH_BYTES]);

impl std::fmt::Debug for OnionAddressV3 {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> Result<(), std::fmt::Error> {
        write!(
            f,
            "OnionAddress({})",
            data_encoding::BASE32_NOPAD
                .encode(&self.get_raw_bytes())
                .to_ascii_lowercase()
        )
    }
}
impl std::fmt::Display for OnionAddressV3 {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> Result<(), std::fmt::Error> {
        write!(
            f,
            "{}.onion",
            data_encoding::BASE32_NOPAD
                .encode(&self.get_raw_bytes())
                .to_ascii_lowercase()
        )
    }
}

impl OnionAddressV3 {
    /// Returns the 35-byte raw data that this onion address represents.
    ///
    /// The returned array consists of:
    /// - 32 bytes of the ed25519 public key,
    /// - 2 bytes of the truncated SHA3-256 checksum,
    /// - 1 version byte (`0x03`).
    #[inline]
    pub fn get_raw_bytes(&self) -> [u8; 35] {
        let mut buf = [0u8; 35];
        buf[..34].clone_from_slice(&self.0);
        buf[34] = 3;
        buf
    }

    /// Return the address without the `.onion` suffix.
    pub fn get_address_without_dot_onion(&self) -> String {
        data_encoding::BASE32_NOPAD
            .encode(&self.get_raw_bytes())
            .to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests;
