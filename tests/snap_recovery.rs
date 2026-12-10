//! BSC launch and recovery over a real, reopened database.
use alloy_consensus::Header;
use alloy_primitives::{B256, U256};
use reth::api::NodeTypesWithDBAdapter;
use reth_bsc::{
    chainspec::{bsc::bsc_mainnet, BscChainSpec},
    node::{startup_recovery::BscRecoveryBackfill, BscNode},
};
use reth_db::mdbx::DatabaseEnv;
use reth_network_p2p::NoopFullBlockClient;
use reth_node_builder::sync::BackfillSyncBuilder;
use reth_node_ethereum::snap::EthereumBackfill;
use reth_primitives_traits::SealedHeader;
use reth_provider::{
    providers::{RocksDBProvider, StaticFileProvider},
    test_utils::insert_headers,
    DBProvider, DatabaseProviderFactory, MetadataWriter, ProviderFactory, StorageSettings,
    StorageSettingsCache,
};
use reth_snap_sync::{
    SnapAccountStore, SnapAttemptStore, SnapGeneration, SnapStorageStore, StorageChunk,
};
use reth_tasks::Runtime;
use reth_trie_common::{
    root::{state_root, storage_root},
    TrieAccount,
};
use std::{path::Path, process::Command, sync::Arc};

type BscDb = NodeTypesWithDBAdapter<BscNode, DatabaseEnv>;

fn open(path: &Path) -> eyre::Result<ProviderFactory<BscDb>> {
    let files = path.join("static_files");
    std::fs::create_dir_all(&files)?;
    Ok(ProviderFactory::new_with_database_path(
        path.join("db"),
        Arc::new(BscChainSpec::from(bsc_mainnet())),
        Default::default(),
        StaticFileProvider::read_write(files)?,
        RocksDBProvider::builder(path.join("rocksdb")).with_default_tables().build()?,
        Runtime::test(),
    )?)
}

#[test]
fn public_node_rejects_snap_before_creating_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_reth-bsc"))
        .args(["node", "--snap.v2", "--datadir"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("snap/2 sync is not supported on BSC yet")
    );
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[tokio::test]
async fn bsc_restart_resumes_the_same_storage_attempt() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let account = B256::repeat_byte(0x22);
    let first = (B256::with_last_byte(1), U256::from(11));
    let second = (B256::with_last_byte(2), U256::from(12));
    let storage = storage_root([first, second]);
    let root = state_root([(account, TrieAccount { storage_root: storage, ..Default::default() })]);
    let write = {
        let factory = open(dir.path())?;
        let header = SealedHeader::seal_slow(Header { state_root: root, ..Default::default() });
        insert_headers(&factory, std::slice::from_ref(&header));
        let writer = factory.database_provider_rw()?;
        writer.write_storage_settings(StorageSettings::v2())?;
        writer.commit()?;
        factory.set_storage_settings_cache(StorageSettings::v2());
        let writer = factory.database_provider_rw()?;
        let write = writer.start_snap_attempt(SnapGeneration::new(header.num_hash(), root))?;
        writer.start_account_coverage(write)?;
        writer.commit_storage_chunk(
            write,
            B256::ZERO,
            StorageChunk::new(account, storage, B256::ZERO, vec![first], Some(second.0)),
        )?;
        writer.commit()?;
        write
    };

    let factory = open(dir.path())?;
    <BscRecoveryBackfill<EthereumBackfill> as BackfillSyncBuilder<_, NoopFullBlockClient>>::recover(
        &mut BscRecoveryBackfill(EthereumBackfill::Snap), &factory)?;
    let writer = factory.database_provider_rw()?;
    assert_eq!(writer.active_snap_write()?, Some(write));
    let cursor = writer.storage_progress(write, B256::ZERO)?.resume_at(account).unwrap();
    assert_eq!(cursor, second.0);
    // The upstream store verifies the complete storage trie, including the first page.
    let progress = writer.commit_storage_chunk(
        write,
        B256::ZERO,
        StorageChunk::new(account, storage, cursor, vec![second], None),
    )?;
    assert!(progress.is_complete(account));
    writer.commit()?;
    Ok(())
}
