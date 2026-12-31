//! The mod mainnet and mod testnet's codes are generated
//! by script: ./devtools/release/update_default_valid_target.sh
//! Please don't modify them manually.

/// sync config related to mainnet
pub mod mainnet {
    /// Default assume valid target for mainnet, expect to be a block 60 days ago.
    ///
    /// Need to update when CKB's new release
    /// in mainnet: the 60 days ago block is:
    /// height: 20685420
    /// hash: 0x6cfca293c908f5a811a4de20016711f3493876ef8b54519486516198de8bc46d
    /// date: Fri Oct  9 19:37:42 CST 2026
    /// you can view this block in https://explorer.nervos.org/block/0x6cfca293c908f5a811a4de20016711f3493876ef8b54519486516198de8bc46d
    pub const DEFAULT_ASSUME_VALID_TARGET: &str =
        "0x6cfca293c908f5a811a4de20016711f3493876ef8b54519486516198de8bc46d";
}
/// sync config related to testnet
pub mod testnet {
    /// Default assume valid target for testnet, expect to be a block 60 days ago.
    ///
    /// Need to update when CKB's new release
    /// in testnet: the 60 days ago block is:
    /// height: 22684958
    /// hash: 0x05ec470640cae1b95dbfa4b748dc66fd282dc934394ccdf94f85c656403fc96d
    /// date: Fri Oct  9 19:38:31 CST 2026
    /// you can view this block in https://testnet.explorer.nervos.org/block/0x05ec470640cae1b95dbfa4b748dc66fd282dc934394ccdf94f85c656403fc96d
    pub const DEFAULT_ASSUME_VALID_TARGET: &str =
        "0x05ec470640cae1b95dbfa4b748dc66fd282dc934394ccdf94f85c656403fc96d";
}
