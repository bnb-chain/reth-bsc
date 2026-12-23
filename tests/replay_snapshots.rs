//! Keep the process-wide replay header reader isolated from live provider tests.

use alloy_consensus::Header;
use alloy_primitives::{Address, B256};
use reth_bsc::{
    chainspec::{bsc_testnet, BscChainSpec},
    consensus::parlia::{
        db::ParliaSnapshotsByHash, provider::EnhancedDbSnapshotProvider, Snapshot,
        SnapshotProvider, CHECKPOINT_INTERVAL, EXTRA_SEAL_LEN, EXTRA_VANITY_LEN,
    },
    shared,
};
use reth_db::{init_db, mdbx::DatabaseArguments, transaction::DbTx, Database};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

#[test]
fn replay_verifies_ancestors_and_keeps_rebuilt_checkpoints_in_memory() -> eyre::Result<()> {
    // An early, pre-Luban testnet epoch. Five validators switch sets two blocks
    // after height 1000. Continue through the separate persistence boundary at 1024.
    let old: Vec<_> = (1..=5).map(Address::repeat_byte).collect();
    let mut new = old.clone();
    new[4] = Address::repeat_byte(6);
    let mut headers = BTreeMap::new();
    let mut parent = B256::ZERO;
    for number in 999..=CHECKPOINT_INTERVAL + 1 {
        let mut extra = vec![0; EXTRA_VANITY_LEN];
        if number == 1000 {
            for validator in &new {
                extra.extend_from_slice(validator.as_slice());
            }
        }
        extra.extend_from_slice(&[0; EXTRA_SEAL_LEN]);
        let validators = if number <= 1002 { &old } else { &new };
        let header = Header {
            number,
            parent_hash: parent,
            beneficiary: validators[number as usize % validators.len()],
            extra_data: extra.into(),
            ..Default::default()
        };
        parent = header.hash_slow();
        headers.insert(number, header);
    }
    let headers_len = headers.len();
    let anchor = headers[&999].hash_slow();
    let checkpoint = headers[&CHECKPOINT_INTERVAL].hash_slow();
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = reads.clone();
    shared::set_replay_header_provider(move |height| {
        counter.fetch_add(1, Ordering::Relaxed);
        headers.get(&height).cloned()
    })?;

    // Deliberately writable so an accidental checkpoint write is observable.
    let dir = tempfile::tempdir()?;
    let db = Arc::new(init_db(dir.path(), DatabaseArguments::new(Default::default()))?);
    let chain = Arc::new(BscChainSpec::from(bsc_testnet()));
    let replay = EnhancedDbSnapshotProvider::new(db.clone(), 64, chain);
    replay.insert(Snapshot::new(old, 999, anchor, 200, None));

    // A number-only lookup would incorrectly accept the canonical header here.
    assert!(replay.snapshot_by_hash_at(&B256::repeat_byte(0xff), CHECKPOINT_INTERVAL).is_none());
    assert_eq!(reads.swap(0, Ordering::Relaxed), 1);
    let tip = replay.snapshot_by_hash_at(&parent, CHECKPOINT_INTERVAL + 1).expect("rebuild tip");
    // The forward pass and epoch lookup should reuse verified headers from the backward walk.
    assert_eq!(reads.load(Ordering::Relaxed), headers_len);
    assert_eq!(tip.block_hash, parent);
    assert_eq!(tip.validators, new);
    assert_eq!(replay.snapshot_by_hash(&checkpoint).unwrap().block_number, CHECKPOINT_INTERVAL);
    assert!(db.tx()?.get::<ParliaSnapshotsByHash>(checkpoint)?.is_none());
    Ok(())
}
