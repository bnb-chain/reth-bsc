use crate::{
    chainspec::BscChainSpec,
    consensus::{
        eip4844::should_recalculate_excess_blob_gas,
        parlia::{
            provider::EnhancedDbSnapshotProvider, util::calculate_millisecond_timestamp, vote_pool,
            BscForkChoiceRule, HeaderForForkchoice, Parlia,
        },
        ParliaConsensusErr,
    },
    hardforks::BscHardforks,
    metrics::BscFinalityMetrics,
    node::{engine_api::payload::BscPayloadTypes, BscNode},
    shared, BscBlock, BscBlockBody, BscPrimitives,
};
use alloy_consensus::{Header, TxReceipt};
use alloy_eips::Encodable2718;
use alloy_primitives::{Bytes, B256};
use alloy_rpc_types_engine::{ForkchoiceState, PayloadStatusEnum};
use reth::{
    api::FullNodeTypes,
    builder::{components::ConsensusBuilder, BuilderContext},
    consensus::{Consensus, ConsensusError, FullConsensus, HeaderValidator, ReceiptRootBloom},
    consensus_common::validation::{
        validate_against_parent_4844, validate_against_parent_hash_number,
    },
    primitives::{RecoveredBlock, SealedBlock, SealedHeader},
    providers::BlockExecutionResult,
};
use reth_chain_state::{ForkChoiceNotifications, ForkChoiceSubscriptions};
use reth_chainspec::EthChainSpec;
use reth_engine_primitives::ConsensusEngineHandle;
use reth_ethereum_primitives::Receipt;
use reth_primitives_traits::{
    constants::{GAS_LIMIT_BOUND_DIVISOR, MINIMUM_GAS_LIMIT},
    receipt::gas_spent_by_transactions,
    GotExpected,
};
use reth_provider::{BlockNumReader, CanonStateSubscriptions, HeaderProvider};
use std::sync::Arc;

/// A basic Bsc consensus builder.
#[derive(Debug, Default, Clone, Copy)]
#[non_exhaustive]
pub struct BscConsensusBuilder;

impl<Node> ConsensusBuilder<Node> for BscConsensusBuilder
where
    Node: FullNodeTypes<Types = BscNode>,
{
    type Consensus = Arc<dyn FullConsensus<BscPrimitives>>;

    /// return a parlia consensus instance, automatically called by the ComponentsBuilder framework.
    async fn build_consensus(self, ctx: &BuilderContext<Node>) -> eyre::Result<Self::Consensus> {
        let snapshot_provider = create_snapshot_provider(ctx).unwrap_or_else(|e| {
            panic!("Failed to initialize snapshot provider, due to {e}");
        });

        crate::shared::set_snapshot_provider(
            snapshot_provider as Arc<dyn crate::consensus::parlia::SnapshotProvider + Send + Sync>,
        )
        .unwrap_or_else(|_| panic!("Failed to set global snapshot provider"));

        crate::shared::set_header_provider(Arc::new(ctx.provider().clone()))
            .unwrap_or_else(|e| panic!("Failed to set global header provider: {e}"));

        // Subscribe before the engine starts importing blocks. This observer runs on
        // every node, independently of mining and its potentially slow work loop.
        ctx.task_executor().spawn_critical_task(
            "bsc-reorg-metrics",
            super::reorg_metrics::run(
                ctx.provider().subscribe_to_canonical_state(),
                crate::metrics::BscBlockchainMetrics::default(),
            ),
        );

        ctx.task_executor().spawn_critical_task(
            "bsc-finality-metrics",
            track_finality(
                ctx.provider().subscribe_safe_block(),
                ctx.provider().subscribe_finalized_block(),
                BscFinalityMetrics::default(),
            ),
        );

        ctx.task_executor().spawn_critical_task(
            "bsc-finalized-turn-metrics",
            super::reorg_metrics::run_finalized(ctx.provider().clone()),
        );

        Ok(Arc::new(BscConsensus::new(ctx.chain_spec())))
    }
}

/// A single writer follows the Engine's applied values, including changes at the same head.
/// FCU requests can be rejected, adjusted by the finality floor, or answered out of order.
async fn track_finality(
    mut safe: ForkChoiceNotifications,
    mut finalized: ForkChoiceNotifications,
    metrics: BscFinalityMetrics,
) {
    loop {
        let safe_height = safe.borrow_and_update().as_ref().map_or(0, |h| h.number);
        let finalized_height = finalized.borrow_and_update().as_ref().map_or(0, |h| h.number);
        metrics.justified_block_height.set(safe_height as f64);
        metrics.safe_block_height.set(safe_height as f64);
        metrics.finalized_block_height.set(finalized_height as f64);

        let changed = tokio::select! {
            result = safe.changed() => result,
            result = finalized.changed() => result,
        };
        if changed.is_err() {
            return;
        }
    }
}

/// BSC consensus implementation.
///
/// Provides basic checks as outlined in the execution specs.
#[derive(Debug, Clone)]
pub struct BscConsensus<ChainSpec> {
    parlia: Arc<Parlia<ChainSpec>>,
    chain_spec: Arc<ChainSpec>,
}

const GAS_LIMIT_CAPACITY: u64 = 0x7fff_ffff_ffff_ffff;
const GAS_LIMIT_BOUND_DIVISOR_BEFORE_LORENTZ: u64 = 256;

fn validate_bsc_gas_limit_against_parent<ChainSpec: BscHardforks>(
    header: &Header,
    parent: &Header,
    chain_spec: &ChainSpec,
) -> Result<(), ConsensusError> {
    // Keep parity with go-bsc's Parlia checks.
    if header.gas_limit > GAS_LIMIT_CAPACITY {
        return Err(ConsensusError::Other(Arc::new(std::io::Error::other(format!(
            "invalid gasLimit: have {}, max {}",
            header.gas_limit, GAS_LIMIT_CAPACITY
        )))));
    }

    if header.gas_used > header.gas_limit {
        return Err(ConsensusError::HeaderGasUsedExceedsGasLimit {
            gas_used: header.gas_used,
            gas_limit: header.gas_limit,
        });
    }

    let diff = parent.gas_limit.abs_diff(header.gas_limit);
    let bound_divisor =
        if chain_spec.is_lorentz_active_at_timestamp(header.number, header.timestamp) {
            GAS_LIMIT_BOUND_DIVISOR
        } else {
            GAS_LIMIT_BOUND_DIVISOR_BEFORE_LORENTZ
        };
    let limit = parent.gas_limit / bound_divisor;

    if diff >= limit || header.gas_limit < MINIMUM_GAS_LIMIT {
        return Err(ConsensusError::Other(Arc::new(std::io::Error::other(format!(
            "invalid gas limit: have {}, want {} += {}",
            header.gas_limit,
            parent.gas_limit,
            limit.saturating_sub(1)
        )))));
    }

    Ok(())
}

impl<ChainSpec: EthChainSpec + BscHardforks + 'static> BscConsensus<ChainSpec> {
    pub fn new(chain_spec: Arc<ChainSpec>) -> Self {
        Self { parlia: Arc::new(Parlia::new(chain_spec.clone(), 200)), chain_spec }
    }
}

/// header stage validation.
impl<ChainSpec: EthChainSpec + BscHardforks + 'static> HeaderValidator<Header>
    for BscConsensus<ChainSpec>
{
    fn validate_header(&self, header: &SealedHeader) -> Result<(), ConsensusError> {
        // tracing::debug!("Validating header, block_number: {:?}", header.number);
        if let Err(err) = self.parlia.validate_header(header) {
            tracing::warn!(
                "Failed to validate_header, block_number: {}, err: {:?}",
                header.number,
                err
            );
            return Err(err);
        }
        Ok(())
    }

    fn validate_header_against_parent(
        &self,
        header: &SealedHeader,
        parent: &SealedHeader,
    ) -> Result<(), ConsensusError> {
        // tracing::debug!("Validating header against parent, block_number: {:?}", header.number);
        if let Err(err) = validate_against_parent_hash_number(header.header(), parent) {
            tracing::warn!(
                "Failed to validate_against_parent_hash_number, block_number: {}, err: {:?}",
                header.number,
                err
            );
            return Err(err);
        }

        let header_ts = calculate_millisecond_timestamp(header.header());
        let parent_ts = calculate_millisecond_timestamp(parent.header());
        if header_ts <= parent_ts {
            tracing::warn!("Failed to check timestamp, block_number: {}", header.number);
            return Err(ConsensusError::TimestampIsInPast {
                parent_timestamp: parent_ts,
                timestamp: header_ts,
            });
        }

        validate_bsc_gas_limit_against_parent(header.header(), parent.header(), &*self.chain_spec)?;

        // ensure that the blob gas fields for this block
        if BscHardforks::is_cancun_active_at_timestamp(
            &*self.chain_spec,
            header.header().number,
            header.header().timestamp,
        ) {
            if let Some(blob_params) = self.chain_spec.blob_params_at_timestamp(header.timestamp) {
                if self.chain_spec.is_mendel_active_at_timestamp(header.number, header.timestamp) &&
                    !should_recalculate_excess_blob_gas(
                        &*self.chain_spec,
                        header.number,
                        header.timestamp,
                    )
                {
                    let expected = parent.header().excess_blob_gas.unwrap_or(0);
                    let got = header
                        .header()
                        .excess_blob_gas
                        .ok_or(ConsensusError::ExcessBlobGasMissing)?;
                    if got != expected {
                        return Err(ConsensusError::ExcessBlobGasDiff {
                            diff: GotExpected { got, expected },
                            parent_excess_blob_gas: expected,
                            parent_blob_gas_used: parent.header().blob_gas_used.unwrap_or(0),
                        });
                    }
                } else if let Err(err) =
                    validate_against_parent_4844(header.header(), parent.header(), blob_params)
                {
                    tracing::warn!(
                        "Failed to validate_against_parent_4844, block_number: {}, err: {:?}",
                        header.number,
                        err
                    );
                    return Err(err);
                }
            }
        }

        Ok(())
    }
}

impl<ChainSpec: EthChainSpec<Header = Header> + BscHardforks + 'static> Consensus<BscBlock>
    for BscConsensus<ChainSpec>
{
    fn validate_downloaded_body(
        &self,
        header: &SealedHeader,
        body: &mut BscBlockBody,
    ) -> Result<(), ConsensusError> {
        super::network::data_availability::validate_downloaded_body(
            header.header(),
            body,
            self.chain_spec.as_ref(),
        )
        .map_err(|error| ConsensusError::Other(Arc::new(std::io::Error::other(error))))
    }

    fn is_transient_error(&self, error: &ConsensusError) -> bool {
        matches!(error, ConsensusError::TimestampIsInFuture { .. })
    }

    /// live-sync validation.
    fn validate_body_against_header(
        &self,
        body: &BscBlockBody,
        header: &SealedHeader,
    ) -> Result<(), ConsensusError> {
        // tracing::debug!("Validating body against header, block_number: {:?}", header.number);
        self.parlia.validate_body_against_header(body, header)
    }

    /// body stage validation.
    fn validate_block_pre_execution(
        &self,
        block: &SealedBlock<BscBlock>,
    ) -> Result<(), ConsensusError> {
        // tracing::debug!("Validating block pre-execution, block_number: {:?}",
        // block.header().number);
        self.parlia.validate_block_pre_execution(block)
    }

    fn validate_block_pre_execution_with_tx_root(
        &self,
        block: &SealedBlock<BscBlock>,
        transaction_root: Option<B256>,
    ) -> Result<(), ConsensusError> {
        self.parlia.validate_block_pre_execution_with_tx_root(block, transaction_root)
    }
}

impl<ChainSpec: EthChainSpec<Header = Header> + BscHardforks + 'static> FullConsensus<BscPrimitives>
    for BscConsensus<ChainSpec>
{
    /// execution stage validation.
    fn validate_block_post_execution(
        &self,
        block: &RecoveredBlock<BscBlock>,
        result: &BlockExecutionResult<Receipt>,
        _receipt_root_bloom: Option<ReceiptRootBloom>,
        block_access_list_hash: Option<B256>,
    ) -> Result<(), ConsensusError> {
        let receipts = &result.receipts;
        let chain_spec = &self.chain_spec;

        // A supplied sidecar is not evidence of correctness. This hash must come from the
        // independently executed block, including Parlia's deferred system transactions.
        match (block.header().block_access_list_hash, block_access_list_hash) {
            (Some(expected), Some(got)) if got != expected => {
                return Err(ConsensusError::BlockAccessListHashMismatch(
                    GotExpected { got, expected }.into(),
                ));
            }
            (Some(_), None) => return Err(ConsensusError::BlockAccessListHashMissing),
            (None, Some(_)) => return Err(ConsensusError::BlockAccessListHashUnexpected),
            _ => {}
        }

        // Check if gas used matches the value set in header.
        let cumulative_gas_used =
            receipts.last().map(|receipt| receipt.cumulative_gas_used).unwrap_or(0);
        let expected_gas = if chain_spec
            .is_bsc_amsterdam_active(block.header().number, block.header().timestamp)
        {
            result.gas_used
        } else {
            cumulative_gas_used
        };
        if block.header().gas_used != expected_gas {
            return Err(ConsensusError::BlockGasUsed {
                gas: GotExpected { got: expected_gas, expected: block.header().gas_used },
                gas_spent_by_tx: gas_spent_by_transactions(receipts),
            });
        }

        // Before Byzantium, receipts contained state root that would mean that expensive
        // operation as hashing that is required for state root got calculated in every
        // transaction This was replaced with is_success flag.
        // See more about EIP here: https://eips.ethereum.org/EIPS/eip-658
        if chain_spec.is_byzantium_active_at_block(block.header().number) {
            if let Err(error) =
                verify_receipts(block.header().receipts_root, block.header().logs_bloom, receipts)
            {
                let receipts = receipts
                    .iter()
                    .map(|r| Bytes::from(r.with_bloom_ref().encoded_2718()))
                    .collect::<Vec<_>>();
                tracing::debug!(%error, ?receipts, "receipts verification failed");
                return Err(error);
            }
        }

        // BSC repurposes `requestsHash` as an opaque block-source tag rather than an
        // EIP-7685 commitment: since BEP-675, validators stamp MEV-built blocks with
        // `(version, builder address)` while locally built blocks keep the empty
        // requests hash. go-bsc's `Parlia.VerifyRequests` accepts any value and only
        // enforces presence after Prague, so comparing the content against the hash
        // of collected requests would reject canonical builder blocks.
        if chain_spec.is_prague_active_at_block_and_timestamp(
            block.header().number,
            block.header().timestamp,
        ) && block.header().requests_hash.is_none()
        {
            return Err(ConsensusError::RequestsHashMissing);
        }
        Ok(())
    }
}

/// Calculate the receipts root, and compare it against the expected receipts root and logs bloom.
/// This is a direct copy of reth's implementation from:
/// https://github.com/paradigmxyz/reth/blob/616e492c79bb4143071ac6bf0831a249a504359f/crates/ethereum/consensus/src/validation.rs#L71
fn verify_receipts<R: reth_primitives_traits::Receipt>(
    expected_receipts_root: B256,
    expected_logs_bloom: alloy_primitives::Bloom,
    receipts: &[R],
) -> Result<(), reth::consensus::ConsensusError> {
    // Calculate receipts root.
    let receipts_with_bloom = receipts.iter().map(TxReceipt::with_bloom_ref).collect::<Vec<_>>();
    let receipts_root = alloy_consensus::proofs::calculate_receipt_root(&receipts_with_bloom);

    // Calculate header logs bloom.
    let logs_bloom = receipts_with_bloom
        .iter()
        .fold(alloy_primitives::Bloom::ZERO, |bloom, r| bloom | r.bloom_ref());

    compare_receipts_root_and_logs_bloom(
        receipts_root,
        logs_bloom,
        expected_receipts_root,
        expected_logs_bloom,
    )?;

    Ok(())
}

/// Compare the calculated receipts root with the expected receipts root, also compare
/// the calculated logs bloom with the expected logs bloom.
/// This is a direct copy of reth's implementation.
fn compare_receipts_root_and_logs_bloom(
    calculated_receipts_root: B256,
    calculated_logs_bloom: alloy_primitives::Bloom,
    expected_receipts_root: B256,
    expected_logs_bloom: alloy_primitives::Bloom,
) -> Result<(), reth::consensus::ConsensusError> {
    if calculated_receipts_root != expected_receipts_root {
        return Err(reth::consensus::ConsensusError::BodyReceiptRootDiff(
            GotExpected { got: calculated_receipts_root, expected: expected_receipts_root }.into(),
        ));
    }

    if calculated_logs_bloom != expected_logs_bloom {
        return Err(reth::consensus::ConsensusError::BodyBloomLogDiff(
            GotExpected { got: calculated_logs_bloom, expected: expected_logs_bloom }.into(),
        ));
    }

    Ok(())
}

fn create_snapshot_provider<Node>(
    ctx: &BuilderContext<Node>,
) -> eyre::Result<Arc<EnhancedDbSnapshotProvider<Arc<reth_db::DatabaseEnv>>>>
where
    Node: FullNodeTypes<Types = BscNode>,
{
    let datadir = ctx.config().datadir.clone();
    let main_dir = datadir.resolve_datadir(ctx.chain_spec().chain());
    let db_path = main_dir.data_dir().join(crate::consensus::parlia::db::PARLIA_SNAPSHOTS_DIR);
    use reth_db::{init_db, mdbx::DatabaseArguments};
    let snapshot_db = Arc::new(
        init_db(&db_path, DatabaseArguments::new(Default::default()))
            .map_err(|e| eyre::eyre!("Failed to initialize snapshot database: {}", e))?,
    );
    tracing::info!("Succeed to create a separate database instance for persistent snapshots");

    let snapshot_provider = Arc::new(EnhancedDbSnapshotProvider::new(
        snapshot_db,
        2048, // Production LRU cache size
        ctx.chain_spec().clone(),
    ));
    tracing::info!("Succeed to create EnhancedDbSnapshotProvider with backward walking capability");

    Ok(snapshot_provider)
}

/// BSC Fork Choice Engine
///
/// Manages fork choice decisions for BSC/Parlia consensus, including:
/// - Evaluating incoming blocks against current canonical head
/// - Applying fast finality rules (justified/finalized blocks)
/// - Communicating fork choice updates to the consensus engine
#[derive(Debug, Clone)]
pub struct BscForkChoiceEngine<P> {
    /// The provider for reading block information
    pub(crate) provider: P,
    /// The engine handle for communicating with the consensus engine
    pub(crate) engine_handle: ConsensusEngineHandle<BscPayloadTypes>,
    /// Deferred payload budget shared by this node's import paths.
    pub(crate) future_payloads: crate::node::network::block_import::future_payload::Pending,
    /// Chain specification
    chain_spec: Arc<BscChainSpec>,
    /// The fork choice rule
    forkchoice_rule: Arc<BscForkChoiceRule>,
    /// Cache for header total difficulties
    header_td_cache: Arc<
        parking_lot::RwLock<schnellru::LruMap<B256, alloy_primitives::U256, schnellru::ByLength>>,
    >,
    /// Consensus metrics (forkchoice failures)
    consensus_metrics: crate::metrics::BscConsensusMetrics,
}

/// Bound re-evaluation when imports advance the canonical head during TD lookup.
pub(crate) const MAX_FORKCHOICE_ATTEMPTS: usize = 3;

/// A Parlia decision prepared against one exact canonical hash, not an Engine mutation.
pub(crate) struct PreparedForkchoice {
    pub(crate) expected_head: B256,
    pub(crate) state: ForkchoiceState,
    head_number: u64,
}

impl<P> BscForkChoiceEngine<P>
where
    P: BlockNumReader + HeaderProvider<Header = Header> + Clone + Send + Sync,
{
    /// Creates a new `BscForkChoiceEngine` instance.
    pub fn new(
        provider: P,
        engine_handle: ConsensusEngineHandle<BscPayloadTypes>,
        chain_spec: Arc<BscChainSpec>,
    ) -> Self {
        Self {
            provider,
            engine_handle,
            future_payloads: Default::default(),
            chain_spec: chain_spec.clone(),
            forkchoice_rule: Arc::new(BscForkChoiceRule::new(chain_spec)),
            header_td_cache: Arc::new(parking_lot::RwLock::new(schnellru::LruMap::new(
                schnellru::ByLength::new(128),
            ))),
            consensus_metrics: crate::metrics::BscConsensusMetrics::default(),
        }
    }

    /// Returns a reference to the chain specification.
    pub fn chain_spec(&self) -> &Arc<BscChainSpec> {
        &self.chain_spec
    }

    /// Returns Parlia finality for a locally known canonical head, not a remote sync target.
    /// `None` means fast finality or the head snapshot is not available.
    pub(crate) fn finalized_number_at_head(
        &self,
        head_number: u64,
    ) -> Result<Option<u64>, reth_provider::ProviderError> {
        Ok(self
            .provider
            .header_by_number(head_number)?
            .and_then(|head| self.get_finalized_number_and_hash(&head))
            .map(|(number, _)| number))
    }

    /// Updates the fork choice based on the incoming header.
    ///
    /// This function evaluates whether the incoming header should become the new canonical head
    /// according to BSC's fork choice rules (Parlia consensus with fast finality).
    ///
    /// # Arguments
    ///
    /// * `incoming_header` - The incoming header to evaluate for fork choice
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if the fork choice was successfully updated, or an error if the update
    /// failed.
    pub async fn update_forkchoice(
        &self,
        incoming_header: &Header,
    ) -> Result<(), ParliaConsensusErr> {
        tracing::debug!(
            target: "bsc::forkchoice",
            block_number = incoming_header.number,
            block_hash = ?incoming_header.hash_slow(),
            "Updating fork choice with incoming header"
        );

        let source =
            crate::node::miner::startup_diagnostics::handoff_source(incoming_header.hash_slow());
        let mut prepared = self.prepare_forkchoice(incoming_header, None).await?;
        // TD queries can yield to another import. Re-evaluate even on a same-height reorg.
        // The Engine still enforces finality if the head changes after this check.
        let mut attempts = 1;
        loop {
            let actual = self.provider.chain_info()?.best_hash;
            if actual == prepared.expected_head {
                break;
            }
            if attempts == MAX_FORKCHOICE_ATTEMPTS {
                self.consensus_metrics.forkchoice_update_errors_total.increment(1);
                return Err(ParliaConsensusErr::ForkChoiceUpdateError(
                    "canonical head kept changing during forkchoice preparation".into(),
                ));
            }
            prepared = self.prepare_forkchoice(incoming_header, Some(actual)).await?;
            attempts += 1;
        }
        let state = prepared.state;
        let fcu_roundtrip =
            crate::node::miner::startup_diagnostics::HandoffStage::new("fcu_roundtrip", source);
        let outcome = match self.engine_handle.fork_choice_updated_preserving_finality(state).await {
            Ok(response) => match response.payload_status.status {
                PayloadStatusEnum::Invalid { validation_error } => {
                    Err(ParliaConsensusErr::ForkChoiceUpdateError(validation_error))
                }
                _ => Ok(()),
            },
            Err(err) => Err(ParliaConsensusErr::ForkChoiceUpdateError(err.to_string())),
        };

        drop(fcu_roundtrip);
        // Promote future votes now that the block is canonical. This is the
        // import event go-bsc gets from `highestVerifiedBlock`, and vote arrival
        // cannot stand in for it: the vote that would trigger promotion may
        // already have been received and deduped.
        //
        // It has to run *after* the forkchoice update, not before. reth
        // canonicalizes in `on_forkchoice_updated`, never in `on_new_payload`,
        // and `ConsistentProvider::header` resolves a hash only against the
        // canonical in-memory chain or the database. Before the update the block
        // we just imported is in neither, so every vote for it would be judged
        // "still future" and skipped — leaving the next proposer reading an empty
        // `cur_votes`, which is the lag this is meant to remove.
        //
        // A failed update means the block did not become canonical, so there is
        // nothing to promote against.
        if outcome.is_ok() {
            crate::consensus::parlia::vote_pool::promote_future_votes(prepared.head_number);
        }

        outcome
    }

    /// Prepare against one head without mutating Engine state or reporting applied finality.
    pub(crate) async fn prepare_forkchoice(
        &self,
        incoming_header: &Header,
        current_hash: Option<B256>,
    ) -> Result<PreparedForkchoice, ParliaConsensusErr> {
        let source =
            crate::node::miner::startup_diagnostics::handoff_source(incoming_header.hash_slow());
        let preparation = crate::node::miner::startup_diagnostics::HandoffStage::new(
            "forkchoice_prepare",
            source,
        );
        // Retries and local combined imports supply the exact head observed by the caller.
        let current_head = match current_hash {
            Some(hash) => self.provider.header(hash)?,
            None => self.provider.header_by_number(self.provider.chain_info()?.best_number)?,
        }
        .ok_or(ParliaConsensusErr::HeadHashNotFound)?;
        let current_hash = current_head.hash_slow();

        // Determine if we need to reorg using fork choice rules
        let need_reorg = match self.is_need_reorg(incoming_header, &current_head).await {
            Ok(need_reorg) => need_reorg,
            Err(e) => {
                // Bailing here means no forkchoice update is sent and the canonical head stays
                // put, so this must be visible in metrics — callers only log it at warn.
                self.consensus_metrics.forkchoice_update_errors_total.increment(1);
                return Err(e);
            }
        };

        // A preferred head may simply extend the current chain by several blocks.
        // Reorg metrics are recorded from the engine's canonical notifications instead.
        let new_canonical_head = if need_reorg { incoming_header } else { &current_head };

        // Get safe block and finalized block with new canonical head
        // ref: https://github.com/bnb-chain/bsc/blob/f70aaa8399ccee429804eecf3fc4c6fd8d9e6cab/eth/api_backend.go#L72
        let (safe_block_number, safe_block_hash) =
            self.get_justified_number_and_hash(new_canonical_head).unwrap_or((0, B256::ZERO));
        let (finalized_block_number, finalized_block_hash) =
            self.get_finalized_number_and_hash(new_canonical_head).unwrap_or((0, B256::ZERO));

        let state = ForkchoiceState {
            head_block_hash: new_canonical_head.hash_slow(),
            safe_block_hash,
            finalized_block_hash,
        };

        tracing::debug!(
            target: "bsc::forkchoice",
            ?state,
            new_canonical_head_number = new_canonical_head.number,
            new_canonical_head_hash = ?new_canonical_head.hash_slow(),
            incoming_header_number = incoming_header.number,
            incoming_header_hash = ?incoming_header.hash_slow(),
            safe_block_number,
            finalized_block_number,
            "Prepared fork choice"
        );

        drop(preparation);
        Ok(PreparedForkchoice {
            expected_head: current_hash,
            state,
            head_number: new_canonical_head.number,
        })
    }

    /// Determines if a chain reorganization is needed based on fork choice rules.
    ///
    /// This function compares the incoming header with the current canonical header
    /// and decides whether the incoming chain should replace the current canonical chain.
    /// The decision is based on BSC's Parlia consensus rules with fast finality support.
    ///
    /// This function handles TD (Total Difficulty) fetching internally.
    ///
    /// # Arguments
    ///
    /// * `incoming_header` - The incoming header from a potentially better chain
    /// * `current_header` - The current canonical head header
    ///
    /// # Returns
    ///
    /// Returns `Ok(true)` if a reorg is needed (incoming should become canonical),
    /// `Ok(false)` if no reorg is needed (current remains canonical),
    /// or an error if the comparison failed.
    pub async fn is_need_reorg(
        &self,
        incoming_header: &Header,
        current_header: &Header,
    ) -> Result<bool, ParliaConsensusErr> {
        let (incoming_td, current_td) = self.header_td_fcu(incoming_header, current_header).await?;

        let incoming_justified_num =
            self.get_justified_number_and_hash(incoming_header).map(|(num, _)| num).unwrap_or(0);
        let current_justified_num =
            self.get_justified_number_and_hash(current_header).map(|(num, _)| num).unwrap_or(0);

        let incoming_for_fc =
            HeaderForForkchoice::new(incoming_header, incoming_td, incoming_justified_num);
        let current_for_fc =
            HeaderForForkchoice::new(current_header, current_td, current_justified_num);

        self.forkchoice_rule.is_need_reorg(&incoming_for_fc, &current_for_fc)
    }

    /// Gets the justified number and hash from the header's snapshot.
    fn get_justified_number_and_hash(&self, header: &Header) -> Option<(u64, B256)> {
        if !self.chain_spec.is_luban_active_at_block(header.number) {
            return None;
        }

        let hash = header.hash_slow();
        let pair = crate::consensus::parlia::vote_pool::justified_pair_for_hash(&hash);
        if pair.is_none() {
            tracing::warn!(
                target: "bsc::forkchoice",
                header_hash = ?hash,
                "Missing snapshot for header when get justified number and hash"
            );
        }
        pair
    }

    /// Gets the finalized number and hash from the header's snapshot.
    pub(crate) fn get_finalized_number_and_hash(&self, header: &Header) -> Option<(u64, B256)> {
        if !self.chain_spec.is_plato_active_at_block(header.number) {
            return None;
        }

        let sp = shared::get_snapshot_provider()?;

        match sp.snapshot_by_hash(&header.hash_slow()) {
            Some(snap) => {
                let current_justified_number = snap.vote_data.target_number;
                let current_justified_hash = snap.vote_data.target_hash;

                if header.number > 0 && header.number - 1 == current_justified_number {
                    // Use parent snapshot for quorum calculation to avoid
                    // incorrect thresholds during epoch validator-set transitions.
                    if let Some(parent_snap) = sp.snapshot_by_hash(&header.parent_hash) {
                        if !parent_snap.validators.is_empty() {
                            let quorum = usize::div_ceil(parent_snap.validators.len() * 2, 3);
                            let eligible_votes =
                                vote_pool::fetch_vote_by_block_hash(header.hash_slow())
                                    .into_iter()
                                    .filter(|vote| {
                                        vote.data.source_number == current_justified_number &&
                                            vote.data.target_number == header.number
                                    })
                                    .count();
                            if eligible_votes >= quorum {
                                return Some((current_justified_number, current_justified_hash));
                            }
                        }
                    } else {
                        tracing::error!(
                            target: "bsc::forkchoice",
                            parent_hash = ?header.parent_hash,
                            block_number = header.number,
                            "Failed to get parent snapshot for finality check"
                        );
                    }
                }

                Some((snap.vote_data.source_number, snap.vote_data.source_hash))
            }
            None => {
                tracing::warn!(
                    target: "bsc::forkchoice",
                    header_hash = ?header.hash_slow(),
                    "Missing snapshot for header when get finalized number and hash"
                );
                None
            }
        }
    }

    /// Gets the total difficulty for both incoming and current headers.
    ///
    /// This private method queries the total difficulty (TD) from the engine for both headers,
    /// with fallback logic for the incoming header if not found directly.
    async fn header_td_fcu(
        &self,
        incoming: &Header,
        current: &Header,
    ) -> Result<(Option<alloy_primitives::U256>, Option<alloy_primitives::U256>), ParliaConsensusErr>
    {
        let current_td = self.header_td_by_hash(current.hash_slow()).await?;

        // The incoming block is typically not imported yet, so its own hash won't resolve a TD
        // (`header_td_by_hash` would return `Ok(None)`). Derive it from the parent's TD plus the
        // incoming block's own difficulty — the parent is the current head or an
        // already-imported ancestor, so its TD is computable. Fall back to a direct lookup
        // only if the parent is unknown.
        let incoming_td = match self.header_td_by_hash(incoming.parent_hash).await? {
            Some(parent_td) => {
                Some(parent_td.checked_add(incoming.difficulty).ok_or_else(|| {
                    ParliaConsensusErr::internal(
                        reth_engine_primitives::TotalDifficultyError::Overflow {
                            hash: incoming.hash_slow(),
                        },
                    )
                })?)
            }
            None => {
                tracing::debug!(
                    target: "bsc::forkchoice",
                    incoming_number = incoming.number,
                    "parent TD unknown; trying incoming block's own TD"
                );
                self.header_td_by_hash(incoming.hash_slow()).await?
            }
        };
        Ok((incoming_td, current_td))
    }

    /// Resolves exact-hash TD from the engine, retaining successful answers as an optimization.
    /// Eviction and missing ancestry never turn into a height-based chain-weight estimate.
    pub(crate) async fn header_td_by_hash(
        &self,
        hash: B256,
    ) -> Result<Option<alloy_primitives::U256>, ParliaConsensusErr> {
        if let Some(td) = self.header_td_cache.write().get(&hash) {
            return Ok(Some(*td));
        }
        let td = self.engine_handle.query_td(hash).await.map_err(ParliaConsensusErr::internal)?;
        if let Some(td) = td {
            self.header_td_cache.write().insert(hash, td);
        }
        Ok(td)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        consensus::parlia::{
            provider::SnapshotProvider, vote_pool, Snapshot, VoteAddress, VoteData, VoteEnvelope,
            VoteSignature,
        },
        hardforks::bsc::BscHardfork,
    };
    use alloy_consensus::Header;
    use alloy_primitives::{Address, B256};
    use reth_chainspec::{ChainInfo, ChainSpecBuilder, ForkCondition};
    use reth_engine_primitives::BeaconEngineMessage;
    use reth_provider::{BlockHashReader, BlockNumReader, HeaderProvider};
    use std::{
        collections::HashMap,
        sync::{Arc, RwLock},
    };
    use tokio::sync::mpsc;

    #[test]
    fn downloaded_blob_body_requires_recent_sidecars() {
        use crate::node::network::data_availability::tests::blob_block;
        use alloy_eips::eip4844::DATA_GAS_PER_BLOB;
        use reth_primitives_traits::BlockBody;
        use std::time::{SystemTime, UNIX_EPOCH};

        let spec = BscChainSpec::from(ChainSpecBuilder::mainnet().cancun_activated().build());
        let consensus = BscConsensus::new(Arc::new(spec));
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let mut recent = blob_block(now);
        recent.header.transactions_root = recent.body.calculate_tx_root();
        recent.header.blob_gas_used = Some(2 * DATA_GAS_PER_BLOB);
        let header = SealedHeader::seal_slow(recent.header);
        for sidecar in recent.body.sidecars.iter_mut().flatten() {
            sidecar.block_hash = header.hash();
        }
        let mut body = recent.body;
        let sidecars = body.sidecars.take();
        // Engine payloads do not transport these auxiliary sidecars.
        let payload = SealedBlock::from_sealed_parts(header.clone(), body.clone());
        consensus.validate_block_pre_execution(&payload).unwrap();
        let error = consensus.validate_downloaded_body(&header, &mut body).unwrap_err();
        assert!(error.to_string().contains("blob sidecar count mismatch: expected 2, got 0"));
        body.sidecars = sidecars;
        let missing = body.sidecars.as_mut().unwrap().pop().unwrap();
        assert_eq!(body.sidecars.as_ref().unwrap().len(), 1);
        let error = consensus.validate_downloaded_body(&header, &mut body).unwrap_err();
        assert!(error.to_string().contains("blob sidecar count mismatch: expected 2, got 1"));
        body.sidecars.as_mut().unwrap().push(missing);
        consensus.validate_downloaded_body(&header, &mut body).unwrap();
        let expired = blob_block(1);
        let mut body = expired.body;
        consensus
            .validate_downloaded_body(&SealedHeader::seal_slow(expired.header), &mut body)
            .unwrap();
        assert!(body.sidecars.is_none());
    }

    #[test]
    fn only_future_timestamp_is_transient() {
        let consensus =
            BscConsensus::new(Arc::new(BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet())));
        assert!(consensus.is_transient_error(&ConsensusError::TimestampIsInFuture {
            timestamp: 101,
            present_timestamp: 100,
        }));
        assert!(!consensus.is_transient_error(&ConsensusError::BaseFeeMissing));
    }

    #[derive(Clone, Default)]
    struct TestProvider;

    impl BlockHashReader for TestProvider {
        fn block_hash(&self, _number: u64) -> reth_provider::ProviderResult<Option<B256>> {
            Ok(None)
        }

        fn canonical_hashes_range(
            &self,
            _start: u64,
            _end: u64,
        ) -> reth_provider::ProviderResult<Vec<B256>> {
            Ok(Vec::new())
        }
    }

    impl BlockNumReader for TestProvider {
        fn chain_info(&self) -> reth_provider::ProviderResult<ChainInfo> {
            Ok(ChainInfo::default())
        }

        fn best_block_number(&self) -> reth_provider::ProviderResult<u64> {
            Ok(0)
        }

        fn last_block_number(&self) -> reth_provider::ProviderResult<u64> {
            Ok(0)
        }

        fn block_number(&self, _hash: B256) -> reth_provider::ProviderResult<Option<u64>> {
            Ok(None)
        }
    }

    impl HeaderProvider for TestProvider {
        type Header = Header;

        fn header(&self, _block_hash: B256) -> reth_provider::ProviderResult<Option<Self::Header>> {
            Ok(None)
        }

        fn header_by_number(
            &self,
            _num: u64,
        ) -> reth_provider::ProviderResult<Option<Self::Header>> {
            Ok(None)
        }

        fn headers_range(
            &self,
            _range: impl core::ops::RangeBounds<u64>,
        ) -> reth_provider::ProviderResult<Vec<Self::Header>> {
            Ok(Vec::new())
        }

        fn sealed_header(
            &self,
            _number: u64,
        ) -> reth_provider::ProviderResult<Option<reth_primitives_traits::SealedHeader<Self::Header>>>
        {
            Ok(None)
        }

        fn sealed_headers_while(
            &self,
            _range: impl core::ops::RangeBounds<u64>,
            _predicate: impl FnMut(&reth_primitives_traits::SealedHeader<Self::Header>) -> bool,
        ) -> reth_provider::ProviderResult<Vec<reth_primitives_traits::SealedHeader<Self::Header>>>
        {
            Ok(Vec::new())
        }
    }

    #[derive(Default)]
    struct TestSnapshotProvider {
        snaps: RwLock<HashMap<B256, Snapshot>>,
    }

    impl SnapshotProvider for TestSnapshotProvider {
        fn snapshot_by_hash(&self, block_hash: &B256) -> Option<Snapshot> {
            self.snaps.read().ok().and_then(|m| m.get(block_hash).cloned())
        }

        fn insert(&self, snapshot: Snapshot) {
            if let Ok(mut m) = self.snaps.write() {
                m.insert(snapshot.block_hash, snapshot);
            }
        }
    }

    fn test_chain_spec_with_lorentz(fork_condition: ForkCondition) -> BscChainSpec {
        BscChainSpec::from(
            ChainSpecBuilder::mainnet().with_fork(BscHardfork::Lorentz, fork_condition).build(),
        )
    }

    const LONDON_ACTIVE_BLOCK: u64 = 20_000_000;

    #[test]
    fn gas_limit_validation_enforces_capacity_and_gas_used_bounds() {
        let chain_spec = test_chain_spec_with_lorentz(ForkCondition::Timestamp(u64::MAX));
        let parent = Header {
            number: LONDON_ACTIVE_BLOCK,
            timestamp: 1,
            gas_limit: 30_000_000,
            ..Default::default()
        };

        let over_capacity = Header {
            number: LONDON_ACTIVE_BLOCK + 1,
            timestamp: 2,
            gas_limit: GAS_LIMIT_CAPACITY + 1,
            gas_used: 0,
            ..Default::default()
        };
        assert!(
            validate_bsc_gas_limit_against_parent(&over_capacity, &parent, &chain_spec).is_err()
        );

        let gas_used_over_limit = Header {
            number: LONDON_ACTIVE_BLOCK + 1,
            timestamp: 2,
            gas_limit: 30_000_000,
            gas_used: 30_000_001,
            ..Default::default()
        };
        assert!(matches!(
            validate_bsc_gas_limit_against_parent(&gas_used_over_limit, &parent, &chain_spec),
            Err(ConsensusError::HeaderGasUsedExceedsGasLimit { .. })
        ));
    }

    #[test]
    fn gas_limit_validation_uses_pre_lorentz_divisor_256() {
        let chain_spec = test_chain_spec_with_lorentz(ForkCondition::Timestamp(u64::MAX));
        let parent = Header {
            number: LONDON_ACTIVE_BLOCK,
            timestamp: 1,
            gas_limit: 30_000_000,
            ..Default::default()
        };
        let pre_lorentz_limit = parent.gas_limit / 256;

        let invalid = Header {
            number: LONDON_ACTIVE_BLOCK + 1,
            timestamp: 2,
            gas_limit: parent.gas_limit + pre_lorentz_limit,
            gas_used: 0,
            ..Default::default()
        };
        assert!(validate_bsc_gas_limit_against_parent(&invalid, &parent, &chain_spec).is_err());

        let valid = Header {
            number: LONDON_ACTIVE_BLOCK + 1,
            timestamp: 2,
            gas_limit: parent.gas_limit + pre_lorentz_limit - 1,
            gas_used: 0,
            ..Default::default()
        };
        assert!(validate_bsc_gas_limit_against_parent(&valid, &parent, &chain_spec).is_ok());
    }

    #[test]
    fn gas_limit_validation_uses_lorentz_divisor_1024() {
        let chain_spec = test_chain_spec_with_lorentz(ForkCondition::Timestamp(0));
        let parent = Header {
            number: LONDON_ACTIVE_BLOCK,
            timestamp: 1,
            gas_limit: 30_000_000,
            ..Default::default()
        };
        let lorentz_limit = parent.gas_limit / GAS_LIMIT_BOUND_DIVISOR;

        let invalid = Header {
            number: LONDON_ACTIVE_BLOCK + 1,
            timestamp: 2,
            gas_limit: parent.gas_limit + lorentz_limit,
            gas_used: 0,
            ..Default::default()
        };
        assert!(validate_bsc_gas_limit_against_parent(&invalid, &parent, &chain_spec).is_err());

        let valid = Header {
            number: LONDON_ACTIVE_BLOCK + 1,
            timestamp: 2,
            gas_limit: parent.gas_limit + lorentz_limit - 1,
            gas_used: 0,
            ..Default::default()
        };
        assert!(validate_bsc_gas_limit_against_parent(&valid, &parent, &chain_spec).is_ok());
    }

    #[test]
    fn gas_limit_validation_enforces_minimum_limit() {
        let chain_spec = test_chain_spec_with_lorentz(ForkCondition::Timestamp(0));
        let parent = Header {
            number: LONDON_ACTIVE_BLOCK,
            timestamp: 1,
            gas_limit: 30_000_000,
            ..Default::default()
        };
        let invalid = Header {
            number: LONDON_ACTIVE_BLOCK + 1,
            timestamp: 2,
            gas_limit: MINIMUM_GAS_LIMIT - 1,
            gas_used: 0,
            ..Default::default()
        };
        assert!(validate_bsc_gas_limit_against_parent(&invalid, &parent, &chain_spec).is_err());
    }

    #[test]
    fn finalized_uses_vote_pool_quorum_for_head_child() {
        vote_pool::drain();

        let chain_spec = Arc::new(BscChainSpec::from(
            ChainSpecBuilder::mainnet()
                .with_fork(BscHardfork::Plato, ForkCondition::Block(0))
                .build(),
        ));

        let (tx, _rx) = mpsc::unbounded_channel::<BeaconEngineMessage<BscPayloadTypes>>();
        let engine =
            BscForkChoiceEngine::new(TestProvider, ConsensusEngineHandle::new(tx), chain_spec);

        let parent = Header { number: 9, timestamp: 1, ..Default::default() };
        let parent_hash = parent.hash_slow();

        let head = Header { number: 10, timestamp: 2, parent_hash, ..Default::default() };
        let head_hash = head.hash_slow();

        let fallback_hash = B256::from([7u8; 32]);
        let validators =
            vec![Address::from([1u8; 20]), Address::from([2u8; 20]), Address::from([3u8; 20])];

        let mut snap = Snapshot::new(validators.clone(), head.number, head_hash, 200, None);
        snap.vote_data = VoteData {
            source_number: 7,
            source_hash: fallback_hash,
            target_number: 9,
            target_hash: parent_hash,
        };

        // Parent snapshot used for quorum calculation
        let parent_snap = Snapshot::new(validators, parent.number, parent_hash, 200, None);

        let provider: Arc<dyn SnapshotProvider + Send + Sync> =
            if let Some(existing) = crate::shared::get_snapshot_provider() {
                existing.clone()
            } else {
                let p: Arc<dyn SnapshotProvider + Send + Sync> =
                    Arc::new(TestSnapshotProvider::default());
                let _ = crate::shared::set_snapshot_provider(p.clone());
                p
            };
        provider.insert(snap);
        provider.insert(parent_snap);

        let baseline = engine.get_finalized_number_and_hash(&head).unwrap();
        assert_eq!(baseline, (7, fallback_hash));

        let vote_data = VoteData {
            source_number: 9,
            source_hash: parent_hash,
            target_number: 10,
            target_hash: head_hash,
        };
        let vote1 = VoteEnvelope {
            vote_address: VoteAddress::from([1u8; 48]),
            signature: VoteSignature::default(),
            data: vote_data,
        };
        let vote2 = VoteEnvelope {
            vote_address: VoteAddress::from([2u8; 48]),
            signature: VoteSignature::default(),
            data: vote_data,
        };

        vote_pool::put_vote_unchecked(vote1);
        vote_pool::put_vote_unchecked(vote2);

        let finalized = engine.get_finalized_number_and_hash(&head).unwrap();
        assert_eq!(finalized, (9, parent_hash));

        vote_pool::drain();
    }

    #[test]
    fn finalized_requires_quorum_not_reached_with_one_vote() {
        // With 3 validators, quorum is ceil(3 * 2 / 3) = 2
        // Only 1 vote should NOT advance finality
        vote_pool::drain();

        let chain_spec = Arc::new(BscChainSpec::from(
            ChainSpecBuilder::mainnet()
                .with_fork(BscHardfork::Plato, ForkCondition::Block(0))
                .build(),
        ));

        let (tx, _rx) = mpsc::unbounded_channel::<BeaconEngineMessage<BscPayloadTypes>>();
        let engine =
            BscForkChoiceEngine::new(TestProvider, ConsensusEngineHandle::new(tx), chain_spec);

        let parent = Header { number: 9, timestamp: 1, ..Default::default() };
        let parent_hash = parent.hash_slow();

        let head = Header { number: 10, timestamp: 2, parent_hash, ..Default::default() };
        let head_hash = head.hash_slow();

        let fallback_hash = B256::from([7u8; 32]);
        let validators =
            vec![Address::from([1u8; 20]), Address::from([2u8; 20]), Address::from([3u8; 20])];
        let mut snap = Snapshot::new(validators.clone(), head.number, head_hash, 200, None);
        snap.vote_data = VoteData {
            source_number: 7,
            source_hash: fallback_hash,
            target_number: 9,
            target_hash: parent_hash,
        };

        let parent_snap = Snapshot::new(validators, parent.number, parent_hash, 200, None);

        let provider: Arc<dyn SnapshotProvider + Send + Sync> =
            if let Some(existing) = crate::shared::get_snapshot_provider() {
                existing.clone()
            } else {
                let p: Arc<dyn SnapshotProvider + Send + Sync> =
                    Arc::new(TestSnapshotProvider::default());
                let _ = crate::shared::set_snapshot_provider(p.clone());
                p
            };
        provider.insert(snap);
        provider.insert(parent_snap);

        // Add only ONE vote (quorum requires 2)
        let vote_data = VoteData {
            source_number: 9,
            source_hash: parent_hash,
            target_number: 10,
            target_hash: head_hash,
        };
        let vote1 = VoteEnvelope {
            vote_address: VoteAddress::from([1u8; 48]),
            signature: VoteSignature::default(),
            data: vote_data,
        };
        vote_pool::put_vote_unchecked(vote1);

        // Finality should NOT advance - still returns fallback
        let finalized = engine.get_finalized_number_and_hash(&head).unwrap();
        assert_eq!(finalized, (7, fallback_hash), "1 vote should not reach quorum of 2");

        vote_pool::drain();
    }

    #[test]
    fn finalized_ignores_votes_with_wrong_source_number() {
        vote_pool::drain();

        let chain_spec = Arc::new(BscChainSpec::from(
            ChainSpecBuilder::mainnet()
                .with_fork(BscHardfork::Plato, ForkCondition::Block(0))
                .build(),
        ));

        let (tx, _rx) = mpsc::unbounded_channel::<BeaconEngineMessage<BscPayloadTypes>>();
        let engine =
            BscForkChoiceEngine::new(TestProvider, ConsensusEngineHandle::new(tx), chain_spec);

        let parent = Header { number: 9, timestamp: 1, ..Default::default() };
        let parent_hash = parent.hash_slow();

        let head = Header { number: 10, timestamp: 2, parent_hash, ..Default::default() };
        let head_hash = head.hash_slow();

        let fallback_hash = B256::from([7u8; 32]);
        let validators =
            vec![Address::from([1u8; 20]), Address::from([2u8; 20]), Address::from([3u8; 20])];
        let mut snap = Snapshot::new(validators.clone(), head.number, head_hash, 200, None);
        snap.vote_data = VoteData {
            source_number: 7,
            source_hash: fallback_hash,
            target_number: 9,
            target_hash: parent_hash,
        };

        let parent_snap = Snapshot::new(validators, parent.number, parent_hash, 200, None);

        let provider: Arc<dyn SnapshotProvider + Send + Sync> =
            if let Some(existing) = crate::shared::get_snapshot_provider() {
                existing.clone()
            } else {
                let p: Arc<dyn SnapshotProvider + Send + Sync> =
                    Arc::new(TestSnapshotProvider::default());
                let _ = crate::shared::set_snapshot_provider(p.clone());
                p
            };
        provider.insert(snap);
        provider.insert(parent_snap);

        // Add votes with WRONG source_number (8 instead of 9)
        let wrong_vote_data = VoteData {
            source_number: 8, // Wrong! Should be 9 (current_justified_number)
            source_hash: parent_hash,
            target_number: 10,
            target_hash: head_hash,
        };
        let vote1 = VoteEnvelope {
            vote_address: VoteAddress::from([1u8; 48]),
            signature: VoteSignature::default(),
            data: wrong_vote_data,
        };
        let vote2 = VoteEnvelope {
            vote_address: VoteAddress::from([2u8; 48]),
            signature: VoteSignature::default(),
            data: wrong_vote_data,
        };
        vote_pool::put_vote_unchecked(vote1);
        vote_pool::put_vote_unchecked(vote2);

        // Finality should NOT advance - votes have wrong source
        let finalized = engine.get_finalized_number_and_hash(&head).unwrap();
        assert_eq!(finalized, (7, fallback_hash), "votes with wrong source should be ignored");

        vote_pool::drain();
    }

    #[test]
    fn finalized_ignores_votes_with_wrong_target_number() {
        vote_pool::drain();

        let chain_spec = Arc::new(BscChainSpec::from(
            ChainSpecBuilder::mainnet()
                .with_fork(BscHardfork::Plato, ForkCondition::Block(0))
                .build(),
        ));

        let (tx, _rx) = mpsc::unbounded_channel::<BeaconEngineMessage<BscPayloadTypes>>();
        let engine =
            BscForkChoiceEngine::new(TestProvider, ConsensusEngineHandle::new(tx), chain_spec);

        let parent = Header { number: 9, timestamp: 1, ..Default::default() };
        let parent_hash = parent.hash_slow();

        let head = Header { number: 10, timestamp: 2, parent_hash, ..Default::default() };
        let head_hash = head.hash_slow();

        let fallback_hash = B256::from([7u8; 32]);
        let validators =
            vec![Address::from([1u8; 20]), Address::from([2u8; 20]), Address::from([3u8; 20])];
        let mut snap = Snapshot::new(validators.clone(), head.number, head_hash, 200, None);
        snap.vote_data = VoteData {
            source_number: 7,
            source_hash: fallback_hash,
            target_number: 9,
            target_hash: parent_hash,
        };

        let parent_snap = Snapshot::new(validators, parent.number, parent_hash, 200, None);

        let provider: Arc<dyn SnapshotProvider + Send + Sync> =
            if let Some(existing) = crate::shared::get_snapshot_provider() {
                existing.clone()
            } else {
                let p: Arc<dyn SnapshotProvider + Send + Sync> =
                    Arc::new(TestSnapshotProvider::default());
                let _ = crate::shared::set_snapshot_provider(p.clone());
                p
            };
        provider.insert(snap);
        provider.insert(parent_snap);

        // Add votes with WRONG target_number (11 instead of 10)
        let wrong_vote_data = VoteData {
            source_number: 9,
            source_hash: parent_hash,
            target_number: 11, // Wrong! Should be 10 (head.number)
            target_hash: head_hash,
        };
        let vote1 = VoteEnvelope {
            vote_address: VoteAddress::from([1u8; 48]),
            signature: VoteSignature::default(),
            data: wrong_vote_data,
        };
        let vote2 = VoteEnvelope {
            vote_address: VoteAddress::from([2u8; 48]),
            signature: VoteSignature::default(),
            data: wrong_vote_data,
        };
        vote_pool::put_vote_unchecked(vote1);
        vote_pool::put_vote_unchecked(vote2);

        // Finality should NOT advance - votes have wrong target
        let finalized = engine.get_finalized_number_and_hash(&head).unwrap();
        assert_eq!(finalized, (7, fallback_hash), "votes with wrong target should be ignored");

        vote_pool::drain();
    }

    #[test]
    fn finalized_no_advance_when_head_not_direct_child_of_justified() {
        // BEP-648 requires head.number - 1 == current_justified_number
        // If there's a gap, finality should not advance via vote pool
        vote_pool::drain();

        let chain_spec = Arc::new(BscChainSpec::from(
            ChainSpecBuilder::mainnet()
                .with_fork(BscHardfork::Plato, ForkCondition::Block(0))
                .build(),
        ));

        let (tx, _rx) = mpsc::unbounded_channel::<BeaconEngineMessage<BscPayloadTypes>>();
        let engine =
            BscForkChoiceEngine::new(TestProvider, ConsensusEngineHandle::new(tx), chain_spec);

        // Head is at 12
        let head = Header { number: 12, timestamp: 2, ..Default::default() };
        let head_hash = head.hash_slow();

        let fallback_hash = B256::from([7u8; 32]);
        let validators =
            vec![Address::from([1u8; 20]), Address::from([2u8; 20]), Address::from([3u8; 20])];
        let mut snap = Snapshot::new(validators, head.number, head_hash, 200, None);
        snap.vote_data = VoteData {
            source_number: 7,
            source_hash: fallback_hash,
            target_number: 9, // Justified is at 9, but head is at 12 (gap of 2)
            target_hash: B256::from([9u8; 32]),
        };

        let provider: Arc<dyn SnapshotProvider + Send + Sync> =
            if let Some(existing) = crate::shared::get_snapshot_provider() {
                existing.clone()
            } else {
                let p: Arc<dyn SnapshotProvider + Send + Sync> =
                    Arc::new(TestSnapshotProvider::default());
                let _ = crate::shared::set_snapshot_provider(p.clone());
                p
            };
        provider.insert(snap);

        // Add valid votes for head
        let vote_data = VoteData {
            source_number: 9,
            source_hash: B256::from([9u8; 32]),
            target_number: 12,
            target_hash: head_hash,
        };
        let vote1 = VoteEnvelope {
            vote_address: VoteAddress::from([1u8; 48]),
            signature: VoteSignature::default(),
            data: vote_data,
        };
        let vote2 = VoteEnvelope {
            vote_address: VoteAddress::from([2u8; 48]),
            signature: VoteSignature::default(),
            data: vote_data,
        };
        vote_pool::put_vote_unchecked(vote1);
        vote_pool::put_vote_unchecked(vote2);

        // Finality should NOT advance because head.number - 1 (11) != current_justified_number (9)
        let finalized = engine.get_finalized_number_and_hash(&head).unwrap();
        assert_eq!(
            finalized,
            (7, fallback_hash),
            "should not advance when head is not direct child"
        );

        vote_pool::drain();
    }

    #[test]
    fn finalized_with_larger_validator_set() {
        // Test with 21 validators (typical BSC validator set)
        // Quorum = ceil(21 * 2 / 3) = 14
        vote_pool::drain();

        let chain_spec = Arc::new(BscChainSpec::from(
            ChainSpecBuilder::mainnet()
                .with_fork(BscHardfork::Plato, ForkCondition::Block(0))
                .build(),
        ));

        let (tx, _rx) = mpsc::unbounded_channel::<BeaconEngineMessage<BscPayloadTypes>>();
        let engine =
            BscForkChoiceEngine::new(TestProvider, ConsensusEngineHandle::new(tx), chain_spec);

        let parent = Header { number: 99, timestamp: 1, ..Default::default() };
        let parent_hash = parent.hash_slow();

        let head = Header { number: 100, timestamp: 2, parent_hash, ..Default::default() };
        let head_hash = head.hash_slow();

        let fallback_hash = B256::from([7u8; 32]);

        // 21 validators
        let validators: Vec<Address> = (1..=21).map(|i| Address::from([i as u8; 20])).collect();

        let mut snap = Snapshot::new(validators.clone(), head.number, head_hash, 200, None);
        snap.vote_data = VoteData {
            source_number: 97,
            source_hash: fallback_hash,
            target_number: 99,
            target_hash: parent_hash,
        };

        let parent_snap = Snapshot::new(validators, parent.number, parent_hash, 200, None);

        let provider: Arc<dyn SnapshotProvider + Send + Sync> =
            if let Some(existing) = crate::shared::get_snapshot_provider() {
                existing.clone()
            } else {
                let p: Arc<dyn SnapshotProvider + Send + Sync> =
                    Arc::new(TestSnapshotProvider::default());
                let _ = crate::shared::set_snapshot_provider(p.clone());
                p
            };
        provider.insert(snap);
        provider.insert(parent_snap);

        let vote_data = VoteData {
            source_number: 99,
            source_hash: parent_hash,
            target_number: 100,
            target_hash: head_hash,
        };

        // Add 13 votes (not enough, quorum is 14)
        for i in 1..=13 {
            let vote = VoteEnvelope {
                vote_address: VoteAddress::from([i as u8; 48]),
                signature: VoteSignature::default(),
                data: vote_data,
            };
            vote_pool::put_vote_unchecked(vote);
        }

        let finalized = engine.get_finalized_number_and_hash(&head).unwrap();
        assert_eq!(finalized, (97, fallback_hash), "13 votes should not reach quorum of 14");

        // Add 14th vote to reach quorum
        let vote14 = VoteEnvelope {
            vote_address: VoteAddress::from([14u8; 48]),
            signature: VoteSignature::default(),
            data: vote_data,
        };
        vote_pool::put_vote_unchecked(vote14);

        let finalized = engine.get_finalized_number_and_hash(&head).unwrap();
        assert_eq!(finalized, (99, parent_hash), "14 votes should reach quorum");

        vote_pool::drain();
    }

    #[tokio::test]
    async fn td_cache_eviction_requeries_engine_and_missing_results_are_not_cached() {
        use alloy_primitives::U256;
        let (tx, mut rx) = mpsc::unbounded_channel::<BeaconEngineMessage<BscPayloadTypes>>();
        let queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = queries.clone();
        let missing = B256::repeat_byte(0xff);
        let task = tokio::spawn(async move {
            let mut missing_queries = 0;
            while let Some(message) = rx.recv().await {
                let BeaconEngineMessage::QueryTd { hash, tx, .. } = message else {
                    panic!("TD query expected")
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let td = if hash == missing {
                    missing_queries += 1;
                    (missing_queries > 1).then_some(U256::from(99))
                } else {
                    Some(U256::from_be_bytes(hash.0))
                };
                tx.send(Ok(td)).unwrap();
            }
        });
        let engine = BscForkChoiceEngine::new(
            TestProvider,
            ConsensusEngineHandle::new(tx),
            Arc::new(BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet())),
        );
        for number in 1..=256u64 {
            let hash = B256::from(U256::from(number).to_be_bytes::<32>());
            assert_eq!(engine.header_td_by_hash(hash).await.unwrap(), Some(U256::from(number)));
        }
        let first = B256::from(U256::from(1).to_be_bytes::<32>());
        assert_eq!(engine.header_td_by_hash(first).await.unwrap(), Some(U256::from(1)));
        assert_eq!(queries.load(std::sync::atomic::Ordering::SeqCst), 257);
        assert_eq!(engine.header_td_by_hash(first).await.unwrap(), Some(U256::from(1)));
        assert_eq!(
            queries.load(std::sync::atomic::Ordering::SeqCst),
            257,
            "cache hit should avoid engine work"
        );
        assert_eq!(engine.header_td_by_hash(missing).await.unwrap(), None);
        assert_eq!(engine.header_td_by_hash(missing).await.unwrap(), Some(U256::from(99)));
        task.abort();
    }

    // Suspend selection at the TD query, then let another import advance the canonical head.
    #[tokio::test]
    async fn ordinary_fcu_rechecks_head_after_td_lookup() {
        use alloy_rpc_types_engine::PayloadStatus;
        use reth_engine_primitives::OnForkChoiceUpdated;
        use reth_provider::test_utils::MockEthProvider;

        for (next_number, exhaust) in [(506, false), (499, false), (506, true)] {
            let old = Header { number: 499, ..Default::default() };
            let mut head = old.hash_slow();
            let incoming = Header { number: 491, ..Default::default() };
            let provider = MockEthProvider::<BscPrimitives>::new();
            provider.add_header(old.hash_slow(), old.clone());
            let (tx, mut rx) = mpsc::unbounded_channel();
            let choice = BscForkChoiceEngine::new(
                provider.clone(),
                ConsensusEngineHandle::new(tx),
                Arc::new(BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet())),
            );
            let mut fcu = std::pin::pin!(choice.update_forkchoice(&incoming));
            let mut changes = 0;
            let mut submitted = None;
            let result = loop {
                if let std::task::Poll::Ready(result) = futures::poll!(&mut fcu) {
                    break result;
                }
                match rx.try_recv().unwrap() {
                    BeaconEngineMessage::QueryTd { hash, tx, .. } => {
                        let td = provider.header(hash).unwrap().map_or(490, |h| h.number);
                        if hash == head && (changes == 0 || exhaust) {
                            changes += 1;
                            assert!(changes <= MAX_FORKCHOICE_ATTEMPTS);
                            let next = Header {
                                number: next_number,
                                timestamp: changes as u64,
                                ..Default::default()
                            };
                            provider.headers.lock().remove(&hash);
                            head = next.hash_slow();
                            provider.add_header(head, next);
                        }
                        tx.send(Ok(Some(alloy_primitives::U256::from(td)))).unwrap();
                    }
                    BeaconEngineMessage::ForkchoiceUpdated { state, tx, .. } => {
                        assert!(submitted.replace(state.head_block_hash).is_none());
                        let status = PayloadStatus::new(PayloadStatusEnum::Valid, None);
                        let _ = tx.send(Ok(OnForkChoiceUpdated::valid(status)));
                    }
                    _ => panic!("unexpected engine message"),
                }
            };
            if exhaust {
                assert_eq!(changes, MAX_FORKCHOICE_ATTEMPTS);
                assert!(matches!(result, Err(ParliaConsensusErr::ForkChoiceUpdateError(_))));
                assert_eq!(submitted, None);
            } else {
                result.unwrap();
                assert_eq!(submitted, Some(head));
            }
        }
    }

    #[tokio::test]
    async fn rejected_ordinary_fcu_preserves_finality_gauges() {
        use reth_engine_primitives::OnForkChoiceUpdated;
        use reth_provider::test_utils::MockEthProvider;

        let old = Header { number: 499, ..Default::default() };
        let mut snap = Snapshot::new(vec![], 499, old.hash_slow(), 200, None);
        snap.vote_data = VoteData {
            source_number: 497,
            source_hash: B256::repeat_byte(7),
            target_number: 498,
            target_hash: B256::repeat_byte(8),
        };
        let _ = shared::set_snapshot_provider(Arc::new(TestSnapshotProvider::default()));
        shared::get_snapshot_provider().unwrap().insert(snap);
        let provider = MockEthProvider::<BscPrimitives>::new();
        provider.add_header(old.hash_slow(), old.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let spec = ChainSpecBuilder::mainnet()
            .with_fork(BscHardfork::Luban, ForkCondition::Block(0))
            .with_fork(BscHardfork::Plato, ForkCondition::Block(0))
            .build();
        let choice = BscForkChoiceEngine::new(
            provider,
            ConsensusEngineHandle::new(tx),
            Arc::new(BscChainSpec::from(spec)),
        );
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let gauges = metrics::with_local_recorder(&recorder, || {
            BscFinalityMetrics::new_with_labels(Vec::<metrics::Label>::new())
        });
        let header = |number| SealedHeader::seal_slow(Header { number, ..Default::default() });
        let applied = reth_chain_state::ChainInfoTracker::<BscPrimitives>::new(
            header(506),
            Some(header(504)),
            Some(header(505)),
        );
        let mut observer = std::pin::pin!(track_finality(
            ForkChoiceNotifications(applied.subscribe_safe_block()),
            ForkChoiceNotifications(applied.subscribe_finalized_block()),
            gauges
        ));
        assert!(futures::poll!(&mut observer).is_pending());
        let engine = async {
            while let Some(message) = rx.recv().await {
                match message {
                    BeaconEngineMessage::QueryTd { tx, .. } => {
                        tx.send(Ok(Some(alloy_primitives::U256::from(499)))).unwrap();
                    }
                    BeaconEngineMessage::ForkchoiceUpdated { state, tx, .. } => {
                        assert_eq!(state.finalized_block_hash, B256::repeat_byte(7));
                        assert_eq!(state.safe_block_hash, B256::repeat_byte(8));
                        let _ = tx.send(Ok(OnForkChoiceUpdated::too_deep_reorg()));
                        break;
                    }
                    _ => panic!("unexpected engine message"),
                }
            }
        };
        let (result, ()) = tokio::join!(choice.update_forkchoice(&old), engine);
        assert!(result.is_err());
        let rendered = recorder.handle().render();
        assert!(rendered.contains("bsc_finality_finalized_block_height 504"), "{rendered}");
        assert!(rendered.contains("bsc_finality_safe_block_height 505"));
        assert!(rendered.contains("bsc_finality_justified_block_height 505"));

        // Same-head finality advances without another canonical block notification.
        applied.set_safe(header(506));
        applied.set_finalized(header(505));
        assert!(futures::poll!(&mut observer).is_pending());
        let rendered = recorder.handle().render();
        assert!(rendered.contains("bsc_finality_finalized_block_height 505"));
        assert!(rendered.contains("bsc_finality_safe_block_height 506"));
        assert!(rendered.contains("bsc_finality_justified_block_height 506"));
    }

    #[tokio::test]
    async fn incoming_td_uses_parent_before_insertion_and_rejects_overflow() {
        use alloy_primitives::U256;
        let current = Header { number: 100, difficulty: U256::from(2), ..Default::default() };
        let incoming = Header {
            number: 101,
            parent_hash: current.hash_slow(),
            difficulty: U256::from(1),
            ..Default::default()
        };
        for td in [U256::from(200), U256::MAX] {
            let (tx, mut rx) = mpsc::unbounded_channel::<BeaconEngineMessage<BscPayloadTypes>>();
            let current_hash = current.hash_slow();
            let task = tokio::spawn(async move {
                let BeaconEngineMessage::QueryTd { hash, tx, .. } = rx.recv().await.unwrap() else {
                    panic!("TD query expected")
                };
                assert_eq!(hash, current_hash, "incoming block is not in the engine yet");
                tx.send(Ok(Some(td))).unwrap();
                assert!(rx.recv().await.is_none(), "parent query must hit the cache");
            });
            let engine = BscForkChoiceEngine::new(
                TestProvider,
                ConsensusEngineHandle::new(tx),
                Arc::new(BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet())),
            );
            let result = engine.header_td_fcu(&incoming, &current).await;
            if td == U256::MAX {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), (Some(U256::from(201)), Some(td)));
            }
            drop(engine);
            task.await.unwrap();
        }
    }

    #[test]
    fn post_execution_requests_hash_is_presence_only() {
        use alloy_primitives::b256;
        use reth_chainspec::EthereumHardfork;

        let chain_spec = Arc::new(BscChainSpec::from(
            ChainSpecBuilder::mainnet()
                .with_fork(EthereumHardfork::Prague, ForkCondition::Timestamp(0))
                .build(),
        ));
        let consensus = BscConsensus::new(chain_spec);
        let result = BlockExecutionResult::default();

        let block_with = |requests_hash: Option<B256>| {
            let header = Header {
                number: 118_130_133,
                timestamp: 1_751_900_000,
                requests_hash,
                ..Default::default()
            };
            RecoveredBlock::new_unhashed(
                BscBlock { header, body: BscBlockBody::default() },
                Vec::new(),
            )
        };

        // BEP-675 block-source tag as seen at BSC testnet block 118130133: version
        // byte 0x01 (legacy bid path) followed by the MEV builder address. Not an
        // EIP-7685 commitment, so it must be accepted without content validation.
        let tagged = b256!("0000000000000000000000016c98eb21139f6e12db5b78a4aed4d8eba147fb7b");
        assert!(consensus
            .validate_block_post_execution(&block_with(Some(tagged)), &result, None, None)
            .is_ok());

        // Locally built blocks keep the empty requests hash, sha256("").
        let empty = b256!("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert!(consensus
            .validate_block_post_execution(&block_with(Some(empty)), &result, None, None)
            .is_ok());

        // The field itself is still mandatory after Prague.
        assert!(matches!(
            consensus.validate_block_post_execution(&block_with(None), &result, None, None),
            Err(ConsensusError::RequestsHashMissing)
        ));
    }

    #[test]
    fn post_execution_bal_commitment_requires_matching_execution() {
        let consensus =
            BscConsensus::new(Arc::new(BscChainSpec::from(ChainSpecBuilder::mainnet().build())));
        let expected = B256::repeat_byte(1);
        let wrong = B256::repeat_byte(2);
        let block = |commitment| {
            RecoveredBlock::new_unhashed(
                BscBlock {
                    header: Header { block_access_list_hash: commitment, ..Default::default() },
                    body: BscBlockBody::default(),
                },
                Vec::new(),
            )
        };
        let result = BlockExecutionResult::default();
        consensus
            .validate_block_post_execution(&block(Some(expected)), &result, None, Some(expected))
            .unwrap();
        consensus.validate_block_post_execution(&block(None), &result, None, None).unwrap();
        let error = consensus
            .validate_block_post_execution(&block(Some(expected)), &result, None, Some(wrong))
            .unwrap_err();
        assert!(matches!(&error, ConsensusError::BlockAccessListHashMismatch(hashes)
            if hashes.got == wrong && hashes.expected == expected));
        assert!(matches!(
            consensus.validate_block_post_execution(&block(Some(expected)), &result, None, None),
            Err(ConsensusError::BlockAccessListHashMissing)
        ));
        assert!(matches!(
            consensus.validate_block_post_execution(&block(None), &result, None, Some(expected)),
            Err(ConsensusError::BlockAccessListHashUnexpected)
        ));
    }
}
