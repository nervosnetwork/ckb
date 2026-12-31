use super::*;
use ckb_types::core::EpochNumberWithFraction;
use ckb_types::packed::Byte32;
use ckb_types::prelude::*;
use std::collections::HashMap;

/// A provider over a chain of `headers`, keyed by hash.
struct ChainProvider {
    headers: HashMap<Byte32, HeaderFields>,
    last: Byte32,
}

impl ChainProvider {
    fn new(count: u64, skip: Option<u64>) -> Self {
        let mut headers = HashMap::new();
        let mut parent_hash = Byte32::zero();
        let mut hash = parent_hash.clone();
        for number in 0..count {
            let fields = HeaderFields {
                hash: hash.clone(),
                number,
                epoch: EpochNumberWithFraction::new(number, 0, 1000),
                timestamp: 1000 + number,
                parent_hash: parent_hash.clone(),
            };
            if Some(number) != skip {
                headers.insert(hash.clone(), fields);
            }
            parent_hash = hash;
            let mut raw = [0u8; 32];
            raw[..8].copy_from_slice(&(number + 1).to_le_bytes());
            hash = Byte32::from_slice(&raw).expect("32 bytes");
        }
        Self {
            headers,
            last: parent_hash,
        }
    }
}

impl HeaderFieldsProvider for ChainProvider {
    fn get_header_fields(&self, hash: &Byte32) -> Option<HeaderFields> {
        self.headers.get(hash).map(|fields| HeaderFields {
            hash: fields.hash.clone(),
            number: fields.number,
            epoch: fields.epoch,
            timestamp: fields.timestamp,
            parent_hash: fields.parent_hash.clone(),
        })
    }
}

#[test]
fn median_time_walks_the_ancestor_chain() {
    let provider = ChainProvider::new(100, None);
    // Timestamps 1000..=1099, the 11 samples ending at 1099 are 1089..=1099.
    assert_eq!(provider.block_median_time(&provider.last, 11), Some(1094));
}

// A header built on the descendant of an expired orphan points at a header the node no longer
// has: the walk must report it instead of panicking.
#[test]
fn median_time_reports_a_missing_ancestor() {
    let provider = ChainProvider::new(100, Some(89));
    assert_eq!(provider.block_median_time(&provider.last, 11), None);
}
