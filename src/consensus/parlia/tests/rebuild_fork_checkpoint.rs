//! Regression: the epoch checkpoint must be reached by parent_hash, not by number - the
//! by-number header cache can hold a rejected sibling (geth parlia `FindAncientHeader`).

use super::{
    super::{
        provider::{EnhancedDbSnapshotProvider, SnapshotProvider},
        snapshot::{Snapshot, CHECKPOINT_INTERVAL},
    },
    snapshot_persistence::TestCleanup,
};
use crate::{
    chainspec::{bsc_testnet, BscChainSpec},
    consensus::parlia::constants::{EXTRA_SEAL_LEN, EXTRA_VANITY_LEN},
    hardforks::BscHardforks,
    node::evm::util::insert_header_to_cache_with_hash,
};
use alloy_consensus::Header;
use alloy_primitives::{Address, B256};
use reth_db::{
    init_db,
    mdbx::DatabaseArguments,
    tables::{HeaderNumbers, Headers},
    transaction::{DbTx, DbTxMut},
    Database,
};
use std::sync::Arc;
use uuid::Uuid;

const EPOCH: u64 = 200;
const CHECKPOINT: u64 = 200;
/// +2 because 5 validators, turn_length 1 => miner_history_check_len == 2. Two hops, so an
/// off-by-one in the walk is caught.
const TRANSITION: u64 = CHECKPOINT + 2;

fn addrs(seed: u8) -> Vec<Address> {
    (0..5u8).map(|i| Address::repeat_byte(seed + i)).collect()
}

/// Empty `validators` -> plain header; otherwise a pre-Luban epoch checkpoint.
fn header(number: u64, parent: B256, validators: &[Address]) -> Header {
    let mut extra = vec![0u8; EXTRA_VANITY_LEN];
    validators.iter().for_each(|v| extra.extend_from_slice(v.as_slice()));
    extra.extend_from_slice(&[0u8; EXTRA_SEAL_LEN]);
    Header {
        number,
        parent_hash: parent,
        beneficiary: Address::repeat_byte(0x10),
        extra_data: extra.into(),
        ..Default::default()
    }
}

#[test]
fn epoch_checkpoint_is_read_from_the_branch_being_rebuilt() -> eyre::Result<()> {
    let db_path = std::env::temp_dir().join(format!("bsc_fork_checkpoint_{}", Uuid::new_v4()));
    std::fs::create_dir_all(&db_path)?;
    let _cleanup = TestCleanup { path: db_path.clone() };
    let db = init_db(&db_path, DatabaseArguments::new(Default::default()))?;
    let chain_spec = Arc::new(BscChainSpec::from(bsc_testnet()));
    // Both matter: Luban changes the validator layout, Bohr makes `extra[32]` a validator
    // count and the hand-built extra_data would parse as garbage.
    assert!(!chain_spec.is_luban_active_at_block(TRANSITION), "extra_data above is pre-Luban");
    assert!(!chain_spec.is_bohr_active_at_timestamp(TRANSITION, 0), "no turn_length byte");
    let provider = EnhancedDbSnapshotProvider::new(db, 256, chain_spec);

    let base = addrs(0x10);
    let (canon_v, fork_v) = (addrs(0x20), addrs(0x30));
    let grandparent = B256::repeat_byte(0xaa);

    // Insert order matters: the by-number map keeps only the last writer, so after this loop
    // by-number[CHECKPOINT] is the *fork* checkpoint. Any fall back to height therefore makes
    // the canonical branch load the fork's validators, and the first assertion below fails.
    let mut tips = Vec::new();
    for validators in [&canon_v, &fork_v] {
        let cp = header(CHECKPOINT, grandparent, validators);
        let mid = header(CHECKPOINT + 1, cp.hash_slow(), &[]);
        let mid_hash = mid.hash_slow();
        let next = header(TRANSITION, mid_hash, &[]);
        tips.push(next.hash_slow());
        // Seed at the intermediate block so the rebuild replays exactly one header.
        provider.insert(Snapshot::new(base.clone(), CHECKPOINT + 1, mid_hash, EPOCH, None));
        for h in [cp, mid, next] {
            insert_header_to_cache_with_hash(h, None);
        }
    }

    for (tip, mut expected) in tips.iter().zip([canon_v, fork_v]) {
        expected.sort();
        let snap = provider.snapshot_by_hash(tip).expect("branch snapshot should rebuild");
        assert_eq!(snap.validators, expected, "branch must load its own checkpoint ancestor");
    }
    Ok(())
}

/// The DB fallback resolves `HeaderNumbers[hash] -> Headers[number]`, i.e. a by-number read,
/// so mid-reorg it can hand back the sibling that now owns that height. Nothing is seeded into
/// the header cache here on purpose: the lookup has to miss it and go through MDBX.
#[test]
fn db_fallback_rejects_a_header_that_is_not_the_requested_hash() -> eyre::Result<()> {
    let db_path = std::env::temp_dir().join(format!("bsc_fork_db_fallback_{}", Uuid::new_v4()));
    std::fs::create_dir_all(&db_path)?;
    let _cleanup = TestCleanup { path: db_path.clone() };
    let db = Arc::new(init_db(&db_path, DatabaseArguments::new(Default::default()))?);
    let provider = EnhancedDbSnapshotProvider::new(
        db.clone(),
        256,
        Arc::new(BscChainSpec::from(bsc_testnet())),
    );

    // Seeds distinct from the test above: the header cache is process-global with no reset, so
    // every hash built here must be one no other test inserted.
    let grandparent = B256::repeat_byte(0xbb);
    let cp = header(CHECKPOINT, grandparent, &addrs(0x40));
    let mid = header(CHECKPOINT + 1, cp.hash_slow(), &[]);
    let mid_hash = mid.hash_slow();
    let tip = header(TRANSITION, mid_hash, &[]);
    let tip_hash = tip.hash_slow();
    provider.insert(Snapshot::new(addrs(0x10), CHECKPOINT + 1, mid_hash, EPOCH, None));

    let tx = db.tx_mut()?;
    for h in [&cp, &mid, &tip] {
        tx.put::<HeaderNumbers>(h.hash_slow(), h.number)?;
    }
    tx.put::<Headers<Header>>(TRANSITION, tip)?;
    tx.put::<Headers<Header>>(CHECKPOINT + 1, mid)?;
    // The reorg: HeaderNumbers still maps the checkpoint hash to CHECKPOINT, but that height is
    // now owned by a sibling carrying a different validator set.
    tx.put::<Headers<Header>>(CHECKPOINT, header(CHECKPOINT, grandparent, &addrs(0x50)))?;
    tx.commit()?;

    assert!(
        provider.snapshot_by_hash(&tip_hash).is_none(),
        "checkpoint resolved to another branch's header, the rebuild must fail",
    );
    Ok(())
}

/// A cold restart at the unwind floor needs the parent chain across the file boundary,
/// even with both the persisted snapshot and the epoch header available.
#[test]
fn rebuild_after_unwind_needs_headers_before_the_finalized_file() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Arc::new(init_db(dir.path(), DatabaseArguments::default())?);
    let cold_provider = || {
        EnhancedDbSnapshotProvider::new(
            db.clone(),
            256,
            Arc::new(BscChainSpec::from(bsc_testnet())),
        )
    };
    let boundary = 40_000;
    let finalized = boundary + 2;
    let anchor = finalized / CHECKPOINT_INTERVAL * CHECKPOINT_INTERVAL;
    assert_eq!(anchor, 39_936);
    let old = addrs(0x60);
    let new = addrs(0x70);
    let mut hash = B256::repeat_byte(0xcc);
    let mut anchor_hash = B256::ZERO;
    let tx = db.tx_mut()?;
    for number in anchor..=finalized {
        let mut h = header(number, hash, if number == boundary { &new } else { &[] });
        h.beneficiary = old[number as usize % old.len()];
        hash = h.hash_slow();
        if number == anchor {
            anchor_hash = hash;
        }
        tx.put::<HeaderNumbers>(hash, number)?;
        tx.put::<Headers<Header>>(number, h)?;
    }
    tx.commit()?;
    cold_provider().insert(Snapshot::new(old, anchor, anchor_hash, EPOCH, None));

    let rebuilt = cold_provider().snapshot_by_hash_at(&hash, finalized).unwrap();
    assert_eq!(rebuilt.block_hash, hash);
    assert_eq!(rebuilt.validators, new);

    // Model losing the last parent in the preceding file. A new provider has no warm cache.
    let tx = db.tx_mut()?;
    assert!(tx.delete::<Headers<Header>>(boundary - 1, None)?);
    tx.commit()?;
    let provider = cold_provider();
    assert!(provider.snapshot_by_hash(&anchor_hash).is_some());
    assert!(provider.snapshot_by_hash_at(&hash, finalized).is_none());
    Ok(())
}
