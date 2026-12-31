use super::*;
use ckb_types::{bytes::Bytes, core::TransactionBuilder};

#[test]
fn cache_key_distinguishes_transactions_with_different_witnesses() {
    let tx = TransactionBuilder::default().build();
    let cousin = tx.as_advanced_builder().witness(Bytes::new()).build();

    assert_eq!(tx.hash(), cousin.hash());
    assert_ne!(tx.witness_hash(), cousin.witness_hash());

    let cached_cycles = CachedScriptCycles::new(42);
    let tx_key = VerifyCacheKey::from(&tx);
    let cousin_key = VerifyCacheKey::from(&cousin);

    let mut cache = init_cache();
    cache.put(tx_key.clone(), cached_cycles);
    assert_eq!(cache.get_by_wtx_hash(&tx_key), Some(&cached_cycles));
    assert_eq!(cache.get_by_wtx_hash(&cousin_key), None);

    let fetched_cache = FetchedTxVerificationCache::from([(tx_key.clone(), cached_cycles)]);
    assert_eq!(fetched_cache.get_by_wtx_hash(&tx_key), Some(&cached_cycles));
    assert_eq!(fetched_cache.get_by_wtx_hash(&cousin_key), None);
}
