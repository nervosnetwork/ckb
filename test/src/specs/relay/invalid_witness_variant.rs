use crate::utils::{build_relay_tx_hashes, build_relay_txs, wait_until};
use crate::{Net, Node, Spec};
use ckb_app_config::BlockAssemblerConfig;
use ckb_chain_spec::{OUTPUT_INDEX_SECP256K1_BLAKE160_SIGHASH_ALL, build_genesis_type_id_script};
use ckb_crypto::secp::{Generator, Privkey};
use ckb_hash::{blake2b_256, new_blake2b};
use ckb_jsonrpc_types::JsonBytes;
use ckb_network::SupportProtocols;
use ckb_types::{
    H256,
    bytes::Bytes,
    core::{Capacity, DepType, FeeRate, ScriptHashType, TransactionBuilder, TransactionView},
    packed::{
        self, Byte32, CellDep, CellInput, CellOutput, OutPoint, RelayMessage,
        RelayMessageUnionReader, WitnessArgs,
    },
    prelude::*,
};

/// A requested peer answers with the right raw tx but an invalid witness. The node marks `tx.hash()`
/// (which excludes witnesses) as known on receipt, so after banning the peer it must forget the hash
/// and refetch the tx from other announcers, otherwise the valid witness variant is suppressed.
pub struct RelayInvalidWitnessVariant {
    privkey: Privkey,
    lock_arg: Bytes,
}

impl Default for RelayInvalidWitnessVariant {
    fn default() -> Self {
        let privkey = Generator::non_crypto_safe_prng(363).gen_privkey();
        let pubkey_data = privkey.pubkey().expect("Get pubkey failed").serialize();
        let lock_arg = Bytes::from(blake2b_256(pubkey_data)[0..20].to_vec());
        RelayInvalidWitnessVariant { privkey, lock_arg }
    }
}

fn secp_code_hash() -> H256 {
    build_genesis_type_id_script(OUTPUT_INDEX_SECP256K1_BLAKE160_SIGHASH_ALL)
        .calc_script_hash()
        .into()
}

impl RelayInvalidWitnessVariant {
    // Spend the tip cellbase (paid to our secp lock) and sign it; returns (valid, invalid) variants
    // sharing the same `tx.hash()` and differing only in witness.
    fn build_variants(&self, node: &Node) -> (TransactionView, TransactionView) {
        let output_capacity = |_: Capacity| Capacity::shannons(100_0000_0000);
        let (valid, sign) = signed_tx(&self.privkey, node, output_capacity);
        // Well-formed signature over the wrong message: fails the secp lock script.
        let invalid = valid
            .as_advanced_builder()
            .set_witnesses(vec![sign(&H256::from([1u8; 32]))])
            .build();
        assert_eq!(valid.hash(), invalid.hash());
        assert_ne!(valid.witness_hash(), invalid.witness_hash());
        (valid, invalid)
    }
}

// Spend the tip cellbase (paid to the secp lock of `privkey`) to an output of
// `output_capacity(input_capacity)`, and sign it. Also returns a function signing a message
// into a witness of the same size as the valid one.
fn signed_tx(
    privkey: &Privkey,
    node: &Node,
    output_capacity: impl Fn(Capacity) -> Capacity,
) -> (TransactionView, impl Fn(&H256) -> packed::Bytes) {
    {
        let cell_dep = CellDep::new_builder()
            .out_point(OutPoint::new(node.dep_group_tx_hash(), 0))
            .dep_type(DepType::DepGroup)
            .build();
        let cellbase = node.get_tip_block().transactions()[0].clone();
        let cellbase_hash = cellbase.hash();
        let input_capacity: Capacity = cellbase.outputs().get(0).unwrap().capacity().into();
        let output = CellOutput::new_builder()
            .capacity(output_capacity(input_capacity))
            .lock(node.always_success_script())
            .build();
        let tx = TransactionBuilder::default()
            .cell_dep(cell_dep)
            .input(CellInput::new(OutPoint::new(cellbase_hash, 0), 0))
            .output(output)
            .output_data(Bytes::new())
            .build();

        let placeholder = WitnessArgs::new_builder()
            .lock(Some(Bytes::from(vec![0u8; 65])))
            .build();
        let witness_len = placeholder.as_slice().len() as u64;
        let message = {
            let mut hasher = new_blake2b();
            hasher.update(tx.hash().as_slice());
            hasher.update(&witness_len.to_le_bytes());
            hasher.update(placeholder.as_slice());
            let mut buf = [0u8; 32];
            hasher.finalize(&mut buf);
            H256::from(buf)
        };
        let privkey = privkey.clone();
        let sign = move |msg: &H256| {
            let sig = privkey.sign_recoverable(msg).expect("sign");
            placeholder
                .clone()
                .as_builder()
                .lock(Some(Bytes::from(sig.serialize())))
                .build()
                .as_bytes()
                .pack()
        };
        let valid = tx.as_advanced_builder().witness(sign(&message)).build();
        (valid, sign)
    }
}

fn wait_get_relay_txs_containing(net: &Net, node: &Node, hash: &Byte32) -> bool {
    let hash = hash.clone();
    net.should_receive(node, move |data| {
        RelayMessage::from_slice(data)
            .ok()
            .and_then(|message| match message.as_reader().to_enum() {
                RelayMessageUnionReader::GetRelayTransactions(reader) => {
                    Some(reader.tx_hashes().iter().any(|h| h.to_entity() == hash))
                }
                _ => None,
            })
            .unwrap_or(false)
    })
}

fn in_pool(node: &Node, tx: &TransactionView) -> bool {
    node.rpc_client()
        .get_transaction(tx.hash())
        .transaction
        .is_some()
}

impl Spec for RelayInvalidWitnessVariant {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node = &nodes[0];
        node.mine(20);
        let (valid, invalid) = self.build_variants(node);
        node.mine(1);
        let (bundled, _) = self.build_variants(node);
        node.mine(3);
        let cycles = |tx: &TransactionView| -> u64 {
            node.rpc_client()
                .estimate_cycles(tx.data().into())
                .cycles
                .into()
        };
        let new_net = || {
            let mut net = Net::new(
                self.name(),
                node.consensus(),
                vec![SupportProtocols::Sync, SupportProtocols::RelayV3],
            );
            net.connect(node);
            net
        };
        let attacker = new_net();
        let honest = new_net();
        let hashes = [valid.hash(), bundled.hash()];

        // The attacker announces first and becomes the requested peer, the honest peer is a fallback.
        attacker.send(
            node,
            SupportProtocols::RelayV3,
            build_relay_tx_hashes(&hashes),
        );
        assert!(
            wait_get_relay_txs_containing(&attacker, node, &valid.hash()),
            "node should request the txs from the attacker"
        );
        honest.send(
            node,
            SupportProtocols::RelayV3,
            build_relay_tx_hashes(&hashes),
        );

        // The attacker answers with a genuine tx and the invalid witness variant of the other one.
        attacker.send(
            node,
            SupportProtocols::RelayV3,
            build_relay_txs(&[
                (bundled.clone(), cycles(&bundled)),
                (invalid.clone(), cycles(&valid)),
            ]),
        );
        assert!(
            wait_until(20, || !node.rpc_client().get_banned_addresses().is_empty()),
            "attacker should be banned"
        );
        assert!(!in_pool(node, &invalid));

        // The node should forget the discarded body and refetch it from the honest peer.
        assert!(
            wait_get_relay_txs_containing(&honest, node, &valid.hash()),
            "node should refetch the valid witness variant from the honest peer"
        );
        honest.send(
            node,
            SupportProtocols::RelayV3,
            build_relay_txs(&[
                (valid.clone(), cycles(&valid)),
                (bundled.clone(), cycles(&bundled)),
            ]),
        );
        assert!(
            wait_until(20, || in_pool(node, &valid) && in_pool(node, &bundled)),
            "both txs should enter the pool"
        );
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.block_assembler = Some(block_assembler_config(&self.lock_arg));
    }
}

fn block_assembler_config(lock_arg: &Bytes) -> BlockAssemblerConfig {
    BlockAssemblerConfig {
        code_hash: secp_code_hash(),
        hash_type: ScriptHashType::Type.into(),
        args: JsonBytes::from_bytes(lock_arg.clone()),
        message: Default::default(),
        use_binary_version_as_message_prefix: false,
        binary_version: "TEST".to_string(),
        update_interval_millis: 0,
        notify: vec![],
        notify_scripts: vec![],
        notify_timeout_millis: 800,
        notify_auth_token: None,
    }
}

/// A requested peer answers with the right raw tx but a large witness. The fee only depends on the
/// raw tx while the minimum fee depends on the size including witnesses, so this variant is
/// rejected with `LowFeeRate` although the variant with a small witness pays enough. The node must
/// ask the other announcers for the tx again.
pub struct RelayLowFeeRateWitnessVariant {
    privkey: Privkey,
    lock_arg: Bytes,
}

impl Default for RelayLowFeeRateWitnessVariant {
    fn default() -> Self {
        let privkey = Generator::non_crypto_safe_prng(364).gen_privkey();
        let pubkey_data = privkey.pubkey().expect("Get pubkey failed").serialize();
        let lock_arg = Bytes::from(blake2b_256(pubkey_data)[0..20].to_vec());
        RelayLowFeeRateWitnessVariant { privkey, lock_arg }
    }
}

// Enough for a tx with a small witness at a min fee rate of 1000 shannons/KB, but not for one
// with a 100 KB witness
const MIN_FEE_RATE: u64 = 1_000;
const LOW_FEE: u64 = 10_000;
const LARGE_WITNESS_BYTES: usize = 100 * 1024;

impl Spec for RelayLowFeeRateWitnessVariant {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node = &nodes[0];
        node.mine(20);
        let (valid, _) = signed_tx(&self.privkey, node, |input| {
            input.safe_sub(LOW_FEE).expect("enough capacity")
        });
        let large = valid
            .as_advanced_builder()
            .set_witnesses(vec![Bytes::from(vec![0u8; LARGE_WITNESS_BYTES]).pack()])
            .build();
        assert_eq!(valid.hash(), large.hash());
        node.mine(3);
        let cycles: u64 = node
            .rpc_client()
            .estimate_cycles(valid.data().into())
            .cycles
            .into();
        let new_net = || {
            let mut net = Net::new(
                self.name(),
                node.consensus(),
                vec![SupportProtocols::Sync, SupportProtocols::RelayV3],
            );
            net.connect(node);
            net
        };
        let attacker = new_net();
        let honest = new_net();
        let hashes = [valid.hash()];

        // The attacker announces first and becomes the requested peer, the honest peer is a fallback.
        attacker.send(
            node,
            SupportProtocols::RelayV3,
            build_relay_tx_hashes(&hashes),
        );
        assert!(
            wait_get_relay_txs_containing(&attacker, node, &valid.hash()),
            "node should request the tx from the attacker"
        );
        honest.send(
            node,
            SupportProtocols::RelayV3,
            build_relay_tx_hashes(&hashes),
        );

        // The large witness variant is rejected for its fee rate, the attacker is not banned.
        attacker.send(
            node,
            SupportProtocols::RelayV3,
            build_relay_txs(&[(large.clone(), cycles)]),
        );
        assert!(
            wait_get_relay_txs_containing(&honest, node, &valid.hash()),
            "node should refetch the tx from the honest peer"
        );
        assert!(!in_pool(node, &large));
        assert!(node.rpc_client().get_banned_addresses().is_empty());

        honest.send(
            node,
            SupportProtocols::RelayV3,
            build_relay_txs(&[(valid.clone(), cycles)]),
        );
        assert!(
            wait_until(20, || in_pool(node, &valid)),
            "the valid witness variant should enter the pool"
        );
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.block_assembler = Some(block_assembler_config(&self.lock_arg));
        config.tx_pool.min_fee_rate = FeeRate::from_u64(MIN_FEE_RATE);
    }
}
