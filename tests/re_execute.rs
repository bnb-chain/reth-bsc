use clap::Parser;
use eyre::{ensure, Result};
use reth_bsc::{
    chainspec::parser::BscChainSpecParser,
    consensus::parlia::{provider::EnhancedDbSnapshotProvider, SnapshotProvider},
    node::{evm::config::BscEvmConfig, BscNode},
    BscBlock,
};
use reth_chainspec::EthChainSpec;
use reth_cli_commands::common::{AccessRights, EnvironmentArgs};
use reth_db::{init_db, mdbx::DatabaseArguments};
use reth_evm::{execute::Executor, ConfigureEvm};
use reth_primitives_traits::SealedBlock;
use reth_provider::{
    BlockWriter, DBProvider, DatabaseProviderFactory, EvmStateProviderAdapter, ExecutionOutcome,
    StateRootProvider, StaticFileProviderFactory, StaticFileWriter, TrieWriter,
};
use reth_revm::database::StateProviderDatabase;
use reth_trie_common::{HashedPostState, KeccakKeyHasher};
use std::{fs, path::Path, process::Command, sync::Arc};

// Three signed, single-validator Kepler blocks. Block 1 initializes the system contracts,
// block 2 contains a transfer, and block 3 is the exclusive upper bound for re-execute.
fn seed(dir: &Path, dest: &Path) -> Result<()> {
    let _ =
        reth::version::try_init_version_metadata(reth::version::default_reth_version_metadata());
    let genesis = dir.join("genesis.json");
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
    let snaps = Arc::new(EnhancedDbSnapshotProvider::new(
        Arc::new(init_db(
            env.data_dir.data_dir().join("parlia_snapshots"),
            DatabaseArguments::new(Default::default()),
        )?),
        2048,
        chain.clone(),
    ));
    assert!(reth_bsc::shared::set_snapshot_provider(snaps.clone()).is_ok());
    assert!(reth_bsc::shared::set_header_provider(Arc::new(factory.clone())).is_ok());
    ensure!(
        snaps.snapshot_by_hash(&chain.genesis_header().hash_slow()).is_some(),
        "genesis snapshot"
    );
    let evm = BscEvmConfig::new(chain);
    for n in 1..=3 {
        let plain: BscBlock = alloy_rlp::decode_exact(fs::read(dir.join(format!("{n}.rlp")))?)?;
        let h = plain.header.clone();
        reth_bsc::node::evm::util::insert_header_to_cache(h.clone());
        let block = SealedBlock::seal_slow(plain)
            .try_recover()
            .map_err(|_| eyre::eyre!("sender recovery"))?;
        let p = factory.database_provider_rw()?;
        let state = p.latest();
        let output = evm
            .batch_executor(StateProviderDatabase::new(EvmStateProviderAdapter(&state)))
            .execute(&block)?;
        let hashed = HashedPostState::from_bundle_state::<KeccakKeyHasher>(output.state.state());
        let (root, updates) = state.state_root_with_updates(hashed.clone())?;
        ensure!(root == h.state_root, "seed state mismatch at {n}");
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
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/re_execute");
    let data = tempfile::tempdir()?;
    seed(&dir, data.path())?;
    // A fresh process must install its own providers, independent of the seed process.
    for (from, workers) in [("2", "1"), ("1", "2")] {
        let output = Command::new(env!("CARGO_BIN_EXE_reth-bsc"))
            .arg("re-execute")
            .arg("--chain")
            .arg(dir.join("genesis.json"))
            .arg("--datadir")
            .arg(data.path())
            .arg("--log.file.directory")
            .arg(data.path().join("logs"))
            .args(["--from", from, "--to", "3", "--num-tasks", workers, "--blocks-per-chunk", "1"])
            .args(["--color", "never", "--log.stdout.filter", "reth_cli_commands=info"])
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("Re-executed successfully"),
            "re-execute from {from} with {workers} workers failed\n{stdout}\n{stderr}"
        );
    }
    Ok(())
}
