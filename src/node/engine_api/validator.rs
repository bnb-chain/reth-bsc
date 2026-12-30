use super::payload::BscPayloadTypes;
use crate::{chainspec::BscChainSpec, hardforks::BscHardforks, BscBlock, BscPrimitives};
use alloy_consensus::BlockHeader;
use alloy_eips::eip4895::Withdrawal;
use alloy_primitives::{Bytes, B256};
use alloy_rpc_types_engine::PayloadError;
use reth::{
    api::{FullNodeComponents, NodeTypes, TreeConfig},
    builder::{
        invalid_block_hook::InvalidBlockHookExt,
        rpc::{
            BasicEngineValidator, EngineValidator, EngineValidatorBuilder, PayloadValidatorBuilder,
        },
        AddOnsContext,
    },
    payload::{BuiltPayloadExecutedBlock, PayloadBuilderResources},
};
use reth_chain_state::ExecutedBlock;
use reth_chainspec::EthChainSpec;
use reth_engine_primitives::{ExecutionPayload, InvalidBlockHooks, PayloadValidator};
use reth_engine_tree::tree::{
    error::{InsertBlockErrorKind, InsertPayloadError},
    payload_validator::{TreeCtx, ValidationOutcome},
    CacheWaitDurations, EngineApiTreeState, TxPoolPrewarmSource, TxPoolPrewarmTransaction,
    TxPoolPrewarmTransactions, WaitForCaches,
};
use reth_evm::{ConfigureEngineEvm, ConfigureEvm};
use reth_network_p2p::full_block::SealedBlockWithAccessList;
use reth_payload_primitives::{InvalidPayloadAttributesError, NewPayloadError, PayloadTypes};
use reth_primitives_traits::{Block, RecoveredBlock, SealedBlock};
use reth_provider::{HeaderProvider, ProviderResult};
use reth_storage_overlay::OverlayManager;
use reth_transaction_pool::{
    BestTransactions, BestTransactionsAttributes, PoolTransaction, TransactionPool,
};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock,
};

#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct BscPayloadValidatorBuilder;

impl<Node, Types> PayloadValidatorBuilder<Node> for BscPayloadValidatorBuilder
where
    Types:
        NodeTypes<ChainSpec = BscChainSpec, Payload = BscPayloadTypes, Primitives = BscPrimitives>,
    Node: FullNodeComponents<Types = Types>,
{
    type Validator = BscEngineValidator;

    async fn build(self, ctx: &AddOnsContext<'_, Node>) -> eyre::Result<Self::Validator> {
        Ok(BscEngineValidator::new(Arc::new(ctx.config.chain.clone().as_ref().clone())))
    }
}

/// BSC engine validator builder that combines reth's configured invalid-block diagnostics with
/// the BEP-675 cross-validator bad-BidBlock evidence hook.
#[derive(Debug, Default, Clone)]
pub struct BscEngineValidatorBuilder;

impl<Node, Types> EngineValidatorBuilder<Node> for BscEngineValidatorBuilder
where
    Types:
        NodeTypes<ChainSpec = BscChainSpec, Payload = BscPayloadTypes, Primitives = BscPrimitives>,
    Node: FullNodeComponents<Types = Types, Evm: ConfigureEngineEvm<BscExecutionData>>,
{
    type EngineValidator = BscEngineValidatorWithEvidence<Node::Provider, Node::Evm>;

    async fn build_tree_validator(
        self,
        ctx: &AddOnsContext<'_, Node>,
        tree_config: TreeConfig,
        overlay_manager: OverlayManager<BscPrimitives>,
    ) -> eyre::Result<Self::EngineValidator> {
        let validator = BscPayloadValidatorBuilder.build(ctx).await?;
        let data_dir = ctx.config.datadir.clone().resolve_datadir(ctx.config.chain.chain());
        let configured_hook = ctx.create_invalid_block_hook(&data_dir).await?;
        let evidence_reporter =
            crate::node::miner::bid_block_evidence::BadBidBlockEvidenceReporter::spawn(
                ctx.node.provider().clone(),
                ctx.config.chain.clone(),
                ctx.node.task_executor(),
            );
        // Enqueue evidence first; the configured witness hook may synchronously re-execute the
        // invalid block and should not delay cross-validator propagation.
        let invalid_block_hook =
            InvalidBlockHooks(vec![Box::new(evidence_reporter.clone()), configured_hook]);

        let txpool_prewarming = tree_config.txpool_prewarming();
        if crate::shared::set_engine_overlay_block_source(overlay_manager.clone()).is_err() {
            tracing::warn!(target: "bsc::miner", "Engine overlay block source already registered");
        }
        let mut inner = BasicEngineValidator::new(
            ctx.node.provider().clone(),
            Arc::new(ctx.node.consensus().clone()),
            ctx.node.evm_config().clone(),
            validator,
            tree_config,
            Box::new(invalid_block_hook),
            overlay_manager,
            ctx.node.task_executor().clone(),
        );
        let mining = crate::node::miner::config::get_global_mining_config()
            .cloned()
            .unwrap_or_else(crate::node::miner::config::MiningConfig::from_env)
            .is_mining_enabled();
        crate::node::miner::prewarm::configure(txpool_prewarming && mining);
        // Mining owns its attempt-scoped prefetch workers and shared read cache. Running the
        // canonical-head worker as well would duplicate speculative execution on validators.
        // Non-mining nodes retain the engine's validation prewarming path.
        if txpool_prewarming && !mining {
            inner = inner.with_txpool_prewarming(PoolPrewarmSource(ctx.node.pool().clone()));
        }

        Ok(BscEngineValidatorWithEvidence {
            inner,
            provider: ctx.node.provider().clone(),
            evidence_reporter,
        })
    }
}

/// Adds evidence reporting for execution errors that occur before an execution output exists.
///
/// Reth's invalid-block hook covers state-root and post-execution failures. Transaction execution
/// errors return before that hook can run, so this wrapper observes the final validation outcome.
/// The inner validator checks the header and body; typed Parlia pre-execution errors are excluded
/// because they do not establish that the claimed sealer authenticated the block.
pub struct BscEngineValidatorWithEvidence<P, Evm: ConfigureEvm> {
    inner: BasicEngineValidator<P, Evm, BscEngineValidator>,
    provider: P,
    evidence_reporter: crate::node::miner::bid_block_evidence::BadBidBlockEvidenceReporter,
}

impl<P, Evm> BscEngineValidatorWithEvidence<P, Evm>
where
    P: HeaderProvider<Header = alloy_consensus::Header>,
    Evm: ConfigureEvm,
{
    fn report_invalid_block(&self, outcome: &ValidationOutcome<BscPrimitives>) {
        let Err(InsertPayloadError::Block(error)) = outcome else { return };
        super::bad_block::report(error);
        let InsertBlockErrorKind::Execution(execution_error) = error.kind() else { return };
        if !crate::node::evm::error::is_execution_evidence(execution_error) {
            return;
        }

        let block = error.block();
        match self.provider.sealed_header_by_hash(block.parent_hash()) {
            Ok(Some(parent)) => self.evidence_reporter.report(&parent, block),
            Ok(None) => tracing::debug!(
                target: "bsc::bid_block_evidence",
                parent_hash = %block.parent_hash(),
                block_hash = %block.hash(),
                "Parent header unavailable for bad BidBlock evidence"
            ),
            Err(err) => tracing::warn!(
                target: "bsc::bid_block_evidence",
                parent_hash = %block.parent_hash(),
                block_hash = %block.hash(),
                %err,
                "Failed to load parent header for bad BidBlock evidence"
            ),
        }
    }
}

impl<P, Evm> EngineValidator<BscPayloadTypes, BscPrimitives>
    for BscEngineValidatorWithEvidence<P, Evm>
where
    BasicEngineValidator<P, Evm, BscEngineValidator>:
        EngineValidator<BscPayloadTypes, BscPrimitives>,
    P: HeaderProvider<Header = alloy_consensus::Header> + Send + Sync + 'static,
    Evm: ConfigureEvm + Send + Sync + 'static,
{
    fn validate_payload_attributes_against_header(
        &self,
        attr: &<BscPayloadTypes as PayloadTypes>::PayloadAttributes,
        header: &alloy_consensus::Header,
    ) -> Result<(), InvalidPayloadAttributesError> {
        self.inner.validate_payload_attributes_against_header(attr, header)
    }

    fn convert_payload_to_block(
        &self,
        payload: BscExecutionData,
    ) -> Result<SealedBlock<BscBlock>, NewPayloadError> {
        self.inner.convert_payload_to_block(payload)
    }

    fn validate_payload(
        &mut self,
        payload: BscExecutionData,
        ctx: TreeCtx<'_, BscPrimitives>,
    ) -> ValidationOutcome<BscPrimitives> {
        let local_fault = payload.local_fault.clone();
        let outcome = self.inner.validate_payload(payload, ctx);
        if let Some(local_fault) = local_fault {
            local_fault.store(payload_failed_locally(&outcome), Ordering::Release);
        }
        self.report_invalid_block(&outcome);
        outcome
    }

    fn validate_block(
        &mut self,
        block: SealedBlockWithAccessList<BscBlock>,
        ctx: TreeCtx<'_, BscPrimitives>,
    ) -> ValidationOutcome<BscPrimitives> {
        let outcome = self.inner.validate_block(block, ctx);
        self.report_invalid_block(&outcome);
        outcome
    }

    fn on_inserted_executed_block(
        &self,
        block: BuiltPayloadExecutedBlock<BscPrimitives>,
    ) -> ProviderResult<ExecutedBlock<BscPrimitives>> {
        self.inner.on_inserted_executed_block(block)
    }

    fn on_canonical_head_changed(&self, hash: B256, state: &EngineApiTreeState<BscPrimitives>) {
        self.inner.on_canonical_head_changed(hash, state)
    }

    fn payload_builder_resources(
        &self,
        parent_hash: B256,
        parent_header: &alloy_consensus::Header,
        timestamp: u64,
        state: &mut EngineApiTreeState<BscPrimitives>,
    ) -> PayloadBuilderResources {
        self.inner.payload_builder_resources(parent_hash, parent_header, timestamp, state)
    }
}

impl<P, Evm> WaitForCaches for BscEngineValidatorWithEvidence<P, Evm>
where
    BasicEngineValidator<P, Evm, BscEngineValidator>: WaitForCaches,
    Evm: ConfigureEvm,
{
    fn wait_for_caches(&self) -> CacheWaitDurations {
        self.inner.wait_for_caches()
    }
}

/// Transaction-pool candidates for engine cache prewarming (`--engine.txpool-prewarming`).
#[derive(Debug)]
struct PoolPrewarmSource<Pool>(Pool);

impl<Pool> TxPoolPrewarmSource<BscPrimitives> for PoolPrewarmSource<Pool>
where
    Pool: TransactionPool<
            Transaction: PoolTransaction<Consensus = reth_primitives_traits::TxTy<BscPrimitives>>,
        > + Clone
        + Send
        + Sync
        + std::fmt::Debug
        + 'static,
{
    fn best_transactions(
        &self,
        parent_hash: B256,
    ) -> Option<TxPoolPrewarmTransactions<BscPrimitives>> {
        let block_info = self.0.block_info();
        if block_info.last_seen_block_hash != parent_hash {
            return None
        }

        let mut best = self.0.best_transactions_with_attributes(BestTransactionsAttributes::new(
            block_info.pending_basefee,
            block_info.pending_blob_fee.map(|fee| u64::try_from(fee).unwrap_or(u64::MAX)),
        ));
        best.allow_updates_out_of_order();
        best.skip_blobs();

        Some(Box::new(best.map(|transaction| TxPoolPrewarmTransaction {
            hash: *transaction.hash(),
            sender: transaction.sender(),
            transaction: transaction.transaction.clone_into_consensus(),
        })))
    }
}

/// Validator for the BSC engine API.
#[derive(Debug, Clone)]
pub struct BscEngineValidator {
    inner: BscExecutionPayloadValidator<BscChainSpec>,
}

impl BscEngineValidator {
    /// Instantiates a new validator.
    pub fn new(chain_spec: Arc<BscChainSpec>) -> Self {
        Self { inner: BscExecutionPayloadValidator { inner: chain_spec } }
    }
}

fn payload_failed_locally(outcome: &ValidationOutcome<BscPrimitives>) -> bool {
    let Err(InsertPayloadError::Block(error)) = outcome else { return false };
    match error.kind() {
        InsertBlockErrorKind::Consensus(_) | InsertBlockErrorKind::BlockAccessListDecode(_) => {
            false
        }
        InsertBlockErrorKind::Execution(error) => error.as_internal().is_some(),
        InsertBlockErrorKind::Provider(_) | InsertBlockErrorKind::Other(_) => true,
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BscExecutionData {
    /// Optional full BAL attachment. Its header commitment is verified independently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_access_list: Option<Bytes>,
    #[serde(flatten)]
    pub block: BscBlock,
    #[serde(skip, default)]
    hash: OnceLock<B256>,
    /// Set on local validation failure; shared only by clones of this request, never serialized.
    #[serde(skip)]
    pub(crate) local_fault: Option<Arc<AtomicBool>>,
}

impl BscExecutionData {
    pub fn new(block: BscBlock) -> Self {
        Self { block, hash: OnceLock::new(), local_fault: None, block_access_list: None }
    }

    /// Seeds the hash cache from a trusted sealed-block source.
    pub(crate) fn new_with_hash(block: BscBlock, hash: B256) -> Self {
        let lock = OnceLock::new();
        let _ = lock.set(hash);
        Self { block, hash: lock, local_fault: None, block_access_list: None }
    }

    pub fn block_hash_cached(&self) -> B256 {
        *self.hash.get_or_init(|| self.block.header.hash_slow())
    }

    pub(crate) fn cached_hash(&self) -> Option<B256> {
        self.hash.get().copied()
    }

    pub fn into_block(self) -> BscBlock {
        self.block
    }
}

impl From<BscBlock> for BscExecutionData {
    fn from(block: BscBlock) -> Self {
        Self::new(block)
    }
}

impl From<crate::node::engine::BscBuiltPayload> for BscExecutionData {
    fn from(payload: crate::node::engine::BscBuiltPayload) -> Self {
        let hash = payload.block.hash();
        Self {
            block_access_list: payload.block_access_list,
            ..Self::new_with_hash(payload.block.clone_block(), hash)
        }
    }
}

impl Default for BscExecutionData {
    fn default() -> Self {
        Self::new(BscBlock::default())
    }
}

impl Clone for BscExecutionData {
    fn clone(&self) -> Self {
        let hash = OnceLock::new();
        if let Some(value) = self.hash.get() {
            let _ = hash.set(*value);
        }
        Self {
            block: self.block.clone(),
            hash,
            local_fault: self.local_fault.clone(),
            block_access_list: self.block_access_list.clone(),
        }
    }
}

impl ExecutionPayload for BscExecutionData {
    fn parent_hash(&self) -> B256 {
        self.block.header.parent_hash()
    }

    fn block_hash(&self) -> B256 {
        self.block_hash_cached()
    }

    fn block_number(&self) -> u64 {
        self.block.header.number()
    }

    fn withdrawals(&self) -> Option<&Vec<Withdrawal>> {
        None
    }

    fn block_access_list(&self) -> Option<&Bytes> {
        self.block_access_list.as_ref()
    }

    fn parent_beacon_block_root(&self) -> Option<B256> {
        None
    }

    fn timestamp(&self) -> u64 {
        self.block.header.timestamp()
    }

    fn gas_used(&self) -> u64 {
        self.block.header.gas_used()
    }

    fn gas_limit(&self) -> u64 {
        self.block.header.gas_limit()
    }

    fn slot_number(&self) -> Option<u64> {
        None
    }

    fn transaction_count(&self) -> usize {
        self.block.body.inner.transactions.len()
    }
}

impl PayloadValidator<BscPayloadTypes> for BscEngineValidator {
    type Block = BscBlock;

    fn convert_payload_to_block(
        &self,
        payload: BscExecutionData,
    ) -> Result<SealedBlock<Self::Block>, NewPayloadError> {
        self.inner.ensure_well_formed_payload(payload).map_err(NewPayloadError::other)
    }

    fn ensure_well_formed_payload(
        &self,
        payload: BscExecutionData,
    ) -> Result<RecoveredBlock<Self::Block>, NewPayloadError> {
        let sealed_block = self.convert_payload_to_block(payload)?;
        sealed_block.try_recover().map_err(|e| NewPayloadError::Other(e.into()))
    }
}

/// Errors shared by builder, peer and engine validation of a supplied BAL.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BalAttachmentError {
    #[error("unexpected before activation")]
    Premature,
    #[error("missing header commitment")]
    MissingCommitment,
    #[error("header commitment mismatch")]
    HashMismatch,
    #[error("{0}")]
    Invalid(String),
}

impl From<BalAttachmentError> for BscPayloadError {
    fn from(error: BalAttachmentError) -> Self {
        match error {
            BalAttachmentError::Premature => {
                PayloadError::PreAmsterdamBlockWithBlockAccessList.into()
            }
            BalAttachmentError::MissingCommitment | BalAttachmentError::HashMismatch => {
                Self::InvalidBal("attachment hash differs from header".into())
            }
            other => Self::InvalidBal(other.to_string()),
        }
    }
}

/// Validate the bytes before signing, relaying or executing. Each transport decides
/// whether a missing attachment is allowed. Count all transactions, including Parlia's
/// trailing system transactions, when checking the post-execution access index.
pub(crate) fn validate_bal_bytes(
    spec: &impl BscHardforks,
    header: &alloy_consensus::Header,
    transaction_count: usize,
    raw: &[u8],
) -> Result<(), BalAttachmentError> {
    use BalAttachmentError::{HashMismatch, Invalid, MissingCommitment, Premature};

    if !spec.is_bsc_amsterdam_active(header.number, header.timestamp) {
        return Err(Premature);
    }
    let expected = header.block_access_list_hash.ok_or(MissingCommitment)?;
    if alloy_primitives::keccak256(raw) != expected {
        return Err(HashMismatch);
    }
    let list = alloy_rlp::decode_exact::<alloy_eips::eip7928::BlockAccessList>(raw)
        .map_err(|error| Invalid(error.to_string()))?;
    if alloy_rlp::encode(&list).as_slice() != raw {
        return Err(Invalid("non-canonical encoding".into()));
    }
    let bal = alloy_eips::eip7928::bal::Bal::from(list);
    bal.validate_structure(transaction_count).map_err(|error| Invalid(error.to_string()))?;
    bal.validate_gas_limit(header.gas_limit).map_err(|error| Invalid(error.to_string()))?;
    Ok(())
}

/// Use the complete body for both peer admission and the engine's independent check.
pub(crate) fn validate_bal_attachment(
    spec: &impl BscHardforks,
    block: &BscBlock,
    raw: &[u8],
) -> Result<(), BalAttachmentError> {
    validate_bal_bytes(spec, &block.header, block.body.inner.transactions.len(), raw)
}

/// Execution payload validator.
#[derive(Clone, Debug)]
pub struct BscExecutionPayloadValidator<ChainSpec> {
    /// Chain spec to validate against.
    #[allow(unused)]
    inner: Arc<ChainSpec>,
}

impl<ChainSpec> BscExecutionPayloadValidator<ChainSpec>
where
    ChainSpec: BscHardforks,
{
    /// Check a supplied BAL before computing or reusing the block hash. A trusted cached
    /// hash is rechecked only in debug builds. Body downloads can omit the attachment
    /// because execution still verifies the header commitment independently.
    ///
    /// # Errors
    /// Returns [`BscPayloadError::InvalidBal`] for invalid attachment data or commitments.
    /// [`BscPayloadError::Payload`] wraps fork violations and cached block hash mismatches.
    pub fn ensure_well_formed_payload(
        &self,
        payload: BscExecutionData,
    ) -> Result<SealedBlock<BscBlock>, BscPayloadError> {
        if let Some(raw) = &payload.block_access_list {
            validate_bal_attachment(self.inner.as_ref(), &payload.block, raw)?;
        }
        let header_hash = if let Some(cached_hash) = payload.cached_hash() {
            // Cached hashes are seeded only from trusted internal sealed-block producers.
            // Keep a debug assertion here to catch any future misuse without paying the
            // recomputation cost on the hot path in release builds.
            #[cfg(debug_assertions)]
            {
                let computed_hash = payload.block.header.hash_slow();
                if cached_hash != computed_hash {
                    return Err(PayloadError::BlockHash {
                        execution: computed_hash,
                        consensus: cached_hash,
                    })?
                }
            }
            cached_hash
        } else {
            payload.block.header.hash_slow()
        };

        let block = payload.into_block();
        Ok(block.seal_unchecked(header_hash))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chainspec::parser::parse_genesis_json, consensus::payment_lane::LaneError,
        node::evm::error::lane_reject,
    };
    use reth::consensus::ConsensusError;
    use reth_engine_tree::tree::error::InsertBlockError;

    #[test]
    fn payload_local_fault_classification() {
        let block = BscBlock::default().seal_slow();
        let cases = [
            (
                InsertBlockErrorKind::Execution(lane_reject(LaneError::StateUnavailable(
                    "missing trie node".into(),
                ))),
                true,
            ),
            (
                InsertBlockErrorKind::Execution(lane_reject(LaneError::Violated {
                    gas_limit: 100,
                    gas_used: 100,
                    quota: 10,
                    payment_gas_used: 0,
                })),
                false,
            ),
            (InsertBlockErrorKind::Consensus(ConsensusError::RequestsHashMissing), false),
            (
                InsertBlockErrorKind::BlockAccessListDecode(
                    reth_engine_primitives::BlockAccessListDecodeError::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "malformed access list",
                    )),
                ),
                false,
            ),
            (
                InsertBlockErrorKind::Provider(reth_provider::ProviderError::StateForHashNotFound(
                    B256::ZERO,
                )),
                true,
            ),
            (InsertBlockErrorKind::Other(std::io::Error::other("local failure").into()), true),
        ];
        for (kind, expected) in cases {
            let outcome = Err(InsertBlockError::new(block.clone(), kind).into());
            assert_eq!(payload_failed_locally(&outcome), expected, "{outcome:?}");
        }
        let malformed =
            Err(InsertPayloadError::Payload(PayloadError::InvalidVersionedHashes.into()));
        assert!(!payload_failed_locally(&malformed));
        assert!(!payload_failed_locally(&Ok(reth_engine_tree::tree::ValidationOutput {
            executed_block: ExecutedBlock::default(),
            execution_timing_stats: None,
        })));
    }

    #[test]
    fn payload_local_fault_is_request_scoped() {
        let mut payload = BscExecutionData::default();
        let wire = serde_json::to_value(&payload).unwrap();
        let local_fault = Arc::new(AtomicBool::new(false));
        payload.local_fault = Some(local_fault.clone());
        let cloned = payload.clone();

        let mut retry =
            BscExecutionData::new_with_hash(payload.block.clone(), payload.block_hash_cached());
        assert!(retry.local_fault.is_none());
        retry.local_fault = Some(Arc::new(AtomicBool::new(false)));
        local_fault.store(true, Ordering::Release);
        assert!(!retry.local_fault.as_ref().unwrap().load(Ordering::Acquire));
        assert!(cloned.local_fault.as_ref().unwrap().load(Ordering::Acquire));

        assert_eq!(serde_json::to_value(&payload).unwrap(), wire);
        let decoded: BscExecutionData = serde_json::from_value(wire).unwrap();
        assert!(decoded.local_fault.is_none());
        drop((payload, cloned));
        assert_eq!(Arc::strong_count(&local_fault), 1);
    }

    #[test]
    fn validates_bal_attachment_commitment_and_preserves_it() {
        let mut spec = parse_genesis_json(
            r#"{
            "config":{"chainId":714,"londonBlock":0},
            "difficulty":"0x1","gasLimit":"0x2625a00","alloc":{}
        }"#,
        )
        .unwrap();
        Arc::make_mut(&mut spec).inner.hardforks.insert(
            crate::hardforks::bsc::BscHardfork::Amsterdam,
            reth_chainspec::ForkCondition::Timestamp(10),
        );
        let validator = BscExecutionPayloadValidator { inner: Arc::new(spec) };
        let raw = Bytes::from_static(&[0xc0]);
        let mut block = BscBlock::default();
        block.header.timestamp = 10;
        block.header.gas_limit = 40_000_000;
        block.header.block_access_list_hash = Some(alloy_primitives::keccak256(&raw));
        let payload = BscPayloadTypes::block_to_payload(block.seal_slow(), Some(raw.clone()));
        assert_eq!(payload.clone().block_access_list(), Some(&raw));
        assert!(validator.ensure_well_formed_payload(payload.clone()).is_ok());

        let mut wrong = BscExecutionData::new(payload.block.clone());
        wrong.block_access_list = Some(Bytes::from_static(&[0x80]));
        assert_eq!(
            validator.ensure_well_formed_payload(wrong).unwrap_err().to_string(),
            "invalid block access list: attachment hash differs from header"
        );

        let mut legacy = BscExecutionData::new(payload.block.clone());
        legacy.block.header.timestamp = 9;
        legacy.block_access_list = Some(raw);
        assert_eq!(
            validator.ensure_well_formed_payload(legacy).unwrap_err().to_string(),
            "block access list present in pre-amsterdam payload"
        );

        // Missing sidecars use sequential execution, which must still rebuild the commitment.
        let absent = BscExecutionData::new(payload.block);
        assert!(validator.ensure_well_formed_payload(absent).is_ok());
    }
}

/// Errors in the BSC block payload or its optional consensus BAL attachment.
#[derive(Debug, thiserror::Error)]
pub enum BscPayloadError {
    #[error(transparent)]
    Payload(#[from] PayloadError),
    #[error("invalid block access list: {0}")]
    InvalidBal(String),
}
