use super::*;
use crate::{
    chainspec::{bsc_testnet, BscChainSpec},
    consensus::parlia::{
        bls_signer::random_test_signer, provider::EnhancedDbSnapshotProvider, VoteAttestation,
        VoteData, EXTRA_SEAL_LEN, EXTRA_VANITY_LEN,
    },
    node::evm::util::header_by_hash_at,
    shared,
};
use reth_db::{init_db, mdbx::DatabaseArguments};
use reth_provider::test_utils::MockEthProvider;
use std::{process::Command, sync::Arc};

// The live and replay readers share one process-wide OnceLock. Re-run only the
// current test in a child so neither mode leaks into the other library tests.
fn in_child() -> eyre::Result<bool> {
    const CHILD: &str = "RETH_BSC_HEADER_LOOKUP_TEST";
    if std::env::var_os(CHILD).is_some() {
        return Ok(true);
    }
    let thread = std::thread::current();
    let name = thread.name().expect("named test thread");
    let status = Command::new(std::env::current_exe()?)
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .status()?;
    eyre::ensure!(status.success(), "{name} failed");
    Ok(false)
}

#[test]
fn live_hash_miss_never_falls_back_to_height() -> eyre::Result<()> {
    if !in_child()? {
        return Ok(());
    }
    let provider = Arc::new(MockEthProvider::default());
    let header = Header { number: 42, ..Default::default() };
    let hash = header.hash_slow();
    // Deliberately index the header under a different key. The correct header is
    // available by height but its hash is missing from the live hash index.
    provider.add_header(B256::ZERO, header.clone());
    shared::set_header_provider(provider.clone()).unwrap();
    assert_eq!(shared::get_canonical_header_by_number_from_provider(42), Some(header.clone()));
    assert!(header_by_hash_at(&hash, 42).is_none());

    provider.add_header(hash, header.clone());
    assert_eq!(header_by_hash_at(&hash, 41), Some(header));
    Ok(())
}

#[test]
fn replay_verifies_fermi_vote_for_a_non_parent_target() -> eyre::Result<()> {
    if !in_child()? {
        return Ok(());
    }
    let chain = Arc::new(BscChainSpec::from(bsc_testnet()));
    let parlia = Parlia::new(chain.clone(), 1000);
    let signer = random_test_signer();
    let validator = Address::repeat_byte(1);
    let source = Header { number: 60_000_101, timestamp: 1_800_000_000, ..Default::default() };
    let child = |parent: &Header| Header {
        number: parent.number + 1,
        parent_hash: parent.hash_slow(),
        timestamp: parent.timestamp + 1,
        ..Default::default()
    };
    let target = child(&source);
    let intermediate = child(&target);
    let parent = child(&intermediate);
    let mut header = child(&parent);
    assert!(chain.is_plato_active_at_block(header.number));
    assert!(chain.is_fermi_active_at_timestamp(header.number, header.timestamp));

    let data = VoteData {
        source_number: source.number,
        source_hash: source.hash_slow(),
        target_number: target.number,
        target_hash: target.hash_slow(),
    };
    let vote = VoteAttestation {
        vote_address_set: 1,
        agg_signature: signer.sign_hash(data.hash())?,
        data,
        extra: Default::default(),
    };
    let mut extra = vec![0; EXTRA_VANITY_LEN];
    extra.extend_from_slice(&alloy_rlp::encode(vote));
    extra.extend_from_slice(&[0; EXTRA_SEAL_LEN]);
    header.extra_data = extra.into();

    // The ancestor walk needs the intermediate header and the vote target.
    // The separate justified-header lookup needs the vote source.
    let headers = [source, target, intermediate];
    shared::set_replay_header_provider(move |n| headers.iter().find(|h| h.number == n).cloned())?;
    let dir = tempfile::tempdir()?;
    let db = init_db(dir.path(), DatabaseArguments::new(Default::default()))?;
    let snapshots = EnhancedDbSnapshotProvider::new(db, 8, chain);
    let mut snap = Snapshot::new(
        vec![validator],
        data.source_number,
        data.source_hash,
        1000,
        Some(vec![signer.public_key()?]),
    );
    snapshots.insert(snap.clone());
    snap.block_number = parent.number;
    snap.block_hash = parent.hash_slow();
    snap.vote_data.target_number = data.source_number;
    snap.vote_data.target_hash = data.source_hash;
    let metrics = BscVoteMetrics::default();
    let verifier = HeaderVerifier::new(&parlia, Some(&snapshots), &metrics);
    verifier.verify_vote_attestation(&snap, &header, &parent)?;

    // Even a cached hash must not mask a wrong height hint during replay.
    snap.vote_data.target_number += 1;
    assert!(verifier.verify_vote_attestation(&snap, &header, &parent).is_err());
    Ok(())
}
