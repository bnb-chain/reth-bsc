//! Signed vectors for the loopback Parlia RPC and propagation regression.
use super::{fixtures, BALANCE, PRICE, RECIPIENT, VALUE};
use std::{
    io::Write,
    process::{Command, Stdio},
};

use alloy_consensus::TxEip8141;
use alloy_eips::eip2718::{Decodable2718, Encodable2718};
use alloy_primitives::{hex, Address};
use fixtures::{local_genesis, sign, Case, EC, PQ};
use reth_ethereum_primitives::PooledTransactionVariant;
use serde_json::{json, Value};

fn vector(tx: TxEip8141) -> Value {
    let bytes = tx.encoded_2718();
    let mut input = bytes.as_slice();
    let decoded = PooledTransactionVariant::decode_2718(&mut input).unwrap();
    assert!(input.is_empty());
    assert_eq!(decoded.encoded_2718(), bytes);
    assert_eq!(*decoded.tx_hash(), tx.tx_hash());
    json!({
        "id": tx.tx_hash(), "raw": hex::encode_prefixed(bytes), "sender": tx.sender
    })
}

fn paid(sender: Address) -> TxEip8141 {
    let mut tx = fixtures::transfer(sender);
    // Reserve the remaining verification budget after the 30k proof frame.
    tx.frames[1].limits.execution = 70_000;
    sign(tx)
}

fn vectors() -> Value {
    let ec = paid(EC);
    let pq = paid(PQ);
    let mut bad = pq.clone();
    let mut data = bad.frames[0].data.to_vec();
    *data.last_mut().unwrap() ^= 1;
    bad.frames[0].data = data.into();
    assert_eq!(bad.tx_hash(), pq.tx_hash());
    assert_ne!(bad.trie_hash(), pq.trie_hash());
    let mut over = pq.clone();
    over.frames[1].limits.execution += 1;
    json!({
        "genesis": serde_json::from_str::<Value>(&local_genesis(true)).unwrap(),
        "recipient": RECIPIENT, "price": PRICE, "value": VALUE, "balance": BALANCE,
        "ec": vector(ec), "pq": vector(pq), "bad": vector(bad),
        "over": vector(sign(over)), "sponsor": vector(Case::Sponsored.signed(PQ)),
    })
}

#[test]
fn pooled_frame_round_trip() {
    vectors();
}

/// Build reth-bsc first, then set BSC_FRAME_NODE to its absolute path.
#[test]
#[ignore = "starts loopback Parlia nodes and requires python3 and BSC_FRAME_NODE"]
fn local_frame_cluster() {
    let input = serde_json::to_vec(&vectors()).unwrap();
    let mut child = Command::new("python3")
        .args(["-u", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/local_frame/cluster.py")])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let written = child.stdin.take().unwrap().write_all(&input);
    assert!(child.wait().unwrap().success(), "local frame cluster failed");
    written.unwrap();
}
