use super::{Parlia, EMPTY_WITHDRAWALS_HASH};
use crate::{
    consensus::{eip4844::is_blob_eligible_block, parlia::util::calculate_millisecond_timestamp},
    hardforks::BscHardforks,
    BscBlock, BscBlockBody,
};
use alloy_consensus::{Header, Transaction, EMPTY_OMMER_ROOT_HASH};
use alloy_eips::eip4844::{DATA_GAS_PER_BLOB, MAX_DATA_GAS_PER_BLOCK_DENCUN};
use alloy_primitives::B256;
use reth::{
    consensus::{Consensus, ConsensusError, HeaderValidator},
    primitives::SealedHeader,
};
use reth_chainspec::{EthChainSpec, EthereumHardfork, EthereumHardforks};
use reth_primitives_traits::{Block, GotExpected};
use std::{sync::Arc, time::SystemTime};

const MAX_RLP_BLOCK_SIZE_OSAKA: usize = 8 * 1024 * 1024;

#[inline]
fn validate_osaka_block_size(rlp_length: usize) -> Result<(), ConsensusError> {
    if rlp_length > MAX_RLP_BLOCK_SIZE_OSAKA {
        return Err(ConsensusError::BlockTooLarge {
            rlp_length,
            max_rlp_length: MAX_RLP_BLOCK_SIZE_OSAKA,
        });
    }
    Ok(())
}

pub const fn validate_header_gas(header: &Header) -> Result<(), ConsensusError> {
    if header.gas_used > header.gas_limit {
        return Err(ConsensusError::HeaderGasUsedExceedsGasLimit {
            gas_used: header.gas_used,
            gas_limit: header.gas_limit,
        })
    }
    Ok(())
}

/// Ensure the base fee is absent before London and zero from London on.
#[inline]
pub fn validate_header_base_fee<ChainSpec: EthereumHardforks>(
    header: &Header,
    chain_spec: &ChainSpec,
) -> Result<(), ConsensusError> {
    let london =
        chain_spec.is_ethereum_fork_active_at_block(EthereumHardfork::London, header.number);
    match (london, header.base_fee_per_gas) {
        (false, None) | (true, Some(0)) => Ok(()),
        (false, Some(got)) => Err(ConsensusError::msg(format!(
            "invalid baseFee before fork: have {got}, expected 'nil'"
        ))),
        (true, None) => Err(ConsensusError::BaseFeeMissing),
        (true, Some(got)) => Err(ConsensusError::BaseFeeDiff(GotExpected { got, expected: 0 })),
    }
}

/// Validate the 4844 header of BSC block.
/// Compared to Ethereum, BSC block doesn't have `parent_beacon_block_root`.
pub fn validate_4844_header_of_bsc<ChainSpec: BscHardforks>(
    header: &SealedHeader,
    chain_spec: &ChainSpec,
) -> Result<(), ConsensusError> {
    let blob_gas_used = header.blob_gas_used.ok_or(ConsensusError::BlobGasUsedMissing)?;
    let excess_blob_gas = header.excess_blob_gas.ok_or(ConsensusError::ExcessBlobGasMissing)?;

    // BEP-657: After Mendel, non-eligible blocks must have blob_gas_used == 0
    if !is_blob_eligible_block(chain_spec, header.number, header.timestamp) && blob_gas_used != 0 {
        return Err(ConsensusError::Other(Arc::new(std::io::Error::other(format!(
            "blob transactions not allowed in block {} (N % {} != 0)",
            header.number,
            crate::consensus::eip4844::BLOB_ELIGIBLE_BLOCK_INTERVAL
        )))));
    }

    if blob_gas_used > MAX_DATA_GAS_PER_BLOCK_DENCUN {
        return Err(ConsensusError::BlobGasUsedExceedsMaxBlobGasPerBlock {
            blob_gas_used,
            max_blob_gas_per_block: MAX_DATA_GAS_PER_BLOCK_DENCUN,
        })
    }

    if blob_gas_used % DATA_GAS_PER_BLOB != 0 {
        return Err(ConsensusError::BlobGasUsedNotMultipleOfBlobGasPerBlob {
            blob_gas_used,
            blob_gas_per_blob: DATA_GAS_PER_BLOB,
        })
    }

    // `excess_blob_gas` must also be a multiple of `DATA_GAS_PER_BLOB`. This will be checked later
    // (via `calculate_excess_blob_gas`), but it doesn't hurt to catch the problem sooner.
    if excess_blob_gas % DATA_GAS_PER_BLOB != 0 {
        return Err(ConsensusError::BlobGasUsedNotMultipleOfBlobGasPerBlob {
            blob_gas_used: excess_blob_gas,
            blob_gas_per_blob: DATA_GAS_PER_BLOB,
        })
    }

    Ok(())
}

#[inline]
fn present_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("system time before unix epoch")
        .as_secs()
}

#[inline]
fn validate_header_not_from_future(
    header: &SealedHeader,
    present_timestamp_secs: u64,
) -> Result<(), ConsensusError> {
    // Keep parity with go-bsc: only second-level timestamp is checked here.
    if header.timestamp > present_timestamp_secs {
        return Err(ConsensusError::TimestampIsInFuture {
            timestamp: header.timestamp,
            present_timestamp: present_timestamp_secs,
        });
    }
    Ok(())
}

#[inline]
fn validate_mix_digest_for_parlia(
    header: &SealedHeader,
    lorentz_active: bool,
) -> Result<(), ConsensusError> {
    if !lorentz_active {
        if header.mix_hash != B256::ZERO {
            return Err(ConsensusError::Other(Arc::new(std::io::Error::other(
                "non-zero mix digest",
            ))));
        }
        return Ok(());
    }

    // In Lorentz+, mix digest carries the millisecond remainder. It must not overflow seconds.
    if calculate_millisecond_timestamp(header) / 1000 != header.timestamp {
        return Err(ConsensusError::Other(Arc::new(std::io::Error::other(
            "invalid mix digest milliseconds component",
        ))));
    }
    Ok(())
}

#[inline]
fn validate_withdrawals_root_for_bsc(
    header: &SealedHeader,
    cancun_active: bool,
) -> Result<(), ConsensusError> {
    if !cancun_active {
        if header.withdrawals_root.is_some() {
            return Err(ConsensusError::WithdrawalsRootUnexpected);
        }
        return Ok(());
    }

    let got = header.withdrawals_root.ok_or(ConsensusError::WithdrawalsRootMissing)?;
    if got != EMPTY_WITHDRAWALS_HASH {
        return Err(ConsensusError::BodyWithdrawalsRootDiff(
            GotExpected { got, expected: EMPTY_WITHDRAWALS_HASH }.into(),
        ));
    }
    Ok(())
}

#[inline]
fn validate_requests_hash_for_bsc(
    header: &SealedHeader,
    prague_active: bool,
) -> Result<(), ConsensusError> {
    if prague_active {
        if header.requests_hash.is_none() {
            return Err(ConsensusError::RequestsHashMissing);
        }
    } else if header.requests_hash.is_some() {
        return Err(ConsensusError::RequestsHashUnexpected);
    }
    Ok(())
}

/// Check the BAL commitment and the expected BSC slot independently.
#[inline]
fn validate_optional_trailing_fields_for_bsc(
    header: &SealedHeader,
    amsterdam: bool,
    expected_slot: Option<u64>,
) -> Result<(), ConsensusError> {
    if amsterdam {
        if header.block_access_list_hash.is_none() {
            return Err(ConsensusError::msg("header has nil BlockAccessListHash after Amsterdam"));
        }
    } else if let Some(hash) = header.block_access_list_hash {
        return Err(ConsensusError::msg(format!(
            "invalid BlockAccessListHash, have {hash:#x}, expected nil"
        )));
    }
    match (header.slot_number, expected_slot) {
        (None, Some(_)) => {
            return Err(ConsensusError::msg("header has nil SlotNumber after Amsterdam"));
        }
        (Some(slot), None) => {
            return Err(ConsensusError::msg(format!(
                "invalid SlotNumber, have {slot}, expected nil"
            )));
        }
        (Some(slot), Some(want)) if slot != want => {
            return Err(ConsensusError::msg(format!(
                "invalid SlotNumber: have {slot}, want {want}"
            )));
        }
        _ => {}
    }
    Ok(())
}

impl<ChainSpec: EthChainSpec + BscHardforks + std::fmt::Debug + Send + Sync + 'static>
    Parlia<ChainSpec>
{
    /// The standalone checks of go-bsc `VerifyUnsealedHeader`, in its order. Extra data is not
    /// checked (a BidBlock's is replaced by the validator's), nor is the future-timestamp bound
    /// (a bid targets the next slot).
    pub fn validate_unsealed_header_fields(
        &self,
        header: &SealedHeader,
    ) -> Result<(), ConsensusError> {
        let lorentz_active =
            self.spec.is_lorentz_active_at_timestamp(header.number, header.timestamp);
        validate_mix_digest_for_parlia(header, lorentz_active)?;

        if header.ommers_hash != EMPTY_OMMER_ROOT_HASH {
            return Err(ConsensusError::msg("non empty uncle hash"));
        }

        if self.spec.is_bohr_active_at_timestamp(header.number, header.timestamp) {
            if header.parent_beacon_block_root.is_none() ||
                header.parent_beacon_block_root.unwrap() != B256::default()
            {
                return Err(ConsensusError::ParentBeaconBlockRootUnexpected)
            }
        } else if header.parent_beacon_block_root.is_some() {
            return Err(ConsensusError::ParentBeaconBlockRootUnexpected)
        }

        let prague_active =
            self.spec.is_prague_active_at_block_and_timestamp(header.number, header.timestamp);
        validate_requests_hash_for_bsc(header, prague_active)?;

        validate_optional_trailing_fields_for_bsc(
            header,
            self.spec.is_bsc_amsterdam_active(header.number, header.timestamp),
            self.spec.bsc_slot_number(header.number, header.timestamp),
        )?;

        validate_header_base_fee(header, &self.spec)?;

        let cancun_active = BscHardforks::is_cancun_active_at_timestamp(
            &*self.spec,
            header.number,
            header.timestamp,
        );
        if !cancun_active {
            if header.excess_blob_gas.is_some() {
                return Err(ConsensusError::ExcessBlobGasUnexpected)
            }
            if header.blob_gas_used.is_some() {
                return Err(ConsensusError::BlobGasUsedUnexpected)
            }
        }
        validate_withdrawals_root_for_bsc(header, cancun_active)?;
        if cancun_active {
            validate_4844_header_of_bsc(header, &*self.spec)?;
        }

        validate_header_gas(header)
    }
}

impl<ChainSpec: EthChainSpec + BscHardforks + std::fmt::Debug + Send + Sync + 'static>
    HeaderValidator for Parlia<ChainSpec>
{
    fn validate_header(&self, header: &SealedHeader) -> Result<(), ConsensusError> {
        validate_header_not_from_future(header, present_unix_seconds())?;

        self.check_header_extra(header)
            .map_err(|e| ConsensusError::msg(format!("Invalid header extra: {e}")))?;
        self.validate_unsealed_header_fields(header)
    }

    fn validate_header_against_parent(
        &self,
        _header: &SealedHeader,
        _parent: &SealedHeader,
    ) -> Result<(), ConsensusError> {
        // is unused.
        unimplemented!()
    }
}

/// Validate transaction, ommer, and withdrawal commitments independently of fork activation.
/// Header validation separately enforces BSC's fork-specific field requirements.
/// A supplied transaction root must be computed from this body by the caller.
fn validate_body_commitments(
    body: &BscBlockBody,
    header: &Header,
    transaction_root: Option<B256>,
) -> Result<(), ConsensusError> {
    use reth_primitives_traits::BlockBody;

    let ommers_hash = body.calculate_ommers_root();
    if ommers_hash != Some(header.ommers_hash) {
        return Err(ConsensusError::BodyOmmersHashDiff(
            GotExpected {
                got: ommers_hash.unwrap_or(EMPTY_OMMER_ROOT_HASH),
                expected: header.ommers_hash,
            }
            .into(),
        ));
    }

    let transaction_root = transaction_root.unwrap_or_else(|| body.calculate_tx_root());
    if transaction_root != header.transactions_root {
        return Err(ConsensusError::BodyTransactionRootDiff(
            GotExpected { got: transaction_root, expected: header.transactions_root }.into(),
        ));
    }

    match (header.withdrawals_root, body.calculate_withdrawals_root()) {
        (Some(expected), Some(got)) if got != expected => {
            return Err(ConsensusError::BodyWithdrawalsRootDiff(
                GotExpected { got, expected }.into(),
            ));
        }
        (Some(_), Some(_)) | (None, None) => {}
        _ => return Err(ConsensusError::WithdrawalsRootUnexpected),
    }

    Ok(())
}

impl<ChainSpec: EthChainSpec + BscHardforks + std::fmt::Debug + Send + Sync + 'static>
    Consensus<BscBlock> for Parlia<ChainSpec>
{
    fn validate_body_against_header(
        &self,
        body: &<BscBlock as Block>::Body,
        header: &SealedHeader,
    ) -> Result<(), ConsensusError> {
        validate_body_commitments(body, header, None)
    }

    fn validate_block_pre_execution(
        &self,
        block: &reth_primitives_traits::SealedBlock<BscBlock>,
    ) -> Result<(), ConsensusError> {
        self.validate_block_pre_execution_with_tx_root(block, None)
    }

    fn validate_block_pre_execution_with_tx_root(
        &self,
        block: &reth_primitives_traits::SealedBlock<BscBlock>,
        transaction_root: Option<B256>,
    ) -> Result<(), ConsensusError> {
        validate_body_commitments(block.body(), block.header(), transaction_root)?;

        if BscHardforks::is_osaka_active_at_timestamp(&*self.spec, block.number, block.timestamp) {
            validate_osaka_block_size(BscBlock::canonical_rlp_length(
                block.header(),
                block.body(),
            ))?;
            // Note: Individual transaction gas limit validation (EIP-7825) is intentionally
            // NOT performed here because system transactions use i64::MAX gas limit.
            // The validation happens during EVM execution via cfg_env.tx_gas_limit_cap,
            // where system transactions can be properly identified and exempted.
            // This is consistent with go-bsc's block_validator.go behavior.
        }

        // EIP-4844: Shard Blob Transactions
        if BscHardforks::is_cancun_active_at_timestamp(&*self.spec, block.number, block.timestamp) {
            if !is_blob_eligible_block(&*self.spec, block.number, block.timestamp) &&
                block.body().transactions().any(|tx| tx.is_eip4844())
            {
                return Err(ConsensusError::Other(Arc::new(std::io::Error::other(
                    "blob transactions not allowed in this block",
                ))));
            }
            // Check that the blob gas used in the header matches the sum of the blob gas used by
            // each blob tx
            let header_blob_gas_used =
                block.blob_gas_used.ok_or(ConsensusError::BlobGasUsedMissing)?;
            let total_blob_gas: u64 =
                block.body().transactions().map(|tx| tx.blob_gas_used().unwrap_or(0)).sum();
            if total_blob_gas != header_blob_gas_used {
                return Err(ConsensusError::BlobGasUsedDiff(GotExpected {
                    got: header_blob_gas_used,
                    expected: total_blob_gas,
                }));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use reth_primitives_traits::SealedHeader as RethSealedHeader;

    fn sealed(header: Header) -> SealedHeader {
        RethSealedHeader::new(header, B256::ZERO)
    }

    #[test]
    fn osaka_block_size_limit_boundary() {
        // Check the boundary numerically without constructing oversized block payloads.
        assert!(validate_osaka_block_size(MAX_RLP_BLOCK_SIZE_OSAKA - 1).is_ok());
        assert!(validate_osaka_block_size(MAX_RLP_BLOCK_SIZE_OSAKA).is_ok());
        let oversized = MAX_RLP_BLOCK_SIZE_OSAKA + 1;
        assert!(matches!(
            validate_osaka_block_size(oversized),
            Err(ConsensusError::BlockTooLarge { rlp_length, max_rlp_length })
                if rlp_length == oversized && max_rlp_length == MAX_RLP_BLOCK_SIZE_OSAKA
        ));
    }

    /// The Osaka limit applies to go-bsc's `Block.Size()`, which excludes blob sidecars. A
    /// block whose sidecars alone push its network encoding past 8 MiB must not be rejected as
    /// too large by `validate_block_pre_execution`.
    #[test]
    fn osaka_block_size_check_ignores_sidecars() {
        use crate::{
            chainspec::BscChainSpec,
            node::primitives::{BscBlobTransactionSidecar, BscBlockBody},
        };
        use alloy_eips::eip4844::{Blob, BlobTransactionSidecar, Bytes48};
        use reth_primitives_traits::SealedBlock;

        let blobs = 65;
        let sidecar = BscBlobTransactionSidecar {
            inner: BlobTransactionSidecar {
                blobs: vec![Blob::default(); blobs],
                commitments: vec![Bytes48::default(); blobs],
                proofs: vec![Bytes48::default(); blobs],
            },
            block_number: 0,
            block_hash: B256::ZERO,
            tx_index: 0,
            tx_hash: B256::ZERO,
            version: 0,
        };
        // Mainnet activates Osaka at timestamp 1777343400.
        let header = Header { number: 50_000_000, timestamp: 1_777_343_401, ..Default::default() };
        let body = BscBlockBody {
            inner: alloy_consensus::BlockBody {
                transactions: Vec::new(),
                ommers: Vec::new(),
                withdrawals: None,
            },
            sidecars: Some(vec![sidecar]),
        };
        assert!(BscBlock::rlp_length(&header, &body) > MAX_RLP_BLOCK_SIZE_OSAKA);
        assert!(BscBlock::canonical_rlp_length(&header, &body) <= MAX_RLP_BLOCK_SIZE_OSAKA);

        let parlia =
            Parlia::new(Arc::new(BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet())), 200);
        let block = SealedBlock::seal_slow(BscBlock { header, body });
        let result = parlia.validate_block_pre_execution(&block);
        assert!(!matches!(result, Err(ConsensusError::BlockTooLarge { .. })), "{result:?}");
    }

    #[test]
    fn future_timestamp_check_uses_seconds_parity() {
        let header = sealed(Header { timestamp: 101, ..Default::default() });
        assert!(validate_header_not_from_future(&header, 100).is_err());

        let header = sealed(Header { timestamp: 100, ..Default::default() });
        assert!(validate_header_not_from_future(&header, 100).is_ok());
    }

    #[test]
    fn pre_lorentz_requires_zero_mix_digest() {
        let header = sealed(Header { mix_hash: B256::from([1u8; 32]), ..Default::default() });
        assert!(validate_mix_digest_for_parlia(&header, false).is_err());

        let header = sealed(Header { mix_hash: B256::ZERO, ..Default::default() });
        assert!(validate_mix_digest_for_parlia(&header, false).is_ok());
    }

    #[test]
    fn lorentz_mix_digest_milliseconds_must_not_overflow_seconds() {
        // 999ms remainder => valid
        let mut valid_mix = [0u8; 32];
        valid_mix[24..].copy_from_slice(&999u64.to_be_bytes());
        let header =
            sealed(Header { timestamp: 10, mix_hash: B256::from(valid_mix), ..Default::default() });
        assert!(validate_mix_digest_for_parlia(&header, true).is_ok());

        // 1000ms remainder => invalid (would spill into next second)
        let mut invalid_mix = [0u8; 32];
        invalid_mix[24..].copy_from_slice(&1000u64.to_be_bytes());
        let header = sealed(Header {
            timestamp: 10,
            mix_hash: B256::from(invalid_mix),
            ..Default::default()
        });
        assert!(validate_mix_digest_for_parlia(&header, true).is_err());
    }

    #[test]
    fn base_fee_is_nil_before_london_and_zero_after() {
        let spec = crate::chainspec::bsc::bsc_mainnet();
        let check = |number, base_fee_per_gas| {
            validate_header_base_fee(
                &Header { number, base_fee_per_gas, ..Default::default() },
                &spec,
            )
        };
        let london = 31_302_048;

        assert!(check(london - 1, None).is_ok());
        assert!(check(london - 1, Some(0)).is_err());
        assert!(check(london, Some(0)).is_ok());
        assert!(matches!(check(london, None), Err(ConsensusError::BaseFeeMissing)));
        assert!(matches!(check(london, Some(1)), Err(ConsensusError::BaseFeeDiff(_))));
    }

    #[test]
    fn unsealed_header_fields_follow_go_bsc_order() {
        use crate::chainspec::BscChainSpec;
        use reth_chainspec::ChainSpecBuilder;
        let parlia =
            Parlia::new(Arc::new(BscChainSpec::from(ChainSpecBuilder::mainnet().build())), 200);
        let first_error = |header| {
            parlia.validate_unsealed_header_fields(&sealed(header)).unwrap_err().to_string()
        };
        let bad_uncle_and_gas =
            Header { number: 1, ommers_hash: B256::ZERO, gas_used: 1, ..Default::default() };

        assert_eq!(first_error(bad_uncle_and_gas.clone()), "non empty uncle hash");
        assert_eq!(
            first_error(Header { mix_hash: B256::from([1u8; 32]), ..bad_uncle_and_gas }),
            "non-zero mix digest"
        );
    }

    #[test]
    fn cancun_requires_empty_withdrawals_root() {
        let header = sealed(Header::default());
        assert!(matches!(
            validate_withdrawals_root_for_bsc(&header, true),
            Err(ConsensusError::WithdrawalsRootMissing)
        ));

        let header =
            sealed(Header { withdrawals_root: Some(B256::from([1u8; 32])), ..Default::default() });
        assert!(validate_withdrawals_root_for_bsc(&header, true).is_err());

        let header =
            sealed(Header { withdrawals_root: Some(EMPTY_WITHDRAWALS_HASH), ..Default::default() });
        assert!(validate_withdrawals_root_for_bsc(&header, true).is_ok());
    }

    #[test]
    fn pre_cancun_rejects_withdrawals_root() {
        let header =
            sealed(Header { withdrawals_root: Some(EMPTY_WITHDRAWALS_HASH), ..Default::default() });
        assert!(matches!(
            validate_withdrawals_root_for_bsc(&header, false),
            Err(ConsensusError::WithdrawalsRootUnexpected)
        ));
    }

    #[test]
    fn prague_requests_hash_presence_rules() {
        let header = sealed(Header::default());

        assert!(matches!(
            validate_requests_hash_for_bsc(&header, true),
            Err(ConsensusError::RequestsHashMissing)
        ));

        let header =
            sealed(Header { requests_hash: Some(B256::from([2u8; 32])), ..Default::default() });
        assert!(validate_requests_hash_for_bsc(&header, true).is_ok());
        assert!(matches!(
            validate_requests_hash_for_bsc(&header, false),
            Err(ConsensusError::RequestsHashUnexpected)
        ));
    }

    #[test]
    fn rejects_block_access_list_hash_and_slot_number() {
        // Both absent: the only shape honest BSC blocks have today.
        assert!(validate_optional_trailing_fields_for_bsc(&sealed(Header::default()), false, None)
            .is_ok());

        let header = sealed(Header {
            block_access_list_hash: Some(B256::from([3u8; 32])),
            ..Default::default()
        });
        let err = validate_optional_trailing_fields_for_bsc(&header, false, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid BlockAccessListHash"), "unexpected error: {err}");

        let header = sealed(Header { slot_number: Some(7), ..Default::default() });
        let err = validate_optional_trailing_fields_for_bsc(&header, false, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid SlotNumber"), "unexpected error: {err}");
    }

    #[test]
    fn amsterdam_header_requires_bal() {
        let mut header = Header { number: 7, ..Default::default() };
        assert_eq!(
            validate_optional_trailing_fields_for_bsc(&sealed(header.clone()), true, None)
                .unwrap_err()
                .to_string(),
            "header has nil BlockAccessListHash after Amsterdam"
        );
        header.block_access_list_hash = Some(B256::ZERO);
        assert!(validate_optional_trailing_fields_for_bsc(&sealed(header), true, None).is_ok());
    }

    #[test]
    fn bal_is_bound_by_the_parlia_seal() {
        use crate::consensus::parlia::util::hash_with_chain_id;
        let base = Header { number: 1, extra_data: vec![0u8; 97].into(), ..Default::default() };
        let header = Header { block_access_list_hash: Some(B256::ZERO), ..base.clone() };
        assert_ne!(hash_with_chain_id(&base, 56), hash_with_chain_id(&header, 56));
        assert_ne!(base.hash_slow(), header.hash_slow());
    }

    #[test]
    fn amsterdam_slot_matches_height_and_is_signed() {
        use crate::consensus::parlia::util::hash_with_chain_id;
        let mut header = Header {
            number: 7,
            block_access_list_hash: Some(B256::ZERO),
            extra_data: vec![0u8; 97].into(),
            ..Default::default()
        };
        let check = |header: &Header| {
            validate_optional_trailing_fields_for_bsc(&sealed(header.clone()), true, Some(7))
        };
        assert_eq!(
            check(&header).unwrap_err().to_string(),
            "header has nil SlotNumber after Amsterdam"
        );
        header.slot_number = Some(6);
        assert_eq!(check(&header).unwrap_err().to_string(), "invalid SlotNumber: have 6, want 7");
        let wrong_slot = hash_with_chain_id(&header, 56);
        header.slot_number = Some(7);
        assert!(check(&header).is_ok());
        assert_ne!(wrong_slot, hash_with_chain_id(&header, 56));
    }

    /// The check is reached from `validate_unsealed_header_fields` (go-bsc's
    /// `VerifyUnsealedHeader` scope), not just callable in isolation: an otherwise-valid
    /// pre-Cancun header passes, and the same header with a `BlockAccessListHash` does not.
    #[test]
    fn unsealed_header_fields_rejects_trailing_optional_fields() {
        use crate::chainspec::BscChainSpec;
        use reth_chainspec::ChainSpecBuilder;
        let parlia =
            Parlia::new(Arc::new(BscChainSpec::from(ChainSpecBuilder::mainnet().build())), 200);

        // Non-epoch height, vanity+seal extra data, pre-Cancun timestamp: every other optional
        // field is legitimately absent, so this header's only variable is the one under test.
        let valid = Header {
            number: 1,
            timestamp: 1_600_000_000,
            extra_data: vec![0u8; 97].into(),
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            ..Default::default()
        };
        parlia
            .validate_unsealed_header_fields(&sealed(valid.clone()))
            .expect("baseline header must pass");

        let with_bal =
            Header { block_access_list_hash: Some(B256::from([4u8; 32])), ..valid.clone() };
        let err = parlia
            .validate_unsealed_header_fields(&sealed(with_bal))
            .expect_err("BlockAccessListHash must be rejected")
            .to_string();
        assert!(err.contains("invalid BlockAccessListHash"), "unexpected error: {err}");

        let with_slot = Header { slot_number: Some(1), ..valid };
        let err = parlia
            .validate_unsealed_header_fields(&sealed(with_slot))
            .expect_err("SlotNumber must be rejected")
            .to_string();
        assert!(err.contains("invalid SlotNumber"), "unexpected error: {err}");
    }

    /// Regression guard for the BidBlock future-timestamp fix: the sync path (`validate_header`)
    /// applies the wall-clock future bound (go-bsc `verifyHeader`), but the BidBlock admission path
    /// (`validate_unsealed_header_fields`, go-bsc `VerifyUnsealedHeader`) must NOT — a bid's
    /// next-slot timestamp is legitimately in the future when it arrives. If someone re-adds the
    /// future check to the unsealed path, this fails.
    #[test]
    fn unsealed_header_fields_skips_wall_clock_future_check() {
        use crate::chainspec::BscChainSpec;
        use reth_chainspec::ChainSpecBuilder;
        let parlia =
            Parlia::new(Arc::new(BscChainSpec::from(ChainSpecBuilder::mainnet().build())), 200);

        // Far-future timestamp AND empty extra (so check_header_extra would also reject). The
        // discriminating signal is *which* error each path returns first.
        let header = sealed(Header { number: 1, timestamp: u64::MAX / 2, ..Default::default() });

        // Sync path: the future bound is checked first → TimestampIsInFuture.
        assert!(
            matches!(
                parlia.validate_header(&header),
                Err(ConsensusError::TimestampIsInFuture { .. })
            ),
            "sync validate_header must reject a future timestamp"
        );

        // Unsealed/BidBlock path: no future bound → it must NOT be TimestampIsInFuture
        // (it fails later on the empty extra instead).
        if let Err(ConsensusError::TimestampIsInFuture { .. }) =
            parlia.validate_unsealed_header_fields(&header)
        {
            panic!("validate_unsealed_header_fields must NOT apply the wall-clock future bound")
        }
    }
}
