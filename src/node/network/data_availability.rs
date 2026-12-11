use crate::{
    chainspec::BscChainSpec, node::primitives::BscBlobTransactionSidecar, BscBlock, BscBlockBody,
};
use alloy_consensus::Transaction;
use alloy_eips::eip4844::env_settings::EnvKzgSettings;
use eyre::{ensure, WrapErr};
use reth_chainspec::{EthChainSpec, EthereumHardforks};
use std::time::{SystemTime, UNIX_EPOCH};

// Geth-BSC's MinTimeDurationForBlobRequests: 18.2 days, independent of block time.
const BLOB_AVAILABILITY_WINDOW: u64 = 1_572_480;

/// Validate received data before forwarding or submitting it to the engine. A missing
/// sidecar invalidates this response, not the block hash; another peer may supply it.
pub(crate) fn validate_data_availability(
    block: &mut BscBlock,
    chain_spec: &BscChainSpec,
) -> eyre::Result<()> {
    validate_downloaded_body(&block.header, &mut block.body, chain_spec)
}

pub(crate) fn validate_downloaded_body(
    header: &alloy_consensus::Header,
    body: &mut BscBlockBody,
    chain_spec: &(impl EthChainSpec + EthereumHardforks),
) -> eyre::Result<()> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    validate_available_data(header, body, chain_spec, now, true)
}

/// Stored canonical blocks have already passed cryptographic validation. Recheck completeness
/// and correspondence when assembling their network body from the independently pruned blob store.
pub(crate) fn validate_stored_data_availability(
    block: &mut BscBlock,
    chain_spec: &BscChainSpec,
) -> eyre::Result<()> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    validate_available_data(&block.header, &mut block.body, chain_spec, now, false)
}

fn validate_available_data(
    header: &alloy_consensus::Header,
    body: &mut BscBlockBody,
    chain_spec: &(impl EthChainSpec + EthereumHardforks),
    now: u64,
    verify_proofs: bool,
) -> eyre::Result<()> {
    if !chain_spec.is_cancun_active_at_timestamp(header.timestamp) {
        ensure!(body.sidecars.as_ref().is_none_or(Vec::is_empty), "sidecars present before Cancun");
        return Ok(());
    }
    if now.saturating_sub(header.timestamp) > BLOB_AVAILABILITY_WINDOW {
        // Historical sync must not require expired data or persist unchecked sidecars.
        body.sidecars = None;
        return Ok(());
    }

    let sidecars = body.sidecars.as_deref().unwrap_or_default();
    let blob_txs = body.inner.transactions.iter().enumerate().filter(|(_, tx)| tx.is_eip4844());
    let expected = blob_txs.clone().count();
    ensure!(
        sidecars.len() == expected,
        "blob sidecar count mismatch: expected {expected}, got {}",
        sidecars.len()
    );
    let blob_count: usize = sidecars.iter().map(|s| s.inner.blobs.len()).sum();
    let max_blobs = chain_spec
        .blob_params_at_timestamp(header.timestamp)
        .map_or(0, |params| params.max_blob_count);
    ensure!(
        blob_count as u64 <= max_blobs,
        "too many blobs: have {blob_count}, permitted {max_blobs}"
    );
    if sidecars.is_empty() {
        return Ok(());
    }

    let block_hash = header.hash_slow();
    for ((tx_index, tx), sidecar) in blob_txs.zip(sidecars) {
        ensure!(sidecar.version == 0, "unsupported sidecar version at tx {tx_index}");
        ensure!(
            sidecar.block_number == header.number && sidecar.block_hash == block_hash,
            "sidecar block metadata mismatch at tx {tx_index}"
        );
        ensure!(
            sidecar.tx_index == tx_index as u64 && sidecar.tx_hash == *tx.hash(),
            "sidecar transaction metadata mismatch at tx {tx_index}"
        );
        let hashes = tx.blob_versioned_hashes().unwrap_or_default();
        if verify_proofs {
            sidecar
                .inner
                .validate(hashes, EnvKzgSettings::Default.get())
                .wrap_err_with(|| format!("invalid blob sidecar at tx {tx_index}"))?;
        } else {
            ensure!(
                sidecar.inner.blobs.len() == hashes.len() &&
                    sidecar.inner.commitments.len() == hashes.len() &&
                    sidecar.inner.proofs.len() == hashes.len() &&
                    sidecar.inner.versioned_hashes().eq(hashes.iter().copied()),
                "incomplete or mismatched blob sidecar at tx {tx_index}"
            );
        }
    }
    Ok(())
}

/// Validate one sidecar against the body it is stored with, before its bytes are
/// written to the blob store and served as canonical for `tx_hash`.
///
/// Every body write passes through this storage check. Nothing in the header commits to sidecars,
/// so the storage writer independently checks the data against its transaction. The
/// block hash is not checked: it is unknown at write time, and the read path
/// re-attaches the canonical one.
pub(crate) fn validate_sidecar_for_storage(
    body: &BscBlockBody,
    block_number: u64,
    sidecar: &BscBlobTransactionSidecar,
) -> eyre::Result<()> {
    ensure!(sidecar.version == 0, "unsupported sidecar version {}", sidecar.version);
    ensure!(
        sidecar.block_number == block_number,
        "sidecar block number mismatch: expected {block_number}, got {}",
        sidecar.block_number
    );
    let tx = usize::try_from(sidecar.tx_index)
        .ok()
        .and_then(|index| body.inner.transactions.get(index))
        .filter(|tx| *tx.hash() == sidecar.tx_hash)
        .ok_or_else(|| {
            eyre::eyre!("no transaction {} at index {}", sidecar.tx_hash, sidecar.tx_index)
        })?;
    let versioned_hashes =
        tx.blob_versioned_hashes().ok_or_else(|| eyre::eyre!("not a blob transaction"))?;
    sidecar
        .inner
        .validate(versioned_hashes, EnvKzgSettings::Default.get())
        .wrap_err("invalid blob sidecar")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy_consensus::{Header, TxEip4844, TxLegacy};
    use alloy_eips::eip4844::{
        builder::{SidecarBuilder, SimpleCoder},
        Bytes48,
    };
    use alloy_primitives::{Signature, B256, U256};
    use reth_chainspec::ChainSpecBuilder;
    use reth_ethereum_primitives::TransactionSigned;

    fn validate_at(block: &mut BscBlock, chain_spec: &BscChainSpec, now: u64) -> eyre::Result<()> {
        validate_available_data(&block.header, &mut block.body, chain_spec, now, true)
    }

    pub(crate) fn blob_block(timestamp: u64) -> BscBlock {
        let inner =
            SidecarBuilder::<SimpleCoder>::from_slice(b"bsc DA regression").build_4844().unwrap();
        let signature = Signature::new(U256::from(1), U256::from(1), false);
        let mut block = BscBlock {
            header: Header { number: 10, timestamp, ..Default::default() },
            ..Default::default()
        };
        block
            .body
            .inner
            .transactions
            .push(TransactionSigned::new_unhashed(TxLegacy::default().into(), signature));
        let mut sidecars = Vec::new();
        for nonce in 0..2 {
            let tx = TransactionSigned::new_unhashed(
                TxEip4844 {
                    nonce,
                    blob_versioned_hashes: inner.versioned_hashes().collect(),
                    ..Default::default()
                }
                .into(),
                signature,
            );
            sidecars.push(BscBlobTransactionSidecar {
                inner: inner.clone(),
                block_number: block.header.number,
                block_hash: block.header.hash_slow(),
                tx_index: block.body.inner.transactions.len() as u64,
                tx_hash: *tx.hash(),
                version: 0,
            });
            block.body.inner.transactions.push(tx);
        }
        block.body.sidecars = Some(sidecars);
        block
    }

    #[test]
    fn checks_sidecars_against_block_and_transactions() {
        let spec = BscChainSpec::from(ChainSpecBuilder::mainnet().cancun_activated().build());
        let block = blob_block(100);
        validate_at(&mut block.clone(), &spec, 100).unwrap();
        type MutateBlock = fn(&mut BscBlock);
        let cases: &[(&str, MutateBlock)] = &[
            ("missing", |b| b.body.sidecars = None),
            ("extra", |b| {
                let sc = b.body.sidecars.as_mut().unwrap();
                sc.push(sc[0].clone());
            }),
            ("order", |b| b.body.sidecars.as_mut().unwrap().swap(0, 1)),
            ("block number", |b| b.body.sidecars.as_mut().unwrap()[0].block_number += 1),
            ("block hash", |b| b.body.sidecars.as_mut().unwrap()[0].block_hash = B256::ZERO),
            ("tx hash", |b| b.body.sidecars.as_mut().unwrap()[0].tx_hash = B256::ZERO),
            ("tx index", |b| b.body.sidecars.as_mut().unwrap()[0].tx_index = 0),
            ("version", |b| b.body.sidecars.as_mut().unwrap()[0].version = 1),
            ("blob count", |b| b.body.sidecars.as_mut().unwrap()[0].inner.blobs.clear()),
            ("commitment count", |b| {
                b.body.sidecars.as_mut().unwrap()[0].inner.commitments.clear()
            }),
            ("proof count", |b| b.body.sidecars.as_mut().unwrap()[0].inner.proofs.clear()),
            ("commitment", |b| {
                b.body.sidecars.as_mut().unwrap()[0].inner.commitments[0] = Bytes48::ZERO
            }),
            ("proof", |b| b.body.sidecars.as_mut().unwrap()[0].inner.proofs[0] = Bytes48::ZERO),
            ("blob", |b| b.body.sidecars.as_mut().unwrap()[0].inner.blobs[0][31] ^= 1),
            ("max blobs", |b| {
                let sc = &mut b.body.sidecars.as_mut().unwrap()[0];
                sc.inner.blobs.resize(7, sc.inner.blobs[0]);
            }),
        ];
        for (name, mutate) in cases {
            let mut bad = block.clone();
            mutate(&mut bad);
            assert!(validate_at(&mut bad, &spec, 100).is_err(), "{name}");
        }
    }

    #[test]
    fn respects_cancun_and_retention_boundary() {
        let spec = BscChainSpec::from(ChainSpecBuilder::mainnet().cancun_activated().build());
        let mut block = blob_block(100);
        let mut missing = block.clone();
        missing.body.sidecars = None;
        for age in [0, BLOB_AVAILABILITY_WINDOW - 1, BLOB_AVAILABILITY_WINDOW] {
            assert!(validate_at(&mut missing, &spec, 100 + age).is_err());
        }
        validate_at(&mut missing, &spec, 101 + BLOB_AVAILABILITY_WINDOW).unwrap();
        validate_at(&mut block, &spec, 101 + BLOB_AVAILABILITY_WINDOW).unwrap();
        assert!(block.body.sidecars.is_none());
        let pre_cancun =
            BscChainSpec::from(ChainSpecBuilder::mainnet().shanghai_activated().build());
        assert!(validate_at(&mut blob_block(100), &pre_cancun, u64::MAX).is_err());
        validate_at(&mut BscBlock::default(), &pre_cancun, 0).unwrap();
        validate_at(&mut BscBlock::default(), &spec, 0).unwrap();
    }
}
