use super::util::NativeBlockEnv;
use crate::{
    chainspec::BscChainSpec,
    consensus::{
        eip4844::next_block_excess_blob_gas_with_mendel,
        parlia::{Parlia, EMPTY_REQUESTS_HASH, EMPTY_WITHDRAWALS_HASH},
    },
    hardforks::BscHardforks,
    node::{
        evm::config::{BscBlockExecutionCtx, BscBlockExecutorFactory},
        miner::util::finalize_new_header,
        primitives::{BscBlock, BscBlockBody},
    },
};
use alloy_consensus::{proofs, BlockBody, Header, Transaction, TxReceipt, EMPTY_OMMER_ROOT_HASH};
use alloy_eips::merge::BEACON_NONCE;
use alloy_primitives::{keccak256, Bloom, Bytes, B256};
use alloy_rpc_types::Withdrawals;
use reth_bsc_evm::env::BscEvmEnv;
use reth_chainspec::{EthChainSpec, EthereumHardforks};
use reth_ethereum_primitives::{calculate_receipt_root_no_memo, Receipt, TransactionSigned};
use reth_evm::{
    execute::{BlockAssembler, BlockAssemblerInput},
    BlockExecutionError, BlockExecutorFactory,
};
use reth_primitives_traits::{logs_bloom, SealedHeader};
use reth_provider::{BlockExecutionResult, StateProvider};
use reth_trie_common::bundle_state::BundleState;
use std::sync::{Arc, LazyLock};

// Independent, bounded workers: finite body-root work must not queue behind a streaming
// miner/import state-root task. Reuse these workers instead of spawning threads per block.
static BODY_ROOT_POOL: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .thread_name(|i| format!("bsc-body-root-{i}"))
        .build()
        .map_err(|err| tracing::warn!(%err, "Body-root workers unavailable; using serial roots"))
        .ok()
});

fn body_roots_and_bloom(
    transactions: &[TransactionSigned],
    receipts: &[Receipt],
) -> (B256, B256, Bloom) {
    let transaction_root = || {
        // TODO(perf): cache canonical EIP-2718 transaction bytes across pool/build attempts
        // and use ordered_trie_root_encoded to avoid repeated serialization. Blob network
        // wrappers/sidecars are not the canonical bytes committed by the transaction root.
        proofs::calculate_transaction_root(transactions)
    };
    let receipt_root_and_bloom = || {
        let receipts_with_bloom =
            receipts.iter().map(TxReceipt::with_bloom_ref).collect::<Vec<_>>();
        let root = alloy_consensus::proofs::calculate_receipt_root(&receipts_with_bloom);
        let bloom = receipts_with_bloom.iter().fold(Bloom::ZERO, |bloom, r| bloom | r.bloom_ref());
        (root, bloom)
    };
    // Empty/system-only fallback blocks are cheap; avoid dispatching work to the pool.
    let (transactions_root, (receipts_root, logs_bloom)) =
        if transactions.len() <= 1 && receipts.len() <= 1 {
            (transaction_root(), receipt_root_and_bloom())
        } else if let Some(pool) = BODY_ROOT_POOL.as_ref() {
            pool.install(|| rayon::join(transaction_root, receipt_root_and_bloom))
        } else {
            (transaction_root(), receipt_root_and_bloom())
        };
    (transactions_root, receipts_root, logs_bloom)
}

/// BSC block assembler input that mirrors BlockAssemblerInput but is not #[non_exhaustive]
///
/// This allows us to construct the input in external crates without being limited by
/// the #[non_exhaustive] attribute on the original BlockAssemblerInput.
pub struct BscBlockAssemblerInput<'a, 'b, F: BlockExecutorFactory + 'a, H = Header> {
    /// Configuration of EVM used when executing the block.
    pub evm_env: F::EvmEnv,
    /// BlockExecutorFactory::ExecutionCtx used to execute the block.
    pub execution_ctx: F::ExecutionCtx<'a>,
    /// Parent block header.
    pub parent: &'a SealedHeader<H>,
    /// Transactions that were executed in this block.
    pub transactions: Vec<F::Transaction>,
    /// Output of block execution.
    pub output: &'b BlockExecutionResult<F::Receipt>,
    /// BundleState after the block execution.
    pub bundle_state: &'b BundleState,
    /// Provider with access to state.
    pub state_provider: &'b dyn StateProvider,
    /// State root for this block.
    pub state_root: alloy_primitives::B256,
}

/// Block assembler for BSC, mainly for support BscBlockExecutionCtx.
#[derive(Clone)]
pub struct BscBlockAssembler<ChainSpec = BscChainSpec> {
    /// The chainspec.
    pub chain_spec: Arc<ChainSpec>,
    /// Extra data to use for the blocks.
    pub extra_data: Bytes,
    /// Parlia consensus instance.
    pub(crate) parlia: Arc<Parlia<ChainSpec>>,
}

impl<ChainSpec> BscBlockAssembler<ChainSpec>
where
    ChainSpec: EthChainSpec + BscHardforks + 'static,
{
    pub fn new(chain_spec: Arc<ChainSpec>) -> Self {
        Self {
            chain_spec: chain_spec.clone(),
            extra_data: Default::default(),
            parlia: Arc::new(Parlia::new(chain_spec, 200)),
        }
    }

    /// Assemble the block body only — build header fields and transaction/receipt roots but
    /// skip consensus finalization of difficulty, validators, attestation and seal.
    ///
    /// Keeps the environment's raw difficulty and mix hash. Extra data comes from
    /// the execution context, falling back to the assembler default when empty.
    ///
    /// Callers must invoke `finalize_new_header()` later (e.g. in `pick_best_payload()`)
    /// once the best payload has been chosen and all FF votes have been collected.
    pub fn assemble_block_body_only(
        &self,
        input: BscBlockAssemblerInput<'_, '_, BscBlockExecutorFactory>,
    ) -> Result<crate::node::primitives::BscBlock, BlockExecutionError> {
        let BscBlockAssemblerInput {
            evm_env,
            execution_ctx: ctx,
            parent,
            transactions,
            output: BlockExecutionResult { receipts, requests: _, gas_used, .. },
            state_root,
            ..
        } = input;

        let eth_ctx = ctx.as_eth_context();
        let timestamp = evm_env.block.timestamp().saturating_to();
        let (transactions_root, receipts_root, logs_bloom) =
            body_roots_and_bloom(&transactions, receipts);
        let block_number = evm_env.block.number().saturating_to();

        let mut withdrawals_root = None;
        let mut withdrawals = None;
        let mut parent_beacon_block_root = None;
        let mut requests_hash = None;
        if BscHardforks::is_cancun_active_at_timestamp(
            self.chain_spec.as_ref(),
            block_number,
            timestamp,
        ) {
            withdrawals_root = Some(EMPTY_WITHDRAWALS_HASH);
            withdrawals = Some(Withdrawals::new(vec![]));
            if self.chain_spec.is_bohr_active_at_timestamp(block_number, timestamp) {
                parent_beacon_block_root = Some(B256::default());
            }
            if self.chain_spec.is_prague_active_at_block_and_timestamp(block_number, timestamp) {
                requests_hash = Some(EMPTY_REQUESTS_HASH);
            }
        }

        let mut excess_blob_gas = None;
        let mut blob_gas_used = None;

        if BscHardforks::is_cancun_active_at_timestamp(
            self.chain_spec.as_ref(),
            block_number,
            timestamp,
        ) {
            blob_gas_used =
                Some(transactions.iter().map(|tx| tx.blob_gas_used().unwrap_or_default()).sum());
            excess_blob_gas = next_block_excess_blob_gas_with_mendel(
                self.chain_spec.as_ref(),
                block_number,
                timestamp,
                parent.header(),
                self.chain_spec.blob_params_at_timestamp(timestamp),
            );
        }

        let base_fee_per_gas = if self.chain_spec.is_london_active_at_block(block_number) {
            Some(evm_env.block.basefee.saturating_to())
        } else {
            None
        };

        let extra_data = {
            let ctx_extra = eth_ctx.extra_data.clone();
            if ctx_extra.is_empty() {
                self.extra_data.clone()
            } else {
                ctx_extra
            }
        };

        let header = Header {
            parent_hash: eth_ctx.parent_hash,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            beneficiary: evm_env.block.beneficiary(),
            state_root,
            transactions_root,
            receipts_root,
            withdrawals_root,
            logs_bloom,
            timestamp,
            // Header fields are distinct from the RPC opcode-0x44 view.
            mix_hash: evm_env.header_mix_hash,
            nonce: BEACON_NONCE.into(),
            base_fee_per_gas,
            number: block_number,
            gas_limit: evm_env.block.gas_limit(),
            difficulty: evm_env.header_difficulty,
            gas_used: *gas_used,
            extra_data,
            parent_beacon_block_root,
            blob_gas_used,
            excess_blob_gas,
            requests_hash,
            block_access_list_hash: Default::default(),
            slot_number: None,
        };

        tracing::debug!(
            "Assembled block body only (pre-finalize), block_number={}, parent_hash=0x{:x}, txs={}",
            header.number,
            header.parent_hash,
            transactions.len()
        );

        Ok(BscBlock {
            header,
            body: BscBlockBody {
                inner: BlockBody { transactions, ommers: Default::default(), withdrawals },
                sidecars: None,
            },
        })
    }
}

impl<F, ChainSpec> BlockAssembler<F> for BscBlockAssembler<ChainSpec>
where
    F: 'static
        + for<'a> BlockExecutorFactory<
            ExecutionCtx<'a> = BscBlockExecutionCtx<'a>,
            Transaction = TransactionSigned,
            Receipt = Receipt,
            EvmEnv = BscEvmEnv,
        >,
    ChainSpec: EthChainSpec + EthereumHardforks + crate::hardforks::BscHardforks + 'static,
{
    type Block = crate::node::primitives::BscBlock;

    // BscBlockBuilder uses assemble_block_body_only for deferred consensus finalization.
    fn assemble_block(
        &self,
        input: BlockAssemblerInput<'_, '_, F>,
    ) -> Result<crate::node::primitives::BscBlock, BlockExecutionError> {
        // Get snapshot provider, return error if not available
        let snapshot_provider = crate::shared::get_snapshot_provider()
            .cloned()
            .ok_or_else(|| BlockExecutionError::msg("Snapshot provider not available"))?;

        let BlockAssemblerInput {
            evm_env,
            execution_ctx: ctx,
            parent,
            transactions,
            output: BlockExecutionResult { receipts, requests, gas_used, .. },
            state_root,
            ..
        } = input;

        // Use the base EthBlockExecutionCtx for compatibility
        let eth_ctx = ctx.as_eth_context();
        let timestamp = evm_env.block.timestamp().saturating_to();
        let transactions_root = proofs::calculate_transaction_root(&transactions);
        let receipts_root = calculate_receipt_root_no_memo(receipts);
        let logs_bloom = logs_bloom(receipts.iter().flat_map(Receipt::logs));
        let block_number = evm_env.block.number().saturating_to();

        let withdrawals: Option<Withdrawals> =
            self.chain_spec.is_shanghai_active_at_timestamp(timestamp).then(|| {
                let v = eth_ctx.withdrawals.clone().map(|w| w.into_owned()).unwrap_or_default();
                Withdrawals::new(v)
            });

        let withdrawals_root =
            withdrawals.as_deref().map(|w| proofs::calculate_withdrawals_root(w));
        let requests_hash = self
            .chain_spec
            .is_prague_active_at_block_and_timestamp(block_number, timestamp)
            .then(|| requests.requests_hash());

        let mut excess_blob_gas = None;
        let mut blob_gas_used = None;

        if BscHardforks::is_cancun_active_at_timestamp(&*self.chain_spec, block_number, timestamp) {
            blob_gas_used =
                Some(transactions.iter().map(|tx| tx.blob_gas_used().unwrap_or_default()).sum());
            excess_blob_gas = next_block_excess_blob_gas_with_mendel(
                self.chain_spec.as_ref(),
                block_number,
                timestamp,
                parent.header(),
                self.chain_spec.blob_params_at_timestamp(timestamp),
            );
        }

        // baseFee should only be set after London fork (EIP-1559)
        let base_fee_per_gas = if self.chain_spec.is_london_active_at_block(block_number) {
            Some(evm_env.block.basefee.saturating_to())
        } else {
            None
        };

        let extra_data = {
            let ctx_extra = eth_ctx.extra_data.clone();
            if ctx_extra.is_empty() {
                self.extra_data.clone()
            } else {
                ctx_extra
            }
        };

        // Serialize header fields, not an RPC-specific opcode representation.
        let (difficulty, mix_hash) = {
            let _block = &evm_env.block;
            (evm_env.header_difficulty, evm_env.header_mix_hash)
        };
        let mut header = Header {
            parent_hash: eth_ctx.parent_hash,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            beneficiary: evm_env.block.beneficiary(),
            state_root,
            transactions_root,
            receipts_root,
            withdrawals_root,
            logs_bloom,
            timestamp,
            mix_hash,
            nonce: BEACON_NONCE.into(),
            base_fee_per_gas,
            number: evm_env.block.number().saturating_to(),
            gas_limit: evm_env.block.gas_limit(),
            difficulty,
            gas_used: *gas_used,
            extra_data,
            parent_beacon_block_root: eth_ctx.parent_beacon_block_root,
            blob_gas_used,
            excess_blob_gas,
            requests_hash,
            block_access_list_hash: Default::default(),
            slot_number: None,
        };

        {
            // finalize_new_header
            let parent_header = crate::node::evm::util::get_header_by_hash_from_cache(
                &header.parent_hash,
            )
            .ok_or(BlockExecutionError::msg("Failed to get header from global header reader"))?;
            let parent_header = SealedHeader::new(parent_header, header.parent_hash);
            let parent_snap = snapshot_provider
                .snapshot_by_hash(&header.parent_hash)
                .ok_or(BlockExecutionError::msg("Failed to get snapshot from snapshot provider"))?;
            let block_timestamp_ms = self.parlia.block_time_for_ramanujan_fork(
                &parent_snap,
                parent_header.header(),
                &header,
            );
            finalize_new_header(
                self.parlia.clone(),
                &parent_snap,
                &parent_header,
                &mut header,
                &snapshot_provider,
                block_timestamp_ms,
                None,
            )
            .map_err(|e| BlockExecutionError::msg(format!("Failed to finalize header: {}", e)))?;

            let header_hash = keccak256(alloy_rlp::encode(&header));
            tracing::debug!("Succeed to finalize header, block_number={}, hash=0x{:x}, parent_hash=0x{:x}, txs={}", 
                header.number, header_hash, header.parent_hash, transactions.len())
        }

        Ok(BscBlock {
            header,
            body: BscBlockBody {
                inner: BlockBody { transactions, ommers: Default::default(), withdrawals },
                sidecars: None,
            },
        })
    }
}

impl<ChainSpec> std::fmt::Debug for BscBlockAssembler<ChainSpec> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BscBlockAssembler")
            .field("chain_spec", &"Arc<ChainSpec>")
            .field("extra_data", &self.extra_data)
            .field("parlia", &"Arc<Parlia<ChainSpec>>")
            .finish()
    }
}

#[cfg(test)]
mod body_root_tests {
    use super::*;
    use alloy_consensus::{TxLegacy, TxType};
    use alloy_primitives::{Address, Log, Signature, TxKind, U256};

    #[test]
    fn frame_receipt_root_commits_to_payer_and_blooms_frame_logs() {
        use alloy_consensus::{ReceiptEnvelope, TxEip8141};
        use alloy_eips::eip8141::{
            Frame, FrameGasUsed, FrameReceipt, FrameReceiptPayload, FrameStatus,
        };
        use alloy_primitives::Sealable;

        let sender = Address::repeat_byte(0x11);
        let tx = TransactionSigned::Eip8141(
            TxEip8141 { sender, frames: vec![Frame::default()], ..Default::default() }.seal_slow(),
        );
        let log = Log::new_unchecked(sender, vec![B256::repeat_byte(1)], Bytes::new());
        let envelope = |payer| {
            ReceiptEnvelope::Eip8141(
                FrameReceiptPayload {
                    cumulative_gas_used: 30_000,
                    payer,
                    frame_receipts: vec![FrameReceipt {
                        status: FrameStatus::Success,
                        gas_used: FrameGasUsed { execution: 20_000, state: 1_000 },
                        logs: vec![log.clone()],
                    }],
                }
                .into(),
            )
        };
        let receipt = Receipt::from_envelope(envelope(sender));
        let expected = proofs::calculate_receipt_root(&[envelope(sender)]);
        let (_, root, bloom) = body_roots_and_bloom(&[tx], std::slice::from_ref(&receipt));
        assert_eq!(root, expected);
        assert_eq!(calculate_receipt_root_no_memo(&[receipt]), expected);
        assert_eq!(bloom, logs_bloom([&log]));
        let sponsored = Receipt::from_envelope(envelope(Address::repeat_byte(0x22)));
        assert_ne!(calculate_receipt_root_no_memo(&[sponsored]), expected);
    }

    #[test]
    fn parallel_body_roots_match_serial_with_logs_and_index_boundaries() {
        for len in [0, 1, 2, 127, 128, 129, 2048] {
            let transactions: Vec<_> = (0..len)
                .map(|i| {
                    TransactionSigned::new_unhashed(
                        TxLegacy {
                            nonce: i as u64,
                            gas_limit: 100_000,
                            gas_price: 1,
                            to: TxKind::Call(Address::repeat_byte(0x42)),
                            input: Bytes::from(vec![i as u8; 80]),
                            ..Default::default()
                        }
                        .into(),
                        Signature::new(U256::from(1), U256::from(2), false),
                    )
                })
                .collect();
            let receipts: Vec<_> = (0..len)
                .map(|i| {
                    Receipt::standard(
                        TxType::Legacy,
                        true,
                        (i as u64 + 1) * 21_000,
                        vec![Log::new_unchecked(
                            Address::repeat_byte(0x12),
                            vec![B256::repeat_byte(i as u8)],
                            Bytes::from_static(b"body-root-test"),
                        )],
                    )
                })
                .collect();
            let with_bloom: Vec<_> = receipts.iter().map(TxReceipt::with_bloom_ref).collect();
            let expected = (
                proofs::calculate_transaction_root(&transactions),
                alloy_consensus::proofs::calculate_receipt_root(&with_bloom),
                with_bloom.iter().fold(Bloom::ZERO, |bloom, r| bloom | r.bloom_ref()),
            );
            assert_eq!(body_roots_and_bloom(&transactions, &receipts), expected, "len={len}");
        }
    }
}
