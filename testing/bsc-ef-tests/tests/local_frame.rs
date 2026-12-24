//! Direct EIP-8141 build and independent Parlia import on a synthetic local chain.
//! The child process receives only the genesis and sealed block bytes.
use alloy_consensus::{proofs, Transaction, TxEip8141, TxReceipt};
use alloy_eips::eip8141::{Frame, FrameLimits, FrameMode, FrameStatus, SECP256K1_VERIFIER};
use alloy_primitives::{address, hex, Address, Sealable, B256, U256};
use reth_bsc::{
    chainspec::BscChainSpec,
    consensus::{
        parlia::{util::calculate_difficulty, Parlia, Snapshot, SnapshotProvider},
        SYSTEM_ADDRESS,
    },
    node::{
        evm::config::{BscEvmConfig, BscExecutionMode, BscNextBlockEnvAttributes},
        miner::{config::keystore, signer::init_global_signer, util::finalize_new_header},
        BscNode,
    },
    BscBlock,
};
use reth_chainspec::EthChainSpec;
use reth_db_common::init::init_genesis;
use reth_ethereum_primitives::TransactionSigned;
use reth_evm::{
    database::StateProviderDatabase,
    execute::{BlockBuilder, Executor},
    BlockExecutionError, BlockExecutor, BlockValidationError, ConfigureEvm, Evm,
    NextBlockEnvAttributes,
};
use reth_primitives_traits::{SealedBlock, SealedHeader, SignerRecoverable};
use reth_provider::{
    test_utils::create_test_provider_factory_with_node_types, AccountReader, BlockWriter,
    DBProvider, DatabaseProviderFactory, EvmStateProviderAdapter, ExecutionOutcome,
    ReceiptProvider, StateRootProvider, StaticFileProviderFactory, StaticFileWriter, TrieWriter,
};
use reth_trie::{HashedPostState, KeccakKeyHasher};
use serde_json::json;
use std::{
    collections::HashMap,
    process::Command,
    sync::{Arc, RwLock},
};

/// In-memory [`SnapshotProvider`] for the harness. The BSC executor reads the parent snapshot from
/// the global provider during pre/post-execution, so the harness publishes this one.
#[derive(Default)]
struct MockSnapshotProvider {
    snaps: RwLock<HashMap<B256, Snapshot>>,
}

impl SnapshotProvider for MockSnapshotProvider {
    fn snapshot_by_hash(&self, hash: &B256) -> Option<Snapshot> {
        self.snaps.read().unwrap().get(hash).cloned()
    }
    fn insert(&self, snapshot: Snapshot) {
        self.snaps.write().unwrap().insert(snapshot.block_hash, snapshot);
    }
}

/// Build the genesis snapshot (validator set) for a signable chain spec.
fn genesis_snapshot(chain_spec: Arc<BscChainSpec>) -> Snapshot {
    let parlia = Parlia::new(chain_spec.clone(), 200);
    let header = chain_spec.genesis_header();
    let info = parlia.parse_validators_from_header(header, 200).expect("parse genesis validators");
    Snapshot::new(info.consensus_addrs, 0, header.hash_slow(), 200, info.vote_addrs)
}

const RECIPIENT: Address = Address::repeat_byte(0x42);
const DEPOSIT: Address = address!("0000000000000000000000000000000000001000");
const BALANCE: u64 = 1_000_000_000;
const VALUE: u64 = 12345;
const PRICE: u64 = 3;
const CHAIN_ID: u64 = 8_141_001;
const REPLAY: &str = "BSC_FRAME_TEST_REPLAY";

fn signed_transfer(to: Address) -> TxEip8141 {
    // Public, deterministic test vector. No network or keystore access.
    let key = keystore::load_private_key_from_hex(&"07".repeat(32)).unwrap();
    let sender = keystore::get_validator_address(&key);
    let mut claim = vec![32, 32];
    claim.extend_from_slice(sender.into_word().as_slice());
    claim.extend_from_slice(B256::ZERO.as_slice());
    let witness = claim.len();
    // The signing hash includes witness length and excludes witness bytes.
    claim.resize(witness + 65, 0);
    let mut tx = TxEip8141 {
        chain_id: CHAIN_ID,
        sender,
        nonce_keys: Some(vec![]),
        frames: vec![
            Frame {
                mode: FrameMode::Proof,
                target: SECP256K1_VERIFIER.into(),
                data: claim.clone().into(),
                limits: FrameLimits { execution: 20_000, state: 0 },
                ..Default::default()
            },
            Frame {
                mode: FrameMode::Verify,
                target: sender.into(),
                flags: 3,
                limits: FrameLimits { execution: 100_000, state: 300_000 },
                ..Default::default()
            },
            Frame {
                mode: FrameMode::Sender,
                target: to.into(),
                value: U256::from(VALUE),
                limits: FrameLimits { execution: 100_000, state: 300_000 },
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    tx.fees.max_priority_fee_per_gas = U256::from(PRICE);
    tx.fees.max_fee = U256::from(10_000_000);
    let hash = tx.signature_hash();
    let (signature, recovery) = key.sign_prehash_recoverable(hash.as_slice()).unwrap();
    claim[witness] = recovery.to_byte();
    claim[witness + 1..].copy_from_slice(&signature.to_bytes());
    tx.frames[0].data = claim.into();
    assert_eq!(tx.signature_hash(), hash);
    tx
}

fn local_genesis() -> String {
    let key = B256::repeat_byte(9);
    init_global_signer(key).unwrap();
    let validator = keystore::get_validator_address(
        &keystore::load_private_key_from_hex(&hex::encode(key)).unwrap(),
    );
    let sender = signed_transfer(RECIPIENT).sender;
    json!({
        "config": {
            "chainId": CHAIN_ID,
            "parlia": {},
            "londonBlock": 0,
            "keplerTime": 0,
            "experimentalFrameTime": 6,
        },
        "gasLimit": "0x2625a00",
        "timestamp": "0x0",
        "baseFeePerGas": "0x0",
        "extraData": format!("0x{}{}{}", "00".repeat(32), hex::encode(validator), "00".repeat(65)),
        "alloc": {
            (validator.to_string()): {"balance": "0x21e19e0c9bab2400000"},
            (sender.to_string()): {"balance": format!("0x{BALANCE:x}")},
        }
    })
    .to_string()
}

fn check_frame<'a>(
    builder: &mut impl BlockBuilder<Executor = reth_evm::BlockExecutorFor<'a, BscEvmConfig>>,
    validator: Address,
    block_gas_limit: u64,
    activated: bool,
) {
    let tx = signed_transfer(RECIPIENT);
    let sender = tx.sender;
    let max_cost = U256::from(tx.calculate_gas_limit()) * U256::from(PRICE);
    let recover =
        |tx: TxEip8141| TransactionSigned::Eip8141(tx.seal_slow()).try_into_recovered().unwrap();
    if !activated {
        let err = builder.execute_transaction(recover(tx)).unwrap_err();
        assert!(matches!(
            err,
            BlockExecutionError::Validation(BlockValidationError::InvalidTx { .. })
        ));
        assert!(err.to_string().ends_with("unsupported transaction type 0x06"), "{err}");
        assert!(builder.executor().receipts().is_empty());
    } else {
        let mut oversized = tx.clone();
        oversized.frames[2].limits.state = 20_000_000;
        let limit = oversized.calculate_gas_limit();
        assert!(limit < block_gas_limit);
        let err = builder.execute_transaction(recover(oversized)).unwrap_err();
        let BlockExecutionError::Validation(
            BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit,
                block_available_gas,
            },
        ) = err
        else {
            panic!("unexpected gas error: {err}")
        };
        assert_eq!(transaction_gas_limit, limit);
        assert_eq!(block_available_gas, 20_000_000);
        let err = builder.execute_transaction(recover(signed_transfer(DEPOSIT))).unwrap_err();
        assert!(err.to_string().ends_with("unsupported transaction type 0x06"), "{err}");
        let mut blob = tx.clone();
        blob.blob_versioned_hashes.push(B256::repeat_byte(1));
        let err = builder.execute_transaction(recover(blob)).unwrap_err();
        assert!(err.to_string().ends_with("unsupported transaction type 0x06"), "{err}");
        let native = reth_evm::FromRecoveredTx::from_recovered_tx(recover(tx.clone()));
        let err = builder.evm_mut().transact_system_transaction(&native).unwrap_err();
        assert!(err.to_string().ends_with("unsupported transaction type 0x06"), "{err}");
        let prefix = builder.evm_mut().inner.validate_frame_prefix(&native, 2).unwrap();
        assert!(prefix.sender_approved);
        assert_eq!(prefix.payer, sender);
        assert_eq!(prefix.max_cost, max_cost);
        let mut bad = tx.clone();
        bad.frames[2].value += U256::ONE;
        let err = builder.execute_transaction(recover(bad)).unwrap_err();
        assert!(err.to_string().ends_with("EIP-8141 proof frame failed"), "{err}");
        assert!(builder.executor().receipts().is_empty());
        let before = builder.evm_mut().account_info(&sender).unwrap().unwrap();
        assert_eq!((before.nonce, before.balance), (0, U256::from(BALANCE)));
        let beneficiary_before =
            builder.evm_mut().account_info(&validator).unwrap().unwrap().balance;
        builder
            .execute_transaction_with_result_closure(recover(tx), |out| {
                let result = &out.inner.result;
                let frame = result.frame.as_ref().unwrap();
                assert_eq!(frame.payer, sender);
                assert_eq!(frame.precharge, max_cost);
                assert!(!out.is_system);
                assert_eq!(out.lane_type, reth_bsc::consensus::payment_lane::LaneType::GeneralLane);
            })
            .expect("execute signed frame");
        let fee =
            U256::from(builder.executor().receipts()[0].cumulative_gas_used()) * U256::from(PRICE);
        assert!(fee > U256::ZERO && fee < max_cost);
        assert_eq!(builder.evm_mut().account_info(&SYSTEM_ADDRESS).unwrap().unwrap().balance, fee);
        assert_eq!(
            builder.evm_mut().account_info(&validator).unwrap().unwrap().balance,
            beneficiary_before
        );
        eprintln!("escrow {max_cost}, refund {}", max_cost - fee);
    }
}

fn check_frame_receipt(
    txs: &[TransactionSigned],
    receipts: &[reth_ethereum_primitives::Receipt],
    sender: Address,
    gas: u64,
) {
    let receipt = receipts[0].as_eip8141().unwrap();

    assert_eq!(receipt.frame_receipts.len(), 3);
    assert_eq!(receipt.cumulative_gas_used, 227_693);
    assert_eq!(gas, 411_293);
    assert_eq!(receipt.frame_receipts[2].logs.len(), 1);

    for frame in &receipt.frame_receipts {
        assert_eq!(frame.status, FrameStatus::Success);
    }
    assert_eq!(txs.len(), 2);
    assert_eq!(txs[1].to(), Some(DEPOSIT));
    assert!(receipts[1].status());
    let fee = U256::from(receipt.cumulative_gas_used) * U256::from(PRICE);
    assert_eq!(txs[1].value(), fee);

    assert_eq!(receipt.payer, sender);
}

#[test]
fn sender_paid_frame() {
    let replay = std::env::var_os(REPLAY);
    let (genesis, mut blocks): (String, Vec<String>) = if let Some(data) = &replay {
        serde_json::from_str(data.to_str().unwrap()).unwrap()
    } else {
        (local_genesis(), Vec::new())
    };
    let chain_spec = reth_bsc::chainspec::parser::parse_genesis_json(&genesis).unwrap();
    let validator = Address::from_slice(&chain_spec.genesis_header().extra_data[32..52]);
    let factory = create_test_provider_factory_with_node_types::<BscNode>(chain_spec.clone());
    init_genesis(&factory).expect("init genesis");
    let mut parent =
        SealedHeader::new(chain_spec.genesis_header().clone(), chain_spec.genesis_hash());
    let mut parent_snap = genesis_snapshot(chain_spec.clone());
    let snapshot_provider: Arc<dyn SnapshotProvider + Send + Sync> =
        Arc::new(MockSnapshotProvider::default());
    snapshot_provider.insert(parent_snap.clone());
    assert!(reth_bsc::shared::set_snapshot_provider(snapshot_provider.clone()).is_ok());
    let headers = Arc::new(reth_provider::test_utils::MockEthProvider::default());
    assert!(reth_bsc::shared::set_header_provider(headers.clone()).is_ok());
    headers.add_header(parent.hash(), parent.header().clone());
    let parlia = Arc::new(Parlia::new(chain_spec.clone(), 200));
    let evm_config = BscEvmConfig::new(chain_spec.clone());

    for number in 1u64..=2 {
        if replay.is_none() {
            let provider = factory.database_provider_rw().unwrap();
            let state_provider = provider.latest();
            let mut db = StateProviderDatabase::new(EvmStateProviderAdapter(&state_provider));
            let timestamp = parent.timestamp + 3;
            let diff = calculate_difficulty(&parent_snap, validator);
            let attrs = BscNextBlockEnvAttributes {
                inner: NextBlockEnvAttributes {
                    timestamp,
                    suggested_fee_recipient: validator,
                    prev_randao: diff.into(),
                    gas_limit: parent.gas_limit,
                    parent_beacon_block_root: None,
                    withdrawals: None,
                    extra_data: alloy_primitives::Bytes::from(vec![0u8; 32]),
                    slot_number: None,
                },
                mode: BscExecutionMode::Mining,
                milli_remainder: 0,
                validator_cache_sink: None,
                turn_length_sink: None,
                state_root_precomputed_sink: None,
                trie_handle: None,
                finish_diagnostics: None,
                state_root_deadline_ms: None,
                build_control: None,
            };
            let mut builder = evm_config
                .builder_for_next_block(&mut db, &parent, attrs)
                .unwrap_or_else(|e| panic!("builder for block {number}: {e:?}"));
            builder.apply_pre_execution_changes().expect("pre-exec");

            check_frame(&mut builder, validator, parent.gas_limit, number == 2);
            let built = builder.finish(&state_provider, None).expect("build");
            let mut plain = built.block.sealed_block().clone_block();
            finalize_new_header(
                parlia.clone(),
                &parent_snap,
                &parent,
                &mut plain.header,
                &snapshot_provider,
                timestamp * 1000,
                None,
            )
            .expect("seal");

            blocks.push(hex::encode(alloy_rlp::encode(&plain)));
        }
        let raw = hex::decode(&blocks[usize::try_from(number - 1).unwrap()]).unwrap();
        let plain: BscBlock = alloy_rlp::decode_exact(&raw).expect("block RLP");
        assert_eq!(alloy_rlp::encode(&plain), raw, "canonical bytes");
        let h = plain.header.clone();
        assert_eq!(h.number, number);
        assert_eq!(h.parent_hash, parent.hash());
        assert_eq!(h.beneficiary, validator);
        let root = proofs::calculate_transaction_root(&plain.body.transactions);
        assert_eq!(root, h.transactions_root, "transaction root");
        let block = SealedBlock::seal_slow(plain).try_recover().expect("recover senders");
        let snap = parent_snap
            .apply(validator, &h, vec![], None, None, None, chain_spec.as_ref())
            .expect("apply snapshot");
        snapshot_provider.insert(snap.clone());
        headers.add_header(block.hash(), h.clone());
        let provider = factory.database_provider_rw().unwrap();
        let state = provider.latest();
        let exec =
            evm_config.batch_executor(StateProviderDatabase::new(EvmStateProviderAdapter(&state)));
        let output = exec.execute(&block).expect("import");
        let hashed = HashedPostState::from_bundle_state::<KeccakKeyHasher>(output.state.state());
        let (state_root, updates) = state.state_root_with_updates(hashed.clone()).unwrap();
        assert_eq!(state_root, h.state_root, "state root at {number}");
        let receipts = &output.result.receipts;
        let txs = &block.body().transactions;
        assert_eq!(receipts.len(), txs.len());
        let with_bloom = receipts.iter().map(TxReceipt::with_bloom_ref).collect::<Vec<_>>();
        let receipt_root = proofs::calculate_receipt_root(&with_bloom);
        assert_eq!(receipt_root, h.receipts_root, "receipts root");
        let bloom = with_bloom.iter().fold(alloy_primitives::Bloom::ZERO, |b, r| b | r.bloom_ref());
        assert_eq!(bloom, h.logs_bloom, "logs bloom at {number}");
        let gas = output.result.gas_used;
        assert_eq!(gas, h.gas_used);

        assert_eq!(receipts.last().map_or(0, TxReceipt::cumulative_gas_used), gas);
        if number == 2 {
            let TransactionSigned::Eip8141(tx) = &txs[0] else { panic!("missing frame") };
            assert_eq!(block.senders(), &[tx.sender, validator]);
            check_frame_receipt(txs, receipts, tx.sender, gas);
            assert_ne!(bloom, alloy_primitives::Bloom::ZERO);
            eprintln!(
                "block {} frame {} gas {} total {} state {} receipts {}",
                block.hash(),
                tx.hash(),
                receipts[0].cumulative_gas_used(),
                gas,
                state_root,
                receipt_root,
            );
        }
        let expected = receipts.clone();
        drop(state);
        let hash = block.hash();
        provider
            .append_blocks_with_state(
                vec![block],
                &ExecutionOutcome::single(number, output),
                hashed.into_sorted(),
            )
            .unwrap();
        provider.write_trie_updates(updates).unwrap();
        provider.static_file_provider().commit().unwrap();
        provider.commit().unwrap();

        if number == 2 {
            let provider = factory.database_provider_ro().unwrap();
            assert_eq!(provider.receipts_by_block(number.into()).unwrap().unwrap(), expected);
            let state = provider.latest();
            let receipt = expected[0].as_eip8141().unwrap();
            let account = |a| state.basic_account(&a).unwrap().unwrap_or_default();
            let fee = U256::from(receipt.cumulative_gas_used) * U256::from(PRICE);
            assert_eq!(account(receipt.payer).nonce, 1);
            assert_eq!(account(receipt.payer).balance, U256::from(BALANCE - VALUE) - fee);
            assert_eq!(account(RECIPIENT).balance, U256::from(VALUE));
            assert_eq!(account(SYSTEM_ADDRESS).balance, U256::ZERO);
            assert_eq!(account(DEPOSIT).balance, fee);
        }
        parent = SealedHeader::new(h, hash);
        parent_snap = snap;
    }
    if replay.is_none() {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "sender_paid_frame", "--nocapture"])
            .env(REPLAY, serde_json::to_string(&(genesis, blocks)).unwrap())
            .output()
            .unwrap();
        eprintln!("{}", String::from_utf8_lossy(&child.stderr));
        assert!(
            child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed")
        );
    }
}
