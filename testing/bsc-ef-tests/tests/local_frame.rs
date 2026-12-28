//! Direct EIP-8141 build and independent Parlia import on a synthetic local chain.
//! Each child imports the sealed bytes with the supplied genesis and checks its case.

#[path = "local_frame/fixtures.rs"]
mod fixtures;
#[cfg(all(unix, feature = "frame-bench"))]
#[path = "local_frame/performance.rs"]
mod performance;
#[path = "local_frame/rpc.rs"]
mod rpc;

use alloy_consensus::{proofs, Transaction, TxEip8141, TxReceipt};
use alloy_eips::{eip2718::Encodable2718, eip8141::FrameStatus};
use alloy_primitives::{address, hex, Address, Sealable, B256, U256};
use fixtures::{local_genesis, sign, Case, EC, PQ};
use reth_bsc::{
    chainspec::BscChainSpec,
    consensus::{
        parlia::{util::calculate_difficulty, Parlia, Snapshot, SnapshotProvider},
        SYSTEM_ADDRESS,
    },
    node::{
        evm::config::{BscEvmConfig, BscExecutionMode, BscNextBlockEnvAttributes},
        miner::{signer::init_global_signer, util::finalize_new_header},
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
const REPLAY: &str = "BSC_FRAME_TEST_REPLAY";

fn recover(tx: TxEip8141) -> reth_primitives_traits::Recovered<TransactionSigned> {
    TransactionSigned::Eip8141(tx.seal_slow()).try_into_recovered().unwrap()
}

fn check_rejections<'a>(
    builder: &mut impl BlockBuilder<Executor = reth_evm::BlockExecutorFor<'a, BscEvmConfig>>,
    tx: &TxEip8141,
    block_gas_limit: u64,
    case: Case,
) {
    let mut oversized = tx.clone();
    oversized.frames.last_mut().unwrap().limits.state = 20_000_000;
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

    let mut system = tx.clone();
    system.frames.last_mut().unwrap().target = DEPOSIT.into();
    let err = builder.execute_transaction(recover(system)).unwrap_err();
    assert!(err.to_string().ends_with("unsupported transaction type 0x06"), "{err}");
    let mut blob = tx.clone();
    blob.blob_versioned_hashes.push(B256::repeat_byte(1));
    let err = builder.execute_transaction(recover(blob)).unwrap_err();
    assert!(err.to_string().ends_with("unsupported transaction type 0x06"), "{err}");
    let native = reth_evm::FromRecoveredTx::from_recovered_tx(recover(tx.clone()));
    let err = builder.evm_mut().transact_system_transaction(&native).unwrap_err();
    assert!(err.to_string().ends_with("unsupported transaction type 0x06"), "{err}");
    let mut bad = tx.clone();
    bad.frames.last_mut().unwrap().value += U256::ONE;
    let err = builder.execute_transaction(recover(bad)).unwrap_err();
    assert!(err.to_string().ends_with("EIP-8141 proof frame failed"), "{err}");

    if matches!(case, Case::MinEcdsa | Case::MinLean) {
        // The unmodified transaction must pass both prefix and full execution.
        // Re-sign the smaller budget so only the gas constraint can reject it.
        let mut low = tx.clone();
        low.frames[0].limits.execution -= 1;
        let low = sign(low);
        let native = reth_evm::FromRecoveredTx::from_recovered_tx(recover(low.clone()));
        assert!(builder.evm_mut().inner.validate_frame_prefix(&native, 2).is_err());
        let err = builder.execute_transaction(recover(low)).unwrap_err();
        assert!(err.to_string().ends_with("EIP-8141 proof frame failed"), "{err}");
    }
    if matches!(case, Case::Ecdsa | Case::Lean) {
        // A valid signature alone cannot authorize the other keyed account.
        let mut wrong = tx.clone();
        wrong.sender = if tx.sender == PQ { EC } else { PQ };
        wrong.frames[1].target = wrong.sender.into();
        let other = wrong.sender;
        let err = builder.execute_transaction(recover(sign(wrong))).unwrap_err();
        assert!(err.to_string().ends_with("EIP-8141 VERIFY frame failed"), "{err}");
        let account = builder.evm_mut().account_info(&other).unwrap().unwrap();
        assert_eq!((account.nonce, account.balance), (0, U256::from(BALANCE)));
    }
    if case == Case::Sponsored {
        let err = builder.evm_mut().inner.validate_frame_prefix(&native, 3).unwrap_err();
        assert!(err.to_string().ends_with("EIP-8141 transaction did not approve a payer"), "{err}");
    }
    // Corrupt only the witness. The signing digest remains unchanged.
    for (i, proof) in tx.frames.iter().take_while(|f| f.mode.is_proof()).enumerate() {
        let mut bad = tx.clone();
        let mut data = proof.data.to_vec();
        *data.last_mut().unwrap() ^= 1;
        bad.frames[i].data = data.into();
        assert_eq!(bad.signing_hash_40(), tx.signing_hash_40());
        let err = builder.execute_transaction(recover(bad)).unwrap_err();
        assert!(err.to_string().ends_with("EIP-8141 proof frame failed"), "{err}");
    }
    assert!(builder.executor().receipts().is_empty());
    for address in [RECIPIENT, SYSTEM_ADDRESS] {
        assert!(builder
            .evm_mut()
            .account_info(&address)
            .unwrap()
            .unwrap_or_default()
            .balance
            .is_zero());
    }
}

fn check_frame<'a>(
    builder: &mut impl BlockBuilder<Executor = reth_evm::BlockExecutorFor<'a, BscEvmConfig>>,
    validator: Address,
    block_gas_limit: u64,
    activated: bool,
    case: Case,
    tx: TxEip8141,
) {
    if !activated {
        let err = builder.execute_transaction(recover(tx)).unwrap_err();
        assert!(matches!(
            err,
            BlockExecutionError::Validation(BlockValidationError::InvalidTx { .. })
        ));
        assert!(err.to_string().ends_with("unsupported transaction type 0x06"), "{err}");
        assert!(builder.executor().receipts().is_empty());
        return;
    }
    let previous = builder.executor().receipts().last().map_or(0, TxReceipt::cumulative_gas_used);
    if previous == 0 {
        check_rejections(builder, &tx, block_gas_limit, case);
    }
    let sender = tx.sender;
    let payer = case.payer(sender);
    let max_cost = U256::from(tx.calculate_gas_limit()) * U256::from(PRICE);
    let native = reth_evm::FromRecoveredTx::from_recovered_tx(recover(tx.clone()));
    let end = if payer == sender { 2 } else { 4 };
    let prefix = builder.evm_mut().inner.validate_frame_prefix(&native, end).unwrap();
    assert!(prefix.sender_approved);
    assert_eq!(prefix.payer, payer);
    assert_eq!(prefix.max_cost, max_cost);
    for address in [sender, payer] {
        let before = builder.evm_mut().account_info(&address).unwrap().unwrap();
        assert_eq!((before.nonce, before.balance), (0, U256::from(BALANCE)));
    }
    let beneficiary_before = builder.evm_mut().account_info(&validator).unwrap().unwrap().balance;
    let floor = tx.calculate_calldata_floor();
    builder
        .execute_transaction_with_result_closure(recover(tx), |out| {
            let result = &out.inner.result;
            let frame = result.frame.as_ref().unwrap();
            assert_eq!(frame.payer, payer);
            assert_eq!(frame.precharge, max_cost);
            assert_eq!(result.floor_gas, floor);
            if case == Case::Atomic {
                assert_eq!(frame.rolled_back, [false, false, true, false]);
            }
            assert!(!out.is_system);
            assert_eq!(out.lane_type, reth_bsc::consensus::payment_lane::LaneType::GeneralLane);
            eprintln!(
                "spent {} floor {floor} state {}",
                result.total_gas_spent, result.state_gas_spent
            );
        })
        .expect("execute signed frame");
    let cumulative = builder.executor().receipts().last().unwrap().cumulative_gas_used();
    let fee = U256::from(cumulative - previous) * U256::from(PRICE);
    assert!(fee > U256::ZERO && fee < max_cost);
    assert_eq!(
        builder.evm_mut().account_info(&SYSTEM_ADDRESS).unwrap().unwrap().balance,
        U256::from(cumulative * PRICE)
    );
    assert_eq!(
        builder.evm_mut().account_info(&validator).unwrap().unwrap().balance,
        beneficiary_before
    );
    eprintln!("escrow {max_cost}, refund {}", max_cost - fee);
}

fn check_frame_receipts(
    txs: &[TransactionSigned],
    receipts: &[reth_ethereum_primitives::Receipt],
    case: Case,
    gas: u64,
) {
    let senders = case.senders();
    assert_eq!(txs.len(), senders.len() + 1);
    let mut cumulative = 0;
    for (i, &sender) in senders.iter().enumerate() {
        let TransactionSigned::Eip8141(tx) = &txs[i] else { panic!("missing frame") };
        assert_eq!(tx.sender, sender);
        let receipt = receipts[i].as_eip8141().unwrap();
        assert_eq!(receipt.payer, case.payer(sender));
        assert_eq!(tx.nonce, 0);
        assert_eq!(
            tx.frames[0].resolved_target(sender),
            if sender == PQ {
                alloy_eips::eip8141::LEANSPHINCS_VERIFIER
            } else {
                alloy_eips::eip8141::SECP256K1_VERIFIER
            }
        );
        let frames = &receipt.frame_receipts;
        assert_eq!(frames.len(), tx.frames.len());
        for (j, frame) in frames.iter().enumerate() {
            let last = j + 1 == frames.len();
            let failed = last && case.failed();
            assert_eq!(
                frame.status,
                if failed { FrameStatus::Failure } else { FrameStatus::Success }
            );
            assert_eq!(frame.logs.len(), usize::from(last && !case.failed()));
            if case.failed() {
                assert_eq!(frame.gas_used.state, 0);
            }
        }
        let used = receipt.cumulative_gas_used - cumulative;
        cumulative = receipt.cumulative_gas_used;
        let bytes = txs[i].encoded_2718().len();
        match case {
            Case::Eoa => assert_eq!((used, gas), (227_693, 411_293)),
            Case::Ecdsa | Case::Lean | Case::MinEcdsa | Case::MinLean => {
                assert_eq!(frames.len(), 3);
                let costs = frames
                    .iter()
                    .map(|f| (f.gas_used.execution, f.gas_used.state))
                    .collect::<Vec<_>>();
                assert_eq!(costs, [(case.proof_gas(), 0), (4300, 0), (3000, 183_600)]);
                assert_eq!(tx.frames[2].value, U256::from(VALUE));
                if sender == PQ {
                    assert_eq!((bytes, used), (7002, 532_752));
                    assert_eq!(used, tx.calculate_calldata_floor() + 183_600);
                } else {
                    assert_eq!((bytes, used), (276, 211_893 + case.proof_gas()));
                    assert!(used > tx.calculate_calldata_floor() + 183_600);
                }
            }
            _ => {}
        }
        eprintln!(
            "{case:?} tx {} sender {sender} bytes {bytes} gas {used} payer {}",
            tx.hash(),
            receipt.payer
        );
    }
    let deposit = txs.last().unwrap();
    assert_eq!(deposit.to(), Some(DEPOSIT));
    assert!(receipts.last().unwrap().status());
    assert_eq!(deposit.value(), U256::from(cumulative * PRICE));
}

#[test]
fn sender_paid_frame() {
    // Shared BSC providers are installed once per process. Each case has its
    // own database and imports its sealed blocks again in a fresh process.
    let snapshots: Arc<dyn SnapshotProvider + Send + Sync> =
        Arc::new(MockSnapshotProvider::default());
    assert!(reth_bsc::shared::set_snapshot_provider(snapshots.clone()).is_ok());
    let headers = Arc::new(reth_provider::test_utils::MockEthProvider::default());
    assert!(reth_bsc::shared::set_header_provider(headers.clone()).is_ok());
    if let Some(data) = std::env::var_os(REPLAY) {
        let (case, genesis, blocks): (Case, String, Vec<String>) =
            serde_json::from_str(data.to_str().unwrap()).unwrap();
        assert_eq!(blocks.len(), 2);
        run_chain(case, &genesis, blocks, &snapshots, &headers);
        return;
    }
    init_global_signer(B256::repeat_byte(9)).unwrap();
    run_chain(Case::Eoa, &local_genesis(false), Vec::new(), &snapshots, &headers);
    let genesis = local_genesis(true);
    let mut common_parent = None;
    for case in [
        Case::Ecdsa,
        Case::Lean,
        Case::MinEcdsa,
        Case::MinLean,
        Case::Sponsored,
        Case::Failed,
        Case::Atomic,
        Case::Mixed,
    ] {
        eprintln!("building {case:?}");
        let parent = run_chain(case, &genesis, Vec::new(), &snapshots, &headers);
        assert_eq!(parent, *common_parent.get_or_insert(parent), "different prestate for {case:?}");
    }
}

fn mining_attributes(
    parent: &SealedHeader,
    parent_snap: &Snapshot,
    validator: Address,
) -> BscNextBlockEnvAttributes {
    let timestamp = parent.timestamp + 3;
    let diff = calculate_difficulty(parent_snap, validator);
    BscNextBlockEnvAttributes {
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
    }
}

fn run_chain(
    case: Case,
    genesis: &str,
    mut blocks: Vec<String>,
    snapshot_provider: &Arc<dyn SnapshotProvider + Send + Sync>,
    headers: &reth_provider::test_utils::MockEthProvider,
) -> B256 {
    let replay = !blocks.is_empty();
    let chain_spec = reth_bsc::chainspec::parser::parse_genesis_json(genesis).unwrap();
    let validator = Address::from_slice(&chain_spec.genesis_header().extra_data[32..52]);
    let factory = create_test_provider_factory_with_node_types::<BscNode>(chain_spec.clone());
    init_genesis(&factory).expect("init genesis");
    let mut parent =
        SealedHeader::new(chain_spec.genesis_header().clone(), chain_spec.genesis_hash());
    let mut parent_snap = genesis_snapshot(chain_spec.clone());
    snapshot_provider.insert(parent_snap.clone());
    headers.add_header(parent.hash(), parent.header().clone());
    let parlia = Arc::new(Parlia::new(chain_spec.clone(), 200));
    let evm_config = BscEvmConfig::new(chain_spec.clone());

    let senders = case.senders();
    let signed = if replay {
        Vec::new()
    } else {
        senders.iter().map(|&sender| case.signed(sender)).collect::<Vec<_>>()
    };
    for number in 1u64..=2 {
        if !replay {
            let provider = factory.database_provider_rw().unwrap();
            let state_provider = provider.latest();
            let mut db = StateProviderDatabase::new(EvmStateProviderAdapter(&state_provider));
            let timestamp = parent.timestamp + 3;
            let attrs = mining_attributes(&parent, &parent_snap, validator);
            let mut builder = evm_config
                .builder_for_next_block(&mut db, &parent, attrs)
                .unwrap_or_else(|e| panic!("builder for block {number}: {e:?}"));
            builder.apply_pre_execution_changes().expect("pre-exec");

            for tx in &signed {
                check_frame(
                    &mut builder,
                    validator,
                    parent.gas_limit,
                    number == 2,
                    case,
                    tx.clone(),
                );
            }
            let built = builder.finish(&state_provider, None).expect("build");
            let mut plain = built.block.sealed_block().clone_block();
            finalize_new_header(
                parlia.clone(),
                &parent_snap,
                &parent,
                &mut plain.header,
                snapshot_provider,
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
            let mut expected_senders = senders.clone();
            expected_senders.push(validator);
            assert_eq!(block.senders(), expected_senders);
            check_frame_receipts(txs, receipts, case, gas);
            if !case.failed() {
                assert_ne!(bloom, alloy_primitives::Bloom::ZERO);
            }
            eprintln!("{case:?} block {} parent {} bytes {} total {gas} state {state_root} receipts {receipt_root}",block.hash(),h.parent_hash,raw.len());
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
            let account = |a| state.basic_account(&a).unwrap().unwrap_or_default();
            let mut cumulative = 0;
            let value = if case.failed() { 0 } else { VALUE };
            for (i, &sender) in senders.iter().enumerate() {
                let receipt = expected[i].as_eip8141().unwrap();
                let fee = (receipt.cumulative_gas_used - cumulative) * PRICE;
                cumulative = receipt.cumulative_gas_used;
                let payer = case.payer(sender);
                let sender_fee = if payer == sender { fee } else { 0 };
                assert_eq!(account(sender).nonce, 1);
                assert_eq!(account(sender).balance, U256::from(BALANCE - value - sender_fee));
                if payer != sender {
                    assert_eq!(account(payer).nonce, 0);
                    assert_eq!(account(payer).balance, U256::from(BALANCE - fee));
                }
            }
            assert_eq!(account(RECIPIENT).balance, U256::from(value) * U256::from(senders.len()));
            assert_eq!(account(SYSTEM_ADDRESS).balance, U256::ZERO);
            assert_eq!(account(DEPOSIT).balance, U256::from(cumulative * PRICE));
        }
        parent = SealedHeader::new(h, hash);
        parent_snap = snap;
    }
    if !replay {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "sender_paid_frame", "--nocapture"])
            .env(REPLAY, serde_json::to_string(&(case, genesis, blocks)).unwrap())
            .output()
            .unwrap();
        eprintln!("{}", String::from_utf8_lossy(&child.stderr));
        assert!(
            child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed")
        );
    }
    parent.parent_hash
}
