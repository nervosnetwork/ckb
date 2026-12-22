use super::*;
use crate::util::HashKeyBuildHasher;
use std::collections::HashSet;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

impl Source {
    pub(in crate::authority) fn verification_time_limit(
        self,
        config: &ckb_app_config::TxPoolConfig,
    ) -> Option<Duration> {
        self.verification_time_limit_for_groups(config, || 1)
    }
}

impl Entry {
    pub(in crate::authority) fn with_phase(&self, phase: Phase) -> Arc<Self> {
        self.try_with_phase(phase)
            .expect("test owner phase transition fits arithmetic")
    }

    pub(in crate::authority) fn with_source(&self, source: Source) -> Arc<Self> {
        Self::try_new(
            Arc::clone(&self.transaction),
            self.arrival,
            source,
            self.phase.clone(),
        )
        .expect("test owner source transition fits arithmetic")
    }

    pub(in crate::authority) fn with_source_and_phase(
        &self,
        source: Source,
        phase: Phase,
    ) -> Arc<Self> {
        Self::try_new(Arc::clone(&self.transaction), self.arrival, source, phase)
            .expect("test owner transition fits arithmetic")
    }
}

#[test]
fn out_point_build_hasher_spreads_same_tx_indices_and_distinct_txs() {
    let tx_hash = Byte32::new([0x5a; 32]);
    let hasher = HashKeyBuildHasher::default();
    let mut hashes = HashSet::new();
    for idx in 0..1024u32 {
        let key = OutPointKey::from_out_point(&OutPoint::new(tx_hash.clone(), idx));
        assert!(hashes.insert(hasher.hash_one(key)));
    }
    let mut prefix_hashes = HashSet::new();
    for byte in 0..8 {
        let mut h = [0u8; 32];
        h[byte] = 1;
        let key = OutPointKey::from_parts(h, 0);
        assert!(prefix_hashes.insert(hasher.hash_one(key)));
    }
}

#[test]
fn out_point_key_round_trips_and_spreads_same_tx_indices() {
    let tx_hash = Byte32::new([0x5a; 32]);
    let mut hashes = HashSet::new();
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    for idx in 0..1024u32 {
        let point = OutPoint::new(tx_hash.clone(), idx);
        let key = OutPointKey::from_out_point(&point);
        assert_eq!(key.tx_hash(), &[0x5a; 32]);
        assert_eq!(key.index(), idx);
        assert_eq!(key.to_out_point(), point);
        assert!(hashes.insert(hasher.hash_one(key)));
    }
}

#[test]
fn out_point_identity_covers_the_entire_transaction_hash() {
    let state = BuildHasherDefault::<DefaultHasher>::default();
    let mut ids = HashSet::new();
    for byte in 0..32 {
        let mut hash = [0; 32];
        hash[byte] = 1;
        let point = OutPointKey::from_parts(hash, 5);
        assert!(ids.insert(state.hash_one(point)));
    }
}
