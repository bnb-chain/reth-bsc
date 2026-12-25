//! The signer and providers use process-wide OnceLocks. Seed once in this integration
//! test binary and launch each replay in a fresh process.
use alloy_consensus::TxLegacy;
use alloy_primitives::{Address, TxKind, B256, U256};
use clap::Parser;
use eyre::{ensure, OptionExt, Result};
use reth_bsc::{
    chainspec::parser::BscChainSpecParser,
    consensus::parlia::{
        db::PARLIA_SNAPSHOTS_DIR, provider::EnhancedDbSnapshotProvider, util::calculate_difficulty,
        Parlia, SnapshotProvider, EXTRA_SEAL_LEN, EXTRA_VANITY_LEN,
    },
    node::{
        evm::config::{BscEvmConfig, BscExecutionMode, BscNextBlockEnvAttributes},
        miner::{
            config::MiningConfig,
            signer::{init_global_signer_from_k256, sign_system_transaction},
            util::finalize_new_header,
        },
        BscNode,
    },
};
use reth_chainspec::EthChainSpec;
use reth_cli_commands::common::{AccessRights, EnvironmentArgs};
use reth_db::{init_db, mdbx::DatabaseArguments};
use reth_evm::{
    execute::{BlockBuilder, Executor},
    ConfigureEvm, NextBlockEnvAttributes,
};
use reth_primitives_traits::{SealedBlock, SealedHeader, SignerRecoverable};
use reth_provider::{
    AccountReader, BlockWriter, DBProvider, DatabaseProviderFactory, EvmStateProviderAdapter,
    ExecutionOutcome, StateRootProvider, StaticFileProviderFactory, StaticFileWriter, TrieWriter,
};
use reth_revm::{database::StateProviderDatabase, db::State};
use reth_trie_common::{HashedPostState, KeccakKeyHasher};
use std::{fs, path::Path, process::Command, sync::Arc};

// Block 1 initializes the system contracts and block 2 contains a transfer.
// Block 3 has an invalid receipts root. Block 4 is the exclusive upper bound for its replay.
fn seed(dest: &Path, genesis: &Path) -> Result<()> {
    let _ =
        reth::version::try_init_version_metadata(reth::version::default_reth_version_metadata());
    // Use the local cluster chain ID and a disposable validator. The signing key stays in memory.
    let miner = MiningConfig::generate_for_development();
    let validator = miner.validator_address.ok_or_eyre("missing validator")?;
    eprintln!("Disposable replay validator {validator:#x}");
    init_global_signer_from_k256(miner.signing_key.as_ref().ok_or_eyre("missing key")?)?;
    let mut extra = vec![0; EXTRA_VANITY_LEN];
    extra.extend_from_slice(validator.as_slice());
    extra.extend_from_slice(&[0; EXTRA_SEAL_LEN]);
    let spec = serde_json::json!({
        "config": {"chainId": 714, "londonBlock": 0, "keplerTime": 0},
        "gasLimit": "0x2625a00",
        "timestamp": "0x0",
        "baseFeePerGas": "0x0",
        "extraData": alloy_primitives::hex::encode_prefixed(extra),
        "alloc": { (format!("{validator:#x}")): {"balance": "0x21e19e0c9bab2400000"} }
    });
    fs::write(genesis, serde_json::to_vec(&spec)?)?;
    let env = EnvironmentArgs::<BscChainSpecParser>::try_parse_from([
        "seed",
        "--datadir",
        dest.to_str().unwrap(),
        "--chain",
        genesis.to_str().unwrap(),
    ])?;
    let chain = env.chain.clone();
    let rt = reth_tasks::RuntimeBuilder::new(Default::default()).build()?;
    let _guard = rt.handle().enter();
    let env = env.init::<BscNode>(AccessRights::RW, rt.clone())?;
    let factory = env.provider_factory;
    let snaps: Arc<dyn SnapshotProvider + Send + Sync> = Arc::new(EnhancedDbSnapshotProvider::new(
        Arc::new(init_db(
            env.data_dir.data_dir().join(PARLIA_SNAPSHOTS_DIR),
            DatabaseArguments::new(Default::default()),
        )?),
        2048,
        chain.clone(),
    ));
    assert!(reth_bsc::shared::set_snapshot_provider(snaps.clone()).is_ok());
    assert!(reth_bsc::shared::set_header_provider(Arc::new(factory.clone())).is_ok());
    let mut parent = SealedHeader::new(chain.genesis_header().clone(), chain.genesis_hash());
    let parlia = Arc::new(Parlia::new(chain.clone(), 200));
    let evm = BscEvmConfig::new(chain);
    for n in 1..=4 {
        let snap = snaps.snapshot_by_hash(&parent.hash()).ok_or_eyre("missing parent snapshot")?;
        let p = factory.database_provider_rw()?;
        let state = p.latest();
        let timestamp = parent.timestamp + 3;
        let attrs = BscNextBlockEnvAttributes {
            inner: NextBlockEnvAttributes {
                timestamp,
                suggested_fee_recipient: validator,
                prev_randao: calculate_difficulty(&snap, validator).into(),
                gas_limit: parent.gas_limit,
                parent_beacon_block_root: None,
                withdrawals: None,
                extra_data: vec![0; EXTRA_VANITY_LEN].into(),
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
        let mut plain = {
            let db = StateProviderDatabase::new(EvmStateProviderAdapter(&state));
            let mut db = State::builder().with_database(db).with_bundle_update().build();
            let mut builder = evm.builder_for_next_block(&mut db, &parent, attrs)?;
            builder.apply_pre_execution_changes()?;
            if n == 2 {
                let transfer = sign_system_transaction(
                    TxLegacy {
                        // Block 1 already consumed nonces for system transactions.
                        nonce: state
                            .basic_account(&validator)?
                            .ok_or_eyre("missing validator account")?
                            .nonce,
                        gas_price: 1,
                        gas_limit: 21_000,
                        to: TxKind::Call(Address::with_last_byte(100)),
                        value: U256::from(1),
                        ..Default::default()
                    }
                    .into(),
                )?;
                builder
                    .execute_transaction(transfer.try_into_recovered().expect("valid signature"))?;
            }
            builder.finish(&state, None)?.block.sealed_block().clone_block()
        };
        if n == 3 {
            // Sign the bad root so that only post-execution validation should fail.
            plain.header.receipts_root = B256::ZERO;
        }
        finalize_new_header(
            parlia.clone(),
            &snap,
            &parent,
            &mut plain.header,
            &snaps,
            timestamp * 1000,
            None,
        )?;
        parent = SealedHeader::seal_slow(plain.header.clone());
        reth_bsc::node::evm::util::insert_header_to_cache(plain.header.clone());
        let block = SealedBlock::seal_slow(plain)
            .try_recover()
            .map_err(|_| eyre::eyre!("sender recovery"))?;
        // Import the sealed block against the original parent state and check the builder's root.
        let output = evm
            .batch_executor(StateProviderDatabase::new(EvmStateProviderAdapter(&state)))
            .execute(&block)?;
        let hashed = HashedPostState::from_bundle_state::<KeccakKeyHasher>(output.state.state());
        let (root, updates) = state.state_root_with_updates(hashed.clone())?;
        ensure!(root == parent.state_root, "seed state mismatch at {n}");
        drop(state);
        // Write RocksDB history shards as well as state, so every parent can be replayed.
        p.append_blocks_with_state(
            vec![block],
            &ExecutionOutcome::single(n, output),
            hashed.into_sorted(),
        )?;
        p.write_trie_updates(updates)?;
        p.static_file_provider().commit()?;
        p.commit()?;
    }
    Ok(())
}

#[test]
fn re_execute_bsc_blocks() -> Result<()> {
    let data = tempfile::tempdir()?;
    let genesis = data.path().join("genesis.json");
    seed(data.path(), &genesis)?;
    // A fresh process must install its own providers, independent of the seed process.
    for (from, to, workers) in [("2", "3", "1"), ("1", "3", "2"), ("3", "4", "1")] {
        let output = Command::new(env!("CARGO_BIN_EXE_reth-bsc"))
            .arg("re-execute")
            .arg("--chain")
            .arg(&genesis)
            .arg("--datadir")
            .arg(data.path())
            .arg("--log.file.directory")
            .arg(data.path().join("logs"))
            .args(["--from", from, "--to", to, "--num-tasks", workers, "--blocks-per-chunk", "1"])
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if from == "3" {
            let logs = format!("{stdout}\n{stderr}");
            assert!(
                !output.status.success() &&
                    logs.contains("Failed to validate block 3") &&
                    logs.contains("receipt root mismatch"),
                "expected invalid receipts root at block 3, got {}\n{logs}",
                output.status
            );
            continue;
        }
        assert!(
            output.status.success(),
            "re-execute from {from} with {workers} workers failed\n{stdout}\n{stderr}"
        );
    }
    Ok(())
}
