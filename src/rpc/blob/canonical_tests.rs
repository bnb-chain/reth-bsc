use super::*;
use crate::{
    node::{network::data_availability::tests::blob_block, BscNode},
    BscBlock,
};
use alloy_consensus::Header;
use alloy_primitives::Address;
use reth_chain_state::{ExecutedBlock, NewCanonicalChain};
use reth_primitives_traits::{RecoveredBlock, SealedHeader};
use reth_provider::{
    providers::BlockchainProvider, test_utils::create_test_provider_factory_with_node_types,
    CanonChainTracker,
};
use reth_transaction_pool::{blobstore::BlobStore, test_utils::testing_pool};

#[tokio::test]
async fn canonical_sidecars_are_visible_before_persistence() {
    let block = blob_block(100);
    let factory = create_test_provider_factory_with_node_types::<BscNode>(Arc::new(
        crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet()),
    ));
    let provider = BlockchainProvider::with_latest(
        factory,
        SealedHeader::seal_slow(Header { number: 9, ..Default::default() }),
    )
    .unwrap();
    let recovered = RecoveredBlock::new_unhashed(block.clone(), vec![Address::ZERO; 3]);
    provider.canonical_in_memory_state().update_chain(NewCanonicalChain::Commit {
        new: vec![ExecutedBlock {
            recovered_block: Arc::new(recovered.clone()),
            ..Default::default()
        }],
    });
    provider.set_canonical_head(recovered.clone_sealed_header());
    let pool = testing_pool();
    let api = BlobApiImpl::new(pool.clone(), provider, false);
    let sidecars = block.body.sidecars.as_ref().unwrap();
    // Test both an empty store and partial persistence. Neither may hide canonical blobs.
    for persisted in [false, true] {
        if persisted {
            pool.blob_store()
                .insert(
                    sidecars[0].tx_hash,
                    BlobTransactionSidecarVariant::Eip4844(sidecars[0].inner.clone()).into(),
                )
                .unwrap();
        }
        for selector in [
            "10".to_string(),
            "0xa".to_string(),
            "latest".to_string(),
            block.header.hash_slow().to_string(),
        ] {
            for full in [None, Some(true), Some(false)] {
                let responses = api.get_blob_sidecars(selector.clone(), full).await.unwrap();
                assert_eq!(responses.len(), 2, "canonical blobs must not wait for persistence");
                for (response, sidecar) in responses.iter().zip(sidecars) {
                    assert_sidecar(response, &block, sidecar, full.unwrap_or(true));
                }
            }
        }
        for sidecar in sidecars {
            let response = api
                .get_blob_sidecar_by_tx_hash(sidecar.tx_hash, Some(false))
                .await
                .unwrap()
                .expect("canonical sidecar by hash");
            assert_sidecar(&response, &block, sidecar, false);
        }
        assert!(
            pool.get_blob(sidecars[1].tx_hash).unwrap().is_none(),
            "RPC reads must not populate the store"
        );
    }
}

fn assert_sidecar(
    response: &BlobSidecarResponse,
    block: &BscBlock,
    sidecar: &crate::BscBlobTransactionSidecar,
    full: bool,
) {
    assert_eq!(response.block_number, Some(format!("0x{:x}", block.header.number)));
    assert_eq!(response.block_hash, Some(format!("0x{:x}", block.header.hash_slow())));
    assert_eq!(response.tx_hash, format!("0x{:x}", sidecar.tx_hash));
    assert_eq!(response.tx_index, Some(format!("0x{:x}", sidecar.tx_index)));
    assert_eq!(
        response.blob_sidecar.blobs,
        sidecar
            .inner
            .blobs
            .iter()
            .map(|b| format!("0x{}", hex::encode(if full { b.as_slice() } else { &b[..32] })))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        response.blob_sidecar.commitments,
        sidecar
            .inner
            .commitments
            .iter()
            .map(|c| format!("0x{}", hex::encode(c)))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        response.blob_sidecar.proofs,
        sidecar.inner.proofs.iter().map(|p| format!("0x{}", hex::encode(p))).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn invalid_attached_sidecars_are_not_served() {
    let valid = blob_block(100);
    type Mutate = fn(&mut BscBlock);
    let cases: &[(&str, Mutate)] = &[
        ("block hash", |b| b.body.sidecars.as_mut().unwrap()[0].block_hash = B256::ZERO),
        ("block number", |b| b.body.sidecars.as_mut().unwrap()[0].block_number += 1),
        ("transaction index", |b| b.body.sidecars.as_mut().unwrap()[0].tx_index = 0),
        ("transaction hash", |b| b.body.sidecars.as_mut().unwrap()[0].tx_hash = B256::ZERO),
        ("version", |b| b.body.sidecars.as_mut().unwrap()[0].version = 1),
        ("KZG proof", |b| {
            b.body.sidecars.as_mut().unwrap()[0].inner.proofs[0] = Default::default()
        }),
        ("blob", |b| b.body.sidecars.as_mut().unwrap()[0].inner.blobs[0][31] ^= 1),
    ];
    for (name, mutate) in cases {
        let mut block = valid.clone();
        mutate(&mut block);
        let factory = create_test_provider_factory_with_node_types::<BscNode>(Arc::new(
            crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet()),
        ));
        let provider = BlockchainProvider::with_latest(
            factory,
            SealedHeader::seal_slow(Header { number: 9, ..Default::default() }),
        )
        .unwrap();
        provider.canonical_in_memory_state().update_chain(NewCanonicalChain::Commit {
            new: vec![ExecutedBlock {
                recovered_block: Arc::new(RecoveredBlock::new_unhashed(
                    block,
                    vec![Address::ZERO; 3],
                )),
                ..Default::default()
            }],
        });
        let api = BlobApiImpl::new(testing_pool(), provider, false);
        let responses = api.get_blob_sidecars("10".into(), Some(false)).await.unwrap();
        assert_eq!(responses.len(), 1, "{name}");
        let valid_sidecars = valid.body.sidecars.as_ref().unwrap();
        assert_sidecar(&responses[0], &valid, &valid_sidecars[1], false);
        assert!(
            api.get_blob_sidecar_by_tx_hash(valid_sidecars[0].tx_hash, None)
                .await
                .unwrap()
                .is_none(),
            "{name}"
        );
    }
}

#[tokio::test]
async fn canonical_sidecars_follow_reorg_before_persistence() {
    let old = blob_block(100);
    let new = blob_block(101);
    // The same blob transactions can move to a different canonical block.
    let execute = |block: BscBlock| ExecutedBlock {
        recovered_block: Arc::new(RecoveredBlock::new_unhashed(block, vec![Address::ZERO; 3])),
        ..Default::default()
    };
    let old_executed = execute(old.clone());
    let new_executed = execute(new.clone());
    let factory = create_test_provider_factory_with_node_types::<BscNode>(Arc::new(
        crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet()),
    ));
    let provider = BlockchainProvider::with_latest(
        factory,
        SealedHeader::seal_slow(Header { number: 9, ..Default::default() }),
    )
    .unwrap();
    provider
        .canonical_in_memory_state()
        .update_chain(NewCanonicalChain::Commit { new: vec![old_executed.clone()] });
    let api = BlobApiImpl::new(testing_pool(), provider.clone(), false);
    let before = api.get_blob_sidecars("10".into(), Some(false)).await.unwrap();
    assert_eq!(before.len(), 2);
    assert_sidecar(&before[0], &old, &old.body.sidecars.as_ref().unwrap()[0], false);
    provider.canonical_in_memory_state().update_chain(NewCanonicalChain::Reorg {
        old: vec![old_executed],
        new: vec![new_executed],
    });
    let after = api.get_blob_sidecars("10".into(), Some(false)).await.unwrap();
    assert_eq!(after.len(), 2);
    assert_ne!(before[0].block_hash, after[0].block_hash);
    for (response, sidecar) in after.iter().zip(new.body.sidecars.as_ref().unwrap()) {
        assert_sidecar(response, &new, sidecar, false);
        let by_tx =
            api.get_blob_sidecar_by_tx_hash(sidecar.tx_hash, Some(false)).await.unwrap().unwrap();
        assert_sidecar(&by_tx, &new, sidecar, false);
    }
}
