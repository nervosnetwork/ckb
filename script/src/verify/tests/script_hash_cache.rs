use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_db::RocksDB;
use ckb_db_schema::COLUMNS;
use ckb_store::{ChainDB, data_loader_wrapper::AsDataLoader};
use ckb_types::{
    core::{HeaderView, TransactionBuilder, cell::ResolvedTransaction},
    packed::CellOutput,
};
use std::sync::Arc;
use tempfile::TempDir;

use crate::{
    syscalls::generator::generate_ckb_syscalls, types::SyscallProvider,
    verify::TransactionScriptsVerifier, verify_env::TxVerifyEnv,
};

/// The verifier with the default CKB syscalls shares one script hash cache between
/// the schedulers of all script groups, a custom generator is used as is.
#[test]
fn default_verifier_uses_script_hash_cache() {
    let tmp_dir = TempDir::new().unwrap();
    let store = Arc::new(ChainDB::new(
        RocksDB::open_in(&tmp_dir, COLUMNS),
        Default::default(),
    ));
    let consensus = Arc::new(ConsensusBuilder::default().build());
    let tx_env = Arc::new(TxVerifyEnv::new_commit(
        &HeaderView::new_advanced_builder().build(),
    ));
    let rtx = Arc::new(ResolvedTransaction {
        transaction: TransactionBuilder::default()
            .output(CellOutput::default())
            .output_data(ckb_types::packed::Bytes::default())
            .build(),
        resolved_cell_deps: vec![],
        resolved_inputs: vec![],
        resolved_dep_groups: vec![],
    });

    let verifier = TransactionScriptsVerifier::new(
        Arc::clone(&rtx),
        store.as_data_loader(),
        Arc::clone(&consensus),
        Arc::clone(&tx_env),
    );
    match (
        &verifier.syscall_provider,
        &verifier.syscall_provider.clone(),
    ) {
        (SyscallProvider::Cached(_, cache), SyscallProvider::Cached(_, cloned)) => {
            assert_eq!(cache.outputs.len(), 1);
            assert!(Arc::ptr_eq(cache, cloned));
        }
        _ => panic!("the default verifier must use the script hash cache"),
    }

    let custom: TransactionScriptsVerifier<_> = TransactionScriptsVerifier::new_with_generator(
        rtx,
        store.as_data_loader(),
        consensus,
        tx_env,
        generate_ckb_syscalls,
        Arc::new(|_, _| {}),
    );
    assert!(matches!(
        custom.syscall_provider,
        SyscallProvider::Custom(_)
    ));
}
