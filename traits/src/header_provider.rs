use ckb_types::{
    core::{BlockNumber, EpochNumberWithFraction, HeaderView},
    packed::Byte32,
};

/// Trait for header storage
pub trait HeaderProvider {
    /// Get the header of the given block hash
    fn get_header(&self, hash: &Byte32) -> Option<HeaderView>;
}

/// A compact representation of header fields, used for header verification and median time calculation
pub struct HeaderFields {
    /// Block hash
    pub hash: Byte32,
    /// Block number
    pub number: BlockNumber,
    /// Block epoch
    pub epoch: EpochNumberWithFraction,
    /// Block timestamp
    pub timestamp: u64,
    /// Block parent hash
    pub parent_hash: Byte32,
}

/// Trait for header fields storage
pub trait HeaderFieldsProvider {
    /// Get the header fields of the given block hash
    fn get_header_fields(&self, hash: &Byte32) -> Option<HeaderFields>;

    /// Get past block median time, **including the timestamp of the given one**
    ///
    /// Returns `None` when the walk runs past a header this provider does not know. The header
    /// map is bounded and a peer can build on a header that was already dropped (for example the
    /// descendant of an expired orphan), so an incomplete ancestor chain is reachable input, not
    /// a programming error: callers must report the header as temporarily unverifiable instead of
    /// panicking, and never treat the missing data as proof that the header is invalid.
    fn block_median_time(&self, block_hash: &Byte32, median_block_count: usize) -> Option<u64> {
        let mut timestamps: Vec<u64> = Vec::with_capacity(median_block_count);
        let mut block_hash = block_hash.clone();
        for _ in 0..median_block_count {
            let header_fields = self.get_header_fields(&block_hash)?;
            timestamps.push(header_fields.timestamp);
            block_hash = header_fields.parent_hash;

            if header_fields.number == 0 {
                break;
            }
        }

        // return greater one if count is even.
        timestamps.sort_unstable();
        Some(timestamps[timestamps.len() >> 1])
    }
}

#[cfg(test)]
mod tests {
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
}
