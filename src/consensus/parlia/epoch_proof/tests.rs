use super::*;
use crate::chainspec::bsc::bsc_mainnet;
use alloy_primitives::B256;
use std::{collections::BTreeMap, fs, path::PathBuf};

fn mainnet() -> Arc<BscChainSpec> {
    Arc::new(BscChainSpec { inner: bsc_mainnet() })
}

fn header(v: serde_json::Value) -> Header {
    let hash = serde_json::from_value::<alloy_primitives::B256>(v["hash"].clone()).unwrap();
    let h: Header = serde_json::from_value(v).unwrap();
    assert_eq!(h.hash_slow(), hash);
    h
}

// Mainnet anchor 136200000, parent 136200999 and the first three proof headers.
fn first_epoch_window() -> (Header, Header, Vec<Header>) {
    let raw: Vec<serde_json::Value> = serde_json::from_str(include_str!("mainnet.json")).unwrap();
    let mut headers = raw.into_iter().map(header);
    (headers.next().unwrap(), headers.next().unwrap(), headers.collect())
}

#[test]
#[ignore = "requires the external 30-day BSC_EPOCH_REPLAY dataset"]
fn replay_against_go_bsc() {
    let root = PathBuf::from(std::env::var_os("BSC_EPOCH_REPLAY").expect("missing replay data"));
    let data = root.join("data");
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(data.join("manifest.json")).unwrap()).unwrap();
    let anchor = header(manifest["anchor"].clone());
    let mut verifier = EpochVerifier::new(mainnet(), &anchor).unwrap();
    let mut rows = BTreeMap::new();
    for entry in fs::read_dir(&data).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name.starts_with("batch-") || name == "extra.json" {
            let headers: Vec<serde_json::Value> =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            for raw in headers {
                let h = header(raw);
                assert!(rows.insert(h.number, h).is_none());
            }
        }
    }
    let mut counts = BTreeMap::new();
    for line in fs::read_to_string(root.join("results/epochs.csv")).unwrap().lines().skip(1) {
        let fields: Vec<_> = line.split(',').collect();
        let e = fields[0].parse::<u64>().unwrap();
        assert_eq!(e, verifier.next());
        let len = fields[3].parse::<usize>().unwrap();
        let headers: Vec<_> = (0..len).map(|i| rows.remove(&(e + i as u64)).unwrap()).collect();
        if len > 3 {
            assert!(verifier.verify(&headers[..len - 1]).unwrap().is_none());
            assert_eq!(e, verifier.next());
        }
        let proof =
            verifier.verify(&headers).unwrap_or_else(|err| panic!("epoch {e}: {err:?}")).unwrap();
        assert_eq!(proof.consumed, len);
        assert_eq!(proof.epoch.hash, fields[2].parse::<alloy_primitives::B256>().unwrap());
        assert_eq!(proof.finalized.number, fields[4].parse::<u64>().unwrap());
        assert_eq!(proof.finalized.number, fields[fields.len() - 2].parse::<u64>().unwrap());
        *counts.entry(len).or_insert(0usize) += 1;
    }
    println!("Go-BSC vs Rust: {counts:?}, next epoch {}", verifier.next());
    assert_eq!(counts, BTreeMap::from([(3, 5753), (6, 1)]));
}

#[test]
fn rejects_epoch_window_with_wrong_parent() {
    let (anchor, _, window) = first_epoch_window();
    let mut verifier = EpochVerifier::new(mainnet(), &anchor).unwrap();
    let mut parent = window[0].clone();
    parent.number -= 1;
    parent.parent_hash = B256::repeat_byte(0x42);

    assert_eq!(
        verifier.verify_with_parent(Some(&parent), &window).unwrap_err().to_string(),
        "epoch parent hash mismatch"
    );
}

#[test]
fn rejects_non_contiguous_epoch_window() {
    let (anchor, parent, mut window) = first_epoch_window();
    let mut verifier = EpochVerifier::new(mainnet(), &anchor).unwrap();
    window.remove(1);

    assert_eq!(
        verifier.verify_with_parent(Some(&parent), &window).unwrap_err().to_string(),
        "invalid header length or height"
    );
}

#[test]
fn rejects_changed_vote_payload() {
    let (anchor, _, window) = first_epoch_window();
    let verifier = EpochVerifier::new(mainnet(), &anchor).unwrap();
    let extra = &window.last().unwrap().extra_data;
    let mut vote: VoteAttestation =
        alloy_rlp::decode_exact(&extra[EXTRA_VANITY_LEN..extra.len() - EXTRA_SEAL_LEN]).unwrap();
    verifier.committee.verify(&vote).unwrap();
    vote.data.target_hash = B256::repeat_byte(42);
    assert_eq!(
        verifier.committee.verify(&vote).unwrap_err().to_string(),
        "invalid aggregate signature"
    );
    vote.vote_address_set = 0;
    assert_eq!(
        verifier.committee.verify(&vote).unwrap_err().to_string(),
        "invalid vote bitmap or extra"
    );
}

#[test]
fn rejects_conflicting_known_justification_without_advancing() {
    let (anchor, parent, window) = first_epoch_window();
    let mut verifier = EpochVerifier::new(mainnet(), &anchor).unwrap();
    let next = verifier.next();
    verifier.bind_history(Box::new(|_| Ok(Some(B256::repeat_byte(42)))));
    assert_eq!(
        verifier.verify_with_parent(Some(&parent), &window).unwrap_err().to_string(),
        "vote contradicts history"
    );
    assert_eq!(verifier.next(), next);
    verifier.bind_history(Box::new(|_| Ok(None)));
    let proof = verifier.verify_with_parent(Some(&parent), &window).unwrap().unwrap();
    assert_eq!(proof.finalized, proof.epoch);
}

#[test]
fn rejects_parent_at_floor_that_differs_from_local_header() {
    let (anchor, parent, window) = first_epoch_window();
    let mut verifier = EpochVerifier::new(mainnet(), &anchor).unwrap();
    verifier.remember(BlockNumHash::new(parent.number, B256::repeat_byte(8))).unwrap();
    assert_eq!(
        verifier.verify_with_parent(Some(&parent), &window).unwrap_err().to_string(),
        "known history conflict"
    );
    assert_eq!(verifier.next(), window[0].number);
}
