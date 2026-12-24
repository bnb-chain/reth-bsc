use super::{
    assembler::BscBlockAssembler,
    bal::BscBalRecorder,
    builder::BscBlockBuilder,
    executor::{BscBlockExecutor, BscTxResult, InnerExecutionContext},
    factory::BscEvmFactory,
};
use crate::{
    chainspec::BscChainSpec,
    consensus::{
        eip4844::next_block_excess_blob_gas_with_mendel,
        parlia::{util::millisecond_remainder, VoteAddress},
    },
    evm::{block_env::BscBlockEnv, transaction::BscTxEnv},
    hardforks::{bsc::BscHardfork, BscHardforks},
    node::engine_api::validator::BscExecutionData,
    system_contracts::{feynman_fork::ValidatorElectionInfo, SystemContract},
    BscPrimitives,
};
use alloy_consensus::{transaction::SignerRecoverable, BlockHeader, Header, TxReceipt};
use alloy_eips::eip7840::BlobParams;
use alloy_primitives::{Address, BlockHash, Log, U256};
use reth_chainspec::{EthChainSpec, EthereumHardforks, Hardforks};
use reth_ethereum_forks::EthereumHardfork;
use reth_ethereum_primitives::TransactionSigned;
use reth_evm::{
    block::{BlockExecutorFactory, BlockExecutorFor},
    eth::{receipt_builder::ReceiptBuilder, EthBlockExecutionCtx},
    execute::BlockBuilder,
    ConfigureEngineEvm, ConfigureEvm, Database, Evm, EvmEnv, EvmEnvFor, EvmFactory, EvmFor,
    ExecutableTxIterator, ExecutionCtxFor, FromRecoveredTx, FromTxWithEncoded, InspectorFor,
    IntoTxEnv, NextBlockEnvAttributes,
};
use reth_evm_ethereum::RethReceiptBuilder;
use reth_primitives_traits::{
    constants::MAX_TX_GAS_LIMIT_OSAKA, BlockTy, HeaderTy, SealedBlock, SealedHeader,
};
use reth_revm::State;
use reth_rpc_eth_api::helpers::pending_block::BuildPendingEnv;
use revm::{
    context::{BlockEnv, CfgEnv},
    context_interface::block::BlobExcessGasAndPrice,
    primitives::hardfork::SpecId,
    Inspector,
};
use std::{
    borrow::Cow,
    cell::RefCell,
    convert::Infallible,
    rc::Rc,
    sync::{Arc, Mutex},
};

/// Shared sink type for transporting `(current_validators, vote_addresses)` from the builder to
/// the payload/bid layer so that VALIDATOR_CACHE can be written after the definitive block hash
/// is known.
pub type ValidatorCacheSink = Arc<Mutex<Option<(Vec<Address>, Vec<VoteAddress>)>>>;

/// Sink carrying the sparse-trie background task's precomputed
/// `(state_root, trie_updates)`, threaded from the payload layer to the builder's
/// MDBX branch so it can skip the blocking `state_root_with_updates` call.
pub type StateRootPrecomputedSink =
    Arc<Mutex<Option<(alloy_primitives::B256, reth_trie_common::updates::TrieUpdates)>>>;

/// What the executor is doing with the block it is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BscExecutionMode {
    /// Verifying a block that already exists: the header is given, and system transactions are
    /// consumed from the block rather than generated.
    Import,
    /// Producing a block this validator picks the transactions for, then signs and broadcasts.
    Mining,
    /// Runs a fixed bid with Parlia finalization. Optional pool additions require explicit
    /// admission, separate from the builder's fixed transactions.
    BidSimulation,
    /// Answering a hypothetical (`eth_simulateV1`, local pending block): authors a header, but
    /// runs no Parlia finalization and signs nothing.
    Simulation,
}

/// BSC wrapper around [`NextBlockEnvAttributes`].
///
/// Extends the upstream attributes with sparse-trie sinks and validator/turn-length
/// transport sinks needed by the BSC miner. The struct still satisfies upstream RPC
/// trait bounds via a delegating [`BuildPendingEnv`] implementation, keeping reth's
/// base attributes unchanged.
#[derive(Debug, Clone)]
pub struct BscNextBlockEnvAttributes {
    pub inner: NextBlockEnvAttributes,
    /// [`BuildPendingEnv`] defaults to simulation. Producers must explicitly select
    /// [`BscExecutionMode::Mining`] or [`BscExecutionMode::BidSimulation`].
    pub mode: BscExecutionMode,
    /// Sink for transporting `current_validators` from builder to payload layer without writing
    /// to VALIDATOR_CACHE prematurely (hash not yet final at build time).
    pub validator_cache_sink: Option<ValidatorCacheSink>,
    /// Sink for transporting `turn_length` from builder to payload layer without writing to
    /// TURN_LENGTH_CACHE prematurely.
    pub turn_length_sink: Option<Arc<Mutex<Option<u8>>>>,
    /// Sink for precomputed `(state_root, trie_updates)` from a sparse-trie background
    /// task. Filled by the payload layer between exec and `finish` so the builder can
    /// skip the blocking `state_root_with_updates` call. See
    /// [`BscBlockExecutionCtx::state_root_precomputed_sink`] for full semantics.
    pub state_root_precomputed_sink: Option<StateRootPrecomputedSink>,
    /// Sparse-trie state-root handle, threaded through to `finish`.
    ///
    /// Stored here (in `Arc<Mutex<Option<_>>>` so `Clone` works for the type-erased
    /// builder path) so that `state_root()` can be called **after** `executor.finish()`
    /// runs BSC's post-execution system transactions (slash, fee distribution,
    /// validator-set updates). Those system txs change state via the same executor
    /// that has the `state_hook` installed; the hook is dropped naturally when the
    /// executor is consumed by `finish()`, which sends `FinishedStateUpdates` to the
    /// background task. Only after that drop is it safe to await `state_root()`.
    pub trie_handle: Option<Arc<Mutex<Option<reth_engine_tree::tree::StateRootHandle>>>>,
    /// Absolute wall-clock deadline (epoch ms) for bounding the sparse-trie
    /// `state_root()` wait in `finish`. Past it the builder stops waiting and falls
    /// back to synchronous `state_root_with_updates`, so an in-turn block never
    /// blocks unboundedly past its slot. `None` = legacy unbounded blocking wait
    /// (out-of-turn / bid-sim / import paths).
    pub state_root_deadline_ms: Option<u64>,
    /// Monotonic local-build budget and cancellation; absent for import and RPC.
    pub build_control: Option<crate::node::miner::build_control::BuildControl>,
    /// Miner-only bounded (attempt kind, consensus turn) labels for
    /// execution/finish diagnostics. None for import, RPC and bid simulation; never infer kind
    /// from transaction count.
    pub finish_diagnostics: Option<(&'static str, &'static str)>,
    /// Sub-second millisecond remainder (BEP-520) of the block being built, consumed by
    /// [`BscBlockEnv`] and the BEP-706 precompile. The miner and bid simulator fill it
    /// with `block_timestamp_ms % 1000` before sealing it into the header's `mix_hash`.
    /// The RPC pending attributes default to zero. `eth_simulateV1` applies its
    /// per-block remainder while preparing the EVM block environment.
    pub milli_remainder: u64,
}

impl<H: BlockHeader> BuildPendingEnv<H> for BscNextBlockEnvAttributes {
    fn build_pending_env(
        parent: &SealedHeader<H>,
        block_overrides: Option<&alloy_rpc_types_eth::BlockOverrides>,
    ) -> Self {
        Self {
            inner: NextBlockEnvAttributes::build_pending_env(parent, block_overrides),
            // This is the RPC-side entry point (`eth_simulateV1`, local pending block), not
            // the miner. Simulation must not run Parlia finalization or sign system txs.
            mode: BscExecutionMode::Simulation,
            validator_cache_sink: None,
            turn_length_sink: None,
            state_root_precomputed_sink: None,
            trie_handle: None,
            state_root_deadline_ms: None,
            build_control: None,
            finish_diagnostics: None,
            milli_remainder: 0,
        }
    }
}

/// Type alias for system transactions to reduce complexity
type SystemTxs =
    Vec<reth_primitives_traits::Recovered<reth_primitives_traits::TxTy<crate::BscPrimitives>>>;

#[derive(Debug, Clone, Default)]
pub struct BscExecutionSharedCtxInner {
    /// current validators for miner to produce block.
    pub current_validators: Option<(Vec<Address>, Vec<VoteAddress>)>,
    /// max elected validators for miner to produce block.
    pub max_elected_validators: Option<U256>,
    /// validators election info for miner to produce block.
    pub validators_election_info: Option<Vec<ValidatorElectionInfo>>,
    /// turn length for miner to produce block.
    pub turn_length: Option<u8>,
    /// assembled system txs.
    pub assembled_system_txs: SystemTxs,
}

#[derive(Debug, Clone)]
pub struct BscExecutionSharedCtx {
    pub inner: Rc<RefCell<BscExecutionSharedCtxInner>>,
}

impl Default for BscExecutionSharedCtx {
    fn default() -> Self {
        Self { inner: Rc::new(RefCell::new(BscExecutionSharedCtxInner::default())) }
    }
}

/// Context for BSC block execution.
/// Contains all the fields from EthBlockExecutionCtx plus additional header field.
#[derive(Debug, Clone)]
pub struct BscBlockExecutionCtx<'a> {
    /// Immutable metadata prepared by canonical execution for BAL workers.
    pub(crate) bal_worker: Option<Arc<BscBalWorkerContext>>,
    /// Base Ethereum execution context.
    pub base: EthBlockExecutionCtx<'a>,
    /// Block header (optional for BSC-specific logic).
    pub header: Option<Header>,
    /// Block hash when known (sealed block), to avoid re-hashing.
    pub header_hash: Option<BlockHash>,
    /// What this execution is for: verifying, mining, or simulating.
    pub mode: BscExecutionMode,
    /// Sink for `current_validators` — written by builder in `finish()` and read by the
    /// payload layer after the builder is consumed. `None` for non-miner paths.
    pub validator_cache_sink: Option<ValidatorCacheSink>,
    /// Sink for `turn_length` — same lifecycle as `validator_cache_sink`.
    pub turn_length_sink: Option<Arc<Mutex<Option<u8>>>>,
    /// Sink for a precomputed `(state_root, trie_updates)` from a sparse-trie background
    /// task (reth 2.0 mechanism).
    ///
    /// Write direction is **reversed** vs the other sinks: the payload layer fills this
    /// **before** calling `finish`, and the builder reads it to skip the synchronous
    /// `state_root_with_updates` call. `None` in the bid simulator path and when the
    /// `--mining.use-sparse-trie-state-root` flag is off, triggering the legacy
    /// state-root path.
    pub state_root_precomputed_sink: Option<StateRootPrecomputedSink>,
    /// Sparse-trie state-root handle. The builder consumes this **after**
    /// `executor.finish()` runs BSC's post-execution system transactions (slash,
    /// fee distribution, validator-set updates), so those state changes are
    /// captured by the executor's `state_hook` before the hook is dropped (which
    /// signals the sparse-trie task to finalize). Calling `state_root()` before
    /// the executor is dropped would deadlock the task on `FinishedStateUpdates`.
    ///
    /// `Arc<Mutex<Option<_>>>` because `StateRootHandle` is `!Clone` (single-use
    /// receiver) and `BscBlockExecutionCtx` derives `Clone`.
    pub trie_handle: Option<Arc<Mutex<Option<reth_engine_tree::tree::StateRootHandle>>>>,
    /// See [`BscNextBlockEnvAttributes::state_root_deadline_ms`]. Bounds the
    /// sparse-trie `state_root()` wait in `finish`.
    pub state_root_deadline_ms: Option<u64>,
    /// Monotonic local-build budget and cancellation; absent for import and RPC.
    pub build_control: Option<crate::node::miner::build_control::BuildControl>,
    /// Miner-only bounded (attempt kind, consensus turn) labels for
    /// execution/finish diagnostics. None for import, RPC and bid simulation; never infer kind
    /// from transaction count.
    pub finish_diagnostics: Option<(&'static str, &'static str)>,
}

impl<'a> BscBlockExecutionCtx<'a> {
    pub(crate) fn header_by_hash(&self, hash: &BlockHash, number: u64) -> Option<Header> {
        super::util::header_by_hash_at(hash, number)
    }

    /// Convert to EthBlockExecutionCtx for compatibility with existing BlockAssembler.
    pub fn as_eth_context(&self) -> &EthBlockExecutionCtx<'a> {
        &self.base
    }
}

/// Ethereum-related EVM configuration.
#[derive(Debug, Clone)]
pub struct BscEvmConfig {
    /// Inner [`BscBlockExecutorFactory`].
    pub executor_factory:
        BscBlockExecutorFactory<RethReceiptBuilder, Arc<BscChainSpec>, BscEvmFactory>,
    /// BSC block assembler.
    pub block_assembler: BscBlockAssembler<BscChainSpec>,
}

impl BscEvmConfig {
    /// Creates a new Ethereum EVM configuration with the given chain spec.
    pub fn new(chain_spec: Arc<BscChainSpec>) -> Self {
        Self::bsc(chain_spec)
    }

    /// Creates a new Ethereum EVM configuration.
    pub fn bsc(chain_spec: Arc<BscChainSpec>) -> Self {
        Self::new_with_evm_factory(chain_spec, BscEvmFactory::default())
    }
}

impl BscEvmConfig {
    /// Creates a new Ethereum EVM configuration with the given chain spec and EVM factory.
    pub fn new_with_evm_factory(chain_spec: Arc<BscChainSpec>, evm_factory: BscEvmFactory) -> Self {
        Self {
            block_assembler: BscBlockAssembler::new(chain_spec.clone()),
            executor_factory: BscBlockExecutorFactory::new(
                RethReceiptBuilder::default(),
                chain_spec,
                evm_factory,
            ),
        }
    }

    /// Returns the chain spec associated with this configuration.
    pub const fn chain_spec(&self) -> &Arc<BscChainSpec> {
        self.executor_factory.spec()
    }

    /// Reconciles the rules and revm's fork-dependent environment after RPC overrides.
    /// The default cap continues to limit regular gas under Amsterdam. Keep custom RPC caps.
    /// Explicit opcode-0x44 overrides are captured by `BlockOverridesExt` before
    /// their presence is lost. Here we translate the remaining header-derived fields,
    /// without rebuilding the environment or resetting the caller's RPC configuration.
    pub(crate) fn with_block_rules(
        &self,
        mut evm_env: EvmEnv<BscHardfork, BscBlockEnv>,
    ) -> EvmEnv<BscHardfork, BscBlockEnv> {
        let number = evm_env.block_env.number.saturating_to();
        let timestamp = evm_env.block_env.timestamp.saturating_to();
        let spec =
            revm_spec_by_timestamp_and_block_number(self.chain_spec().clone(), timestamp, number);
        evm_env.block_env.inner.slot_num =
            self.chain_spec().bsc_slot_number(number, timestamp).unwrap_or_default();
        if spec == evm_env.cfg_env.spec {
            return evm_env;
        }

        let old_spec = SpecId::from(evm_env.cfg_env.spec);
        let new_spec = SpecId::from(spec);
        // BSC still exposes DIFFICULTY after Kepler, using revm's PREVRANDAO
        // field. Only translate header-derived values: an explicit RPC value is
        // already exposed by both Block accessors without changing header fields.
        if evm_env.block_env.opcode_44_override.is_none() {
            let block = &mut evm_env.block_env.inner;
            if old_spec < SpecId::MERGE && new_spec >= SpecId::MERGE {
                block.prevrandao.get_or_insert(block.difficulty.into());
            } else if old_spec >= SpecId::MERGE && new_spec < SpecId::MERGE {
                if let Some(random) = block.prevrandao {
                    block.difficulty = U256::from_be_bytes(random.0);
                }
            }
        }

        if old_spec < SpecId::CANCUN && new_spec >= SpecId::CANCUN {
            let params = self
                .chain_spec()
                .blob_params_at_timestamp(timestamp)
                .unwrap_or_else(BlobParams::cancun);
            // Same initial excess as next_evm_env on entry into Cancun. Preserve
            // any explicit blobBaseFee (including zero) already installed by
            // BlockOverridesExt, as well as an existing header-derived price.
            evm_env.block_env.inner.blob_excess_gas_and_price.get_or_insert_with(|| {
                BlobExcessGasAndPrice { excess_blob_gas: 0, blob_gasprice: params.calc_blob_fee(0) }
            });
            if evm_env.cfg_env.max_blobs_per_tx.is_none() {
                evm_env.cfg_env.set_max_blobs_per_tx(params.max_blobs_per_tx);
            }
        }
        evm_env.cfg_env.set_spec_and_mainnet_gas_params(spec);
        // Revm enables these flags on entry but leaves them set when an RPC override exits
        // Amsterdam.
        if new_spec < SpecId::AMSTERDAM {
            evm_env.cfg_env.enable_amsterdam_eip8037 = false;
            evm_env.cfg_env.enable_amsterdam_eip2780 = false;
        }
        if matches!(evm_env.cfg_env.tx_gas_limit_cap, None | Some(MAX_TX_GAS_LIMIT_OSAKA)) {
            evm_env.cfg_env.tx_gas_limit_cap =
                BscHardforks::is_osaka_active_at_timestamp(self.chain_spec(), number, timestamp)
                    .then_some(MAX_TX_GAS_LIMIT_OSAKA);
        }
        evm_env
    }
}

/// Ethereum block executor factory.
#[derive(Debug, Clone, Default, Copy)]
pub struct BscBlockExecutorFactory<
    R = RethReceiptBuilder,
    Spec = Arc<BscChainSpec>,
    EvmFactory = BscEvmFactory,
> {
    /// Receipt builder.
    receipt_builder: R,
    /// Chain specification.
    spec: Spec,
    /// EVM factory.
    evm_factory: EvmFactory,
}

impl<R, Spec, EvmFactory> BscBlockExecutorFactory<R, Spec, EvmFactory> {
    /// Creates a new [`BscBlockExecutorFactory`] with the given spec, [`EvmFactory`], and
    /// [`ReceiptBuilder`].
    pub const fn new(receipt_builder: R, spec: Spec, evm_factory: EvmFactory) -> Self {
        Self { receipt_builder, spec, evm_factory }
    }

    /// Exposes the receipt builder.
    pub const fn receipt_builder(&self) -> &R {
        &self.receipt_builder
    }

    /// Exposes the chain specification.
    pub const fn spec(&self) -> &Spec {
        &self.spec
    }
}

impl<R, Spec, EvmF> BlockExecutorFactory for BscBlockExecutorFactory<R, Spec, EvmF>
where
    R: ReceiptBuilder<Transaction = TransactionSigned, Receipt: TxReceipt<Log = Log>> + Clone,
    Spec: EthereumHardforks + BscHardforks + EthChainSpec + Hardforks + Clone,
    EvmF: EvmFactory<
        Tx: FromRecoveredTx<TransactionSigned> + FromTxWithEncoded<TransactionSigned>,
        BlockEnv = BscBlockEnv,
    >,
    R::Transaction: From<TransactionSigned> + Clone,
    Self: 'static,
    BscTxEnv: IntoTxEnv<<EvmF as EvmFactory>::Tx>,
{
    type EvmFactory = EvmF;
    type TxExecutionResult = BscTxResult<<EvmF as EvmFactory>::HaltReason>;
    type ExecutionCtx<'a> = BscBlockExecutionCtx<'a>;
    type Transaction = TransactionSigned;
    type Receipt = R::Receipt;
    type Executor<
        'a,
        DB: alloy_evm::block::StateDB,
        I: Inspector<<Self::EvmFactory as EvmFactory>::Context<DB>>,
    > = BscBlockExecutor<'a, <EvmF as EvmFactory>::Evm<DB, I>, Spec, R>;

    fn evm_factory(&self) -> &Self::EvmFactory {
        &self.evm_factory
    }

    fn create_executor<'a, DB, I>(
        &'a self,
        evm: <Self::EvmFactory as EvmFactory>::Evm<DB, I>,
        ctx: Self::ExecutionCtx<'a>,
    ) -> Self::Executor<'a, DB, I>
    where
        DB: alloy_evm::block::StateDB,
        I: Inspector<<Self::EvmFactory as EvmFactory>::Context<DB>>,
    {
        BscBlockExecutor::new(
            evm,
            ctx,
            BscExecutionSharedCtx::default(),
            self.spec().clone(),
            self.receipt_builder().clone(),
            SystemContract::new(self.spec().clone()),
        )
    }
}

pub(crate) const EIP1559_INITIAL_BASE_FEE: u64 = 0;

/// The [`EvmEnv`] that `header` itself presents to the EVM — go-bsc's
/// `core.NewEVMBlockContext(header, ..)`.
pub(crate) fn evm_env_for_header<Spec>(
    spec: &Spec,
    header: &Header,
) -> EvmEnv<BscHardfork, BscBlockEnv>
where
    Spec: BscHardforks + EthChainSpec + Clone,
{
    // `BscHardforks::` disambiguates from the same-named `EthereumHardforks` supertrait methods.
    let blob_params =
        BscHardforks::is_cancun_active_at_timestamp(spec, header.number, header.timestamp)
            .then(|| spec.blob_params_at_timestamp(header.timestamp))
            .flatten();
    let hardfork =
        revm_spec_by_timestamp_and_block_number(spec.clone(), header.timestamp(), header.number());
    let spec_id = SpecId::from(hardfork);

    let mut cfg_env = CfgEnv::new_with_spec(hardfork).with_chain_id(spec.chain().id());

    if let Some(blob_params) = &blob_params {
        cfg_env.set_max_blobs_per_tx(blob_params.max_blobs_per_tx);
    }
    // Keep the Osaka cap in all EVM environments. With EIP-8037, revm caps regular
    // execution at this value and puts the excess gas limit in the state reservoir.
    if BscHardforks::is_osaka_active_at_timestamp(spec, header.number, header.timestamp) {
        cfg_env.tx_gas_limit_cap = Some(MAX_TX_GAS_LIMIT_OSAKA);
    }

    // derive the EIP-4844 blob fees from the header's `excess_blob_gas` and the current blobparams
    let blob_excess_gas_and_price =
        header.excess_blob_gas.zip(blob_params).map(|(excess_blob_gas, params)| {
            let blob_gasprice = params.calc_blob_fee(excess_blob_gas);
            BlobExcessGasAndPrice { excess_blob_gas, blob_gasprice }
        });

    let block_env = BlockEnv {
        number: U256::from(header.number()),
        beneficiary: header.beneficiary(),
        timestamp: U256::from(header.timestamp()),
        difficulty: if spec_id >= SpecId::MERGE { U256::ZERO } else { header.difficulty() },
        // BSC does not replace the DIFFICULTY output with prevrandao so here we are setting
        // this to the difficulty values to ensure correct opcode outputs
        prevrandao: if spec_id >= SpecId::MERGE { Some(header.difficulty().into()) } else { None },
        gas_limit: header.gas_limit(),
        basefee: header.base_fee_per_gas().unwrap_or_default(),
        blob_excess_gas_and_price,
        slot_num: header.slot_number.unwrap_or_default(),
    };
    // The millisecond remainder lives in the header's `mix_hash` tail (BEP-520) — the
    // BscBlockEnv counterpart of go-bsc filling `BlockContext.MilliTimestamp` from
    // `header.MilliTimestamp()` in `NewEVMBlockContext`.
    let block_env = BscBlockEnv::new(block_env, millisecond_remainder(header));

    EvmEnv { cfg_env, block_env }
}

impl ConfigureEvm for BscEvmConfig
where
    Self: Send + Sync + Unpin + Clone + 'static,
{
    type Primitives = BscPrimitives;
    type Error = Infallible;
    type NextBlockEnvCtx = BscNextBlockEnvAttributes;
    type BlockExecutorFactory = BscBlockExecutorFactory;
    type BlockAssembler = BscBlockAssembler<BscChainSpec>;

    fn block_executor_factory(&self) -> &Self::BlockExecutorFactory {
        &self.executor_factory
    }

    fn block_assembler(&self) -> &Self::BlockAssembler {
        &self.block_assembler
    }

    fn evm_with_env<DB: Database>(&self, db: DB, evm_env: EvmEnvFor<Self>) -> EvmFor<Self, DB> {
        self.evm_factory().create_evm(db, self.with_block_rules(evm_env))
    }

    fn evm_with_env_and_inspector<DB, I>(
        &self,
        db: DB,
        evm_env: EvmEnvFor<Self>,
        inspector: I,
    ) -> EvmFor<Self, DB, I>
    where
        DB: Database,
        I: InspectorFor<Self, DB>,
    {
        self.evm_factory().create_evm_with_inspector(db, self.with_block_rules(evm_env), inspector)
    }

    fn evm_env(&self, header: &Header) -> Result<EvmEnv<BscHardfork, BscBlockEnv>, Self::Error> {
        Ok(evm_env_for_header(self.chain_spec(), header))
    }

    fn next_evm_env(
        &self,
        parent: &Header,
        attributes: &Self::NextBlockEnvCtx,
    ) -> Result<EvmEnv<BscHardfork, BscBlockEnv>, Self::Error> {
        let milli_remainder = attributes.milli_remainder;
        let attributes = &attributes.inner;
        // ensure we're not missing any timestamp based hardforks
        let spec_id = revm_spec_by_timestamp_and_block_number(
            self.chain_spec().clone(),
            attributes.timestamp,
            parent.number() + 1,
        );

        // configure evm env based on parent block
        let mut cfg_env =
            CfgEnv::new_with_spec(spec_id).with_chain_id(self.chain_spec().chain().id());

        let blob_params = self.chain_spec().blob_params_at_timestamp(attributes.timestamp);

        // if the parent block did not have excess blob gas (i.e. it was pre-cancun), but it is
        // cancun now, we need to set the excess blob gas to the default value(0)
        let blob_excess_gas_and_price = next_block_excess_blob_gas_with_mendel(
            self.chain_spec(),
            parent.number + 1,
            attributes.timestamp,
            parent,
            blob_params,
        )
        .map(|excess_blob_gas| {
            let blob_gasprice =
                blob_params.unwrap_or_else(BlobParams::cancun).calc_blob_fee(excess_blob_gas);
            BlobExcessGasAndPrice { excess_blob_gas, blob_gasprice }
        });

        // Match the regular gas cap used by evm_env_for_header, including at Amsterdam.
        if BscHardforks::is_osaka_active_at_timestamp(
            self.chain_spec(),
            parent.number + 1,
            attributes.timestamp,
        ) {
            cfg_env.tx_gas_limit_cap = Some(MAX_TX_GAS_LIMIT_OSAKA);
        }

        // Refer to geth-bsc: https://github.com/bnb-chain/bsc/blob/master/consensus/misc/eip1559/eip1559.go#L61
        let mut basefee = Some(EIP1559_INITIAL_BASE_FEE);

        let mut gas_limit = U256::from(parent.gas_limit);

        // If we are on the London fork boundary, we need to multiply the parent's gas limit by the
        // elasticity multiplier to get the new gas limit.
        if self
            .chain_spec()
            .inner
            .fork(EthereumHardfork::London)
            .transitions_at_block(parent.number + 1)
        {
            let elasticity_multiplier = self
                .chain_spec()
                .base_fee_params_at_timestamp(attributes.timestamp)
                .elasticity_multiplier;

            // multiply the gas limit by the elasticity multiplier
            gas_limit *= U256::from(elasticity_multiplier);

            // set the base fee to the initial base fee from the EIP-1559 spec
            basefee = Some(EIP1559_INITIAL_BASE_FEE);
        }

        let block_env = BlockEnv {
            number: U256::from(parent.number() + 1),
            beneficiary: attributes.suggested_fee_recipient,
            timestamp: U256::from(attributes.timestamp),
            difficulty: U256::ZERO,
            prevrandao: Some(attributes.prev_randao),
            gas_limit: attributes.gas_limit,
            // calculate basefee based on parent block's gas usage
            basefee: basefee.unwrap_or_default(),
            // calculate excess gas based on parent block's blob gas usage
            blob_excess_gas_and_price,
            slot_num: self
                .chain_spec()
                .bsc_slot_number(parent.number + 1, attributes.timestamp)
                .unwrap_or_default(),
        };
        let block_env = BscBlockEnv::new(block_env, milli_remainder);

        Ok(EvmEnv { cfg_env, block_env })
    }

    fn context_for_block<'a>(
        &self,
        block: &'a SealedBlock<BlockTy<Self::Primitives>>,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error> {
        Ok(BscBlockExecutionCtx {
            bal_worker: None,
            base: EthBlockExecutionCtx {
                tx_count_hint: Some(block.transaction_count()),
                parent_hash: block.header().parent_hash,
                parent_beacon_block_root: block.header().parent_beacon_block_root,
                ommers: &block.body().ommers,
                withdrawals: block.body().withdrawals.as_ref().map(|w| Cow::Borrowed(w.as_slice())),
                extra_data: block.header().extra_data.clone(),
                slot_number: block.header().slot_number,
            },
            header: Some(block.header().clone()),
            header_hash: Some(block.hash()),
            mode: BscExecutionMode::Import,
            validator_cache_sink: None,
            turn_length_sink: None,
            state_root_precomputed_sink: None,
            trie_handle: None,
            state_root_deadline_ms: None,
            build_control: None,
            finish_diagnostics: None,
        })
    }

    fn context_for_next_block(
        &self,
        parent: &SealedHeader<HeaderTy<Self::Primitives>>,
        attributes: Self::NextBlockEnvCtx,
    ) -> Result<ExecutionCtxFor<'_, Self>, Self::Error> {
        tracing::trace!(
            "Try to create next block ctx, next_block_numer={}, parent_hash={}, mode={:?}",
            parent.number + 1,
            parent.hash(),
            attributes.mode
        );
        Ok(BscBlockExecutionCtx {
            bal_worker: None,
            base: EthBlockExecutionCtx {
                tx_count_hint: None,
                parent_hash: parent.hash(),
                parent_beacon_block_root: attributes.inner.parent_beacon_block_root,
                ommers: &[],
                withdrawals: attributes.inner.withdrawals.map(|w| Cow::Owned(w.into_inner())),
                extra_data: attributes.inner.extra_data,
                slot_number: self
                    .chain_spec()
                    .bsc_slot_number(parent.number + 1, attributes.inner.timestamp),
            },
            header: None, // No header available for next block context
            header_hash: None,
            // Carried from the attributes rather than hard-coded: this hook is shared by
            // the miner, `eth_simulateV1` and the local pending-block path.
            mode: attributes.mode,
            validator_cache_sink: attributes.validator_cache_sink,
            turn_length_sink: attributes.turn_length_sink,
            state_root_precomputed_sink: attributes.state_root_precomputed_sink,
            trie_handle: attributes.trie_handle,
            state_root_deadline_ms: attributes.state_root_deadline_ms,
            build_control: attributes.build_control,
            finish_diagnostics: attributes.finish_diagnostics,
        })
    }

    fn create_executor<'a, DB, I>(
        &'a self,
        evm: EvmFor<Self, &'a mut State<DB>, I>,
        ctx: <Self::BlockExecutorFactory as BlockExecutorFactory>::ExecutionCtx<'a>,
    ) -> BlockExecutorFor<'a, Self::BlockExecutorFactory, &'a mut State<DB>, I>
    where
        DB: Database,
        I: InspectorFor<Self, &'a mut State<DB>> + 'a,
    {
        self.create_executor_with_state(evm, ctx)
    }

    fn create_executor_with_state<'a, 'db, DB, I>(
        &'a self,
        mut evm: EvmFor<Self, &'db mut State<DB>, I>,
        ctx: <Self::BlockExecutorFactory as BlockExecutorFactory>::ExecutionCtx<'a>,
    ) -> BlockExecutorFor<'a, Self::BlockExecutorFactory, &'db mut State<DB>, I>
    where
        DB: Database,
        I: InspectorFor<Self, &'db mut State<DB>>,
    {
        let record_bal = ctx.bal_worker.is_none() &&
            (evm.db().bal_state.bal_builder.is_some() ||
                ctx.header
                    .as_ref()
                    .is_some_and(|header| header.block_access_list_hash.is_some()));
        evm.db_mut().bal_state.bal_builder = None;
        let mut executor = self.executor_factory.create_executor(evm, ctx);
        if record_bal {
            executor.bal_recorder = Some(BscBalRecorder::new(|evm, bal| {
                evm.db_mut().bal_state.bal_builder = Some(bal);
            }));
        }
        executor
    }

    fn bal_worker_context<'a, DB: Database>(
        &self,
        executor: &BlockExecutorFor<'a, Self::BlockExecutorFactory, &mut State<DB>>,
        mut ctx: ExecutionCtxFor<'a, Self>,
    ) -> ExecutionCtxFor<'a, Self> {
        ctx.bal_worker = Some(Arc::new(BscBalWorkerContext {
            inner: executor.inner_ctx.clone(),
            lane: executor.lane.clone(),
        }));
        ctx
    }

    fn validate_bal_result<'a, 'db, DB: Database>(
        &self,
        executor: &mut BlockExecutorFor<'a, Self::BlockExecutorFactory, &'db mut State<DB>>,
        gas_limit: u64,
        result: Option<&reth_evm::TxExecutionResultFor<Self>>,
    ) -> Result<bool, reth_evm::execute::BlockExecutionError> {
        if let Some(result) = result.filter(|result| result.is_system) {
            executor.system_txs.push(result.tx.clone());
        } else {
            if !executor.system_txs.is_empty() {
                return Err(crate::node::evm::error::BscBlockExecutionError::Validation(
                    crate::node::evm::error::BscBlockValidationError::UnexpectedNormalTx,
                )
                .into());
            }
            executor.validate_tx_gas_limit(gas_limit)?;
        }
        Ok(true)
    }

    // payload builder use this method to create BscBlockBuilder.
    fn create_block_builder<'a, DB, I>(
        &'a self,
        evm: EvmFor<Self, &'a mut State<DB>, I>,
        parent: &'a SealedHeader<HeaderTy<Self::Primitives>>,
        ctx: <Self::BlockExecutorFactory as BlockExecutorFactory>::ExecutionCtx<'a>,
    ) -> impl BlockBuilder<
        Primitives = Self::Primitives,
        Executor = BlockExecutorFor<'a, Self::BlockExecutorFactory, &'a mut State<DB>, I>,
    >
    where
        DB: Database,
        I: InspectorFor<Self, &'a mut State<DB>> + 'a,
    {
        // just init a default custom ctx for mining block.
        let shared_ctx = BscExecutionSharedCtx::default();
        let record_bal = self.chain_spec().is_bsc_amsterdam_active(
            evm.block().number.saturating_to(),
            evm.block().timestamp.saturating_to(),
        );
        let mut bsc_executor = BscBlockExecutor::new(
            evm,
            ctx.clone(),
            shared_ctx.clone(),
            self.executor_factory.spec().clone(),
            *self.executor_factory.receipt_builder(),
            SystemContract::new(self.executor_factory.spec().clone()),
        );
        if ctx.mode == BscExecutionMode::Simulation {
            // Synthetic parents are local to the simulation and are not in the shared cache.
            bsc_executor.inner_ctx.parent_header = Some(parent.header().clone());
        }

        if record_bal {
            bsc_executor.bal_recorder = Some(BscBalRecorder::new(|evm, bal| {
                evm.db_mut().bal_state.bal_builder = Some(bal);
            }));
        }
        BscBlockBuilder::new(bsc_executor, ctx, shared_ctx, &self.block_assembler, parent)
    }
}

impl ConfigureEngineEvm<BscExecutionData> for BscEvmConfig
where
    Self: Send + Sync + Unpin + Clone + 'static,
{
    fn evm_env_for_payload(
        &self,
        payload: &BscExecutionData,
    ) -> Result<EvmEnv<BscHardfork, BscBlockEnv>, Self::Error> {
        self.evm_env(&payload.block.header)
    }

    fn context_for_payload<'a>(
        &self,
        payload: &'a BscExecutionData,
    ) -> Result<BscBlockExecutionCtx<'a>, Self::Error> {
        let block = &payload.block;
        Ok(BscBlockExecutionCtx {
            bal_worker: None,
            base: EthBlockExecutionCtx {
                tx_count_hint: Some(block.body.inner.transactions.len()),
                parent_hash: block.header.parent_hash(),
                parent_beacon_block_root: block.header.parent_beacon_block_root,
                ommers: &block.body.inner.ommers,
                withdrawals: block
                    .body
                    .inner
                    .withdrawals
                    .as_ref()
                    .map(|w| Cow::Borrowed(w.as_slice())),
                extra_data: block.header.extra_data.clone(),
                slot_number: block.header.slot_number,
            },
            header: Some(block.header.clone()),
            header_hash: Some(payload.block_hash_cached()),
            mode: BscExecutionMode::Import,
            validator_cache_sink: None,
            turn_length_sink: None,
            state_root_precomputed_sink: None,
            trie_handle: None,
            state_root_deadline_ms: None,
            build_control: None,
            finish_diagnostics: None,
        })
    }

    fn tx_iterator_for_payload(
        &self,
        payload: &BscExecutionData,
    ) -> Result<impl ExecutableTxIterator<Self>, Self::Error> {
        let txs = payload.block.body.inner.transactions.clone();
        Ok((txs, |tx: TransactionSigned| tx.try_into_recovered()))
    }
}

/// Map the latest active hardfork at the given timestamp or block number to a [`BscHardfork`].
pub fn revm_spec_by_timestamp_and_block_number(
    chain_spec: impl BscHardforks,
    timestamp: u64,
    block_number: u64,
) -> BscHardfork {
    let hooke = chain_spec.is_hooke_active_at_timestamp(block_number, timestamp);
    if chain_spec.is_bsc_amsterdam_active(block_number, timestamp) {
        if hooke {
            BscHardfork::AmsterdamWithHooke
        } else {
            BscHardfork::Amsterdam
        }
    } else if hooke {
        BscHardfork::Hooke
    } else if chain_spec.is_jenner_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Jenner
    } else if chain_spec.is_pasteur_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Pasteur
    } else if chain_spec.is_mendel_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Mendel
    } else if BscHardforks::is_osaka_active_at_timestamp(&chain_spec, block_number, timestamp) {
        BscHardfork::Osaka
    } else if chain_spec.is_fermi_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Fermi
    } else if chain_spec.is_maxwell_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Maxwell
    } else if chain_spec.is_lorentz_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Lorentz
    } else if chain_spec.is_pascal_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Pascal
    } else if chain_spec.is_bohr_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Bohr
    } else if chain_spec.is_haber_fix_active_at_timestamp(block_number, timestamp) {
        BscHardfork::HaberFix
    } else if chain_spec.is_haber_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Haber
    } else if BscHardforks::is_cancun_active_at_timestamp(&chain_spec, block_number, timestamp) {
        BscHardfork::Cancun
    } else if chain_spec.is_feynman_fix_active_at_timestamp(block_number, timestamp) {
        BscHardfork::FeynmanFix
    } else if chain_spec.is_feynman_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Feynman
    } else if chain_spec.is_kepler_active_at_timestamp(block_number, timestamp) {
        BscHardfork::Kepler
    } else if chain_spec.is_hertz_fix_active_at_block(block_number) {
        BscHardfork::HertzFix
    } else if chain_spec.is_hertz_active_at_block(block_number) {
        BscHardfork::Hertz
    } else if chain_spec.is_plato_active_at_block(block_number) {
        BscHardfork::Plato
    } else if chain_spec.is_luban_active_at_block(block_number) {
        BscHardfork::Luban
    } else if chain_spec.is_planck_active_at_block(block_number) {
        BscHardfork::Planck
    } else {
        // Dynamically determine the order for Moran, Nano, Gibbs for the current chain
        fn get_activation_block(fc: &reth_chainspec::ForkCondition) -> Option<u64> {
            match fc {
                reth_chainspec::ForkCondition::Block(b) => Some(*b),
                _ => None,
            }
        }
        let gibbs_block = get_activation_block(&chain_spec.bsc_fork_activation(BscHardfork::Gibbs));
        let moran_block = get_activation_block(&chain_spec.bsc_fork_activation(BscHardfork::Moran));
        let nano_block = get_activation_block(&chain_spec.bsc_fork_activation(BscHardfork::Nano));
        // Sort by activation block descending (newest first)
        let mut forks = vec![
            (gibbs_block, BscHardfork::Gibbs),
            (moran_block, BscHardfork::Moran),
            (nano_block, BscHardfork::Nano),
        ];
        #[allow(clippy::unnecessary_sort_by)]
        forks.sort_by(|a, b| b.0.cmp(&a.0));
        for &(_, fork) in &forks {
            if chain_spec.bsc_fork_activation(fork).active_at_block(block_number) {
                return fork;
            }
        }
        if chain_spec.is_euler_active_at_block(block_number) {
            BscHardfork::Euler
        } else if chain_spec.is_bruno_active_at_block(block_number) {
            BscHardfork::Bruno
        } else if chain_spec.is_mirror_sync_active_at_block(block_number) {
            BscHardfork::MirrorSync
        } else if chain_spec.is_niels_active_at_block(block_number) {
            BscHardfork::Niels
        } else if chain_spec.is_ramanujan_active_at_block(block_number) {
            BscHardfork::Ramanujan
        } else {
            BscHardfork::Frontier
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use alloy_primitives::B256;
    use reth_primitives_traits::SealedHeader;

    fn assert_storage_refund(env: EvmEnv<BscHardfork, BscBlockEnv>, limit: u64) {
        use crate::{consensus::SYSTEM_ADDRESS, evm::api::BscEvm};
        use reth_evm::Evm;
        use revm::{
            bytecode::Bytecode,
            context::{
                TxEnv,
                result::{EVMError, InvalidTransaction},
            },
            inspector::NoOpInspector,
            primitives::TxKind,
            state::AccountInfo,
        };
        use revm_database::InMemoryDB;

        let caller = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0x22);
        let funds = U256::from(1_000_000_000_000u64);
        let mut db = InMemoryDB::default();
        db.insert_account_info(caller, AccountInfo { balance: funds, ..Default::default() });
        // Clear an existing nonzero slot so both forks apply a real SSTORE refund.
        let clear = Bytecode::new_raw(alloy_primitives::hex!("600060005500").into());
        db.insert_account_info(contract, AccountInfo::default().with_code(clear));
        db.insert_account_storage(contract, U256::ZERO, U256::from(1)).unwrap();

        let amsterdam = env.cfg_env.enable_amsterdam_eip8037;
        assert_eq!(env.cfg_env.tx_gas_limit_cap, Some(MAX_TX_GAS_LIMIT_OSAKA));
        let mut evm = BscEvm::new(env, db, NoOpInspector, false, false);
        let tx = BscTxEnv::new(
            TxEnv::builder()
                .caller(caller)
                .chain_id(Some(56))
                .gas_limit(limit)
                .gas_price(2)
                .kind(TxKind::Call(contract))
                .build()
                .unwrap(),
        );
        let result = evm.transact(tx);
        if !amsterdam && limit > MAX_TX_GAS_LIMIT_OSAKA {
            assert!(matches!(
                result.unwrap_err(),
                EVMError::Transaction(InvalidTransaction::TxGasLimitGreaterThanCap {
                    gas_limit, cap: MAX_TX_GAS_LIMIT_OSAKA
                }) if gas_limit == limit
            ));
            return;
        }
        let out = result.unwrap();
        assert!(out.result.is_success());
        assert!(out.result.gas().final_refunded() > 0);
        let fee = U256::from(out.result.tx_gas_used()) * U256::from(2);
        assert_eq!(funds - out.state[&caller].info.balance, fee);
        assert_eq!(out.state[&SYSTEM_ADDRESS].info.balance, fee);
    }

    #[test]
    fn amsterdam_gas_cap_and_refunds_across_evm_environments() {
        use reth_chainspec::ForkCondition;
        let time = 2_000_000_000;
        let parent = SealedHeader::seal_slow(Header {
            number: 100_000_000,
            timestamp: time - 1,
            gas_limit: 40_000_000,
            base_fee_per_gas: Some(0),
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            ..Default::default()
        });
        let mut attrs = <BscNextBlockEnvAttributes as BuildPendingEnv<Header>>::build_pending_env(
            &parent, None,
        );
        attrs.inner.timestamp = time;
        let mut header = parent.header().clone();
        header.timestamp = time;
        header.number += 1;

        for (hooke_time, before, after) in [
            (time + 5, BscHardfork::Jenner, BscHardfork::Amsterdam),
            (time - 5, BscHardfork::Hooke, BscHardfork::AmsterdamWithHooke),
        ] {
            let mut spec = crate::chainspec::bsc::bsc_mainnet();
            spec.hardforks.insert(BscHardfork::Jenner, ForkCondition::Timestamp(time - 10));
            spec.hardforks.insert(BscHardfork::Hooke, ForkCondition::Timestamp(hooke_time));
            spec.hardforks.insert(BscHardfork::Amsterdam, ForkCondition::Timestamp(time));
            let cfg = BscEvmConfig::bsc(std::sync::Arc::new(BscChainSpec::from(spec)));
            let old = cfg.evm_env(&parent).unwrap();
            let mut rpc = old.clone();
            rpc.block_env.inner.timestamp = U256::from(time);
            for (env, expected) in [
                (old, before),
                (cfg.evm_env(&header).unwrap(), after),
                (cfg.next_evm_env(&parent, &attrs).unwrap(), after),
                (cfg.with_block_rules(rpc), after),
            ] {
                assert_eq!(env.cfg_env.spec, expected);
                assert_eq!(env.cfg_env.enable_amsterdam_eip8037, expected == after);
                // The larger transaction also leaves unused state gas after activation.
                assert_storage_refund(env.clone(), 500_000);
                assert_storage_refund(env, 20_000_000);
            }
        }
    }

    /// `evm_env(header)` must decode the BEP-520 millisecond remainder out of the
    /// header's `mix_hash` tail into [`BscBlockEnv`] — the counterpart of go-bsc
    /// filling `BlockContext.MilliTimestamp` from `header.MilliTimestamp()` in
    /// `NewEVMBlockContext` (the only fill point on the header-derived paths).
    #[test]
    fn evm_env_fills_millisecond_remainder_from_header() {
        let chain_spec = crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet());
        let evm_config = BscEvmConfig::bsc(std::sync::Arc::new(chain_spec));

        // Post-Lorentz header: seconds in `timestamp`, remainder in the mix_hash tail.
        let mut header = Header {
            number: 50_000_000,
            timestamp: 1_780_000_000,
            gas_limit: 30_000_000,
            ..Default::default()
        };
        crate::consensus::parlia::util::set_millisecond_part_of_timestamp(
            1_780_000_000_750,
            &mut header,
        );
        let env = evm_config.evm_env(&header).unwrap();
        assert_eq!(env.block_env.milli_remainder, 750);
        assert_eq!(env.block_env.milli_timestamp(), 1_780_000_000_750);
        assert_eq!(
            env.block_env.milli_timestamp(),
            crate::consensus::parlia::util::calculate_millisecond_timestamp(&header),
            "env and header millisecond sources must agree"
        );

        // Pre-Lorentz-shaped header (zero mix_hash): remainder 0, value Time*1000.
        header.mix_hash = B256::ZERO;
        let env = evm_config.evm_env(&header).unwrap();
        assert_eq!(env.block_env.milli_remainder, 0);
        assert_eq!(env.block_env.milli_timestamp(), 1_780_000_000_000);

        // Stale-immunity across the generic `inner_mut()` mutation path (block
        // overrides, traceCallMany's bump, callBundle): the live value follows the
        // mutated seconds and keeps the original remainder.
        crate::consensus::parlia::util::set_millisecond_part_of_timestamp(
            1_780_000_000_750,
            &mut header,
        );
        let mut env = evm_config.evm_env(&header).unwrap();
        use alloy_evm::env::BlockEnvironment;
        env.block_env.inner_mut().timestamp = U256::from(1_790_000_000u64);
        assert_eq!(env.block_env.milli_timestamp(), 1_790_000_000_750);
    }

    /// `next_evm_env` (miner / pending / simulate paths) carries a zero remainder until
    /// the miner threads its planned millisecond timestamp through the attributes (R4).
    #[test]
    fn next_evm_env_defaults_to_zero_remainder() {
        let chain_spec = crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet());
        let evm_config = BscEvmConfig::bsc(std::sync::Arc::new(chain_spec));

        let parent = SealedHeader::seal_slow(Header {
            number: 50_000_000,
            timestamp: 1_780_000_000,
            gas_limit: 30_000_000,
            ..Default::default()
        });
        let attrs = <BscNextBlockEnvAttributes as BuildPendingEnv<Header>>::build_pending_env(
            &parent, None,
        );
        let env = evm_config.next_evm_env(&parent, &attrs).unwrap();
        assert_eq!(env.block_env.milli_remainder, 0);
        assert_eq!(
            env.block_env.milli_timestamp(),
            env.block_env.timestamp.saturating_to::<u64>() * 1000
        );
    }

    /// The miner threads `block_timestamp_ms % 1000` through the attributes; the env's
    /// live millisecond value must equal both the planned value and what the sealed
    /// header will report via `calculate_millisecond_timestamp` once the same remainder
    /// is written into its `mix_hash` (the two millisecond sources must agree).
    #[test]
    fn next_evm_env_carries_the_miner_millisecond_remainder() {
        let chain_spec = crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet());
        let evm_config = BscEvmConfig::bsc(std::sync::Arc::new(chain_spec));

        let parent = SealedHeader::seal_slow(Header {
            number: 50_000_000,
            timestamp: 1_780_000_000,
            gas_limit: 30_000_000,
            ..Default::default()
        });
        // The planned millisecond timestamp a miner would compute for the next slot.
        let block_timestamp_ms: u64 = 1_780_000_000_750;
        let mut attrs = <BscNextBlockEnvAttributes as BuildPendingEnv<Header>>::build_pending_env(
            &parent, None,
        );
        attrs.inner.timestamp = block_timestamp_ms / 1000;
        attrs.milli_remainder = block_timestamp_ms % 1000;

        let env = evm_config.next_evm_env(&parent, &attrs).unwrap();
        assert_eq!(env.block_env.milli_remainder, 750);
        assert_eq!(env.block_env.milli_timestamp(), block_timestamp_ms);

        // Sealing the same value into a header (what finalize does via
        // `set_millisecond_part_of_timestamp`) reports the identical milliseconds.
        let mut sealed = Header { timestamp: block_timestamp_ms / 1000, ..Default::default() };
        crate::consensus::parlia::util::set_millisecond_part_of_timestamp(
            block_timestamp_ms,
            &mut sealed,
        );
        assert_eq!(
            env.block_env.milli_timestamp(),
            crate::consensus::parlia::util::calculate_millisecond_timestamp(&sealed),
        );
    }

    /// Regression guard for <https://github.com/bnb-chain/reth-bsc/issues/451>.
    ///
    /// `build_pending_env` feeds `eth_simulateV1` and the local pending block, so it must not
    /// select a finalizing mode: that makes a read-only RPC try to sign system transactions —
    /// failing without a validator key, and silently injecting a reward tx with one.
    #[test]
    fn rpc_pending_env_does_not_select_a_finalizing_mode() {
        let parent = SealedHeader::seal_slow(Header::default());
        let attrs = <BscNextBlockEnvAttributes as BuildPendingEnv<Header>>::build_pending_env(
            &parent, None,
        );

        assert_eq!(
            attrs.mode,
            BscExecutionMode::Simulation,
            "a read-only pending env must not select a mode that signs system transactions"
        );
    }

    #[test]
    fn amsterdam_next_block_uses_child_height_for_slot() {
        let mut spec = crate::chainspec::bsc::bsc_mainnet();
        spec.hardforks.insert(
            reth_ethereum_forks::EthereumHardfork::London,
            reth_chainspec::ForkCondition::Block(0),
        );
        spec.hardforks
            .insert(BscHardfork::Amsterdam, reth_chainspec::ForkCondition::Timestamp(100));
        let config = BscEvmConfig::new(Arc::new(BscChainSpec::from(spec)));
        let parent =
            SealedHeader::seal_slow(Header { number: 99, timestamp: 98, ..Default::default() });
        for (timestamp, expected) in [(99, None), (100, Some(100))] {
            for supplied in [None, Some(100), Some(123456)] {
                let mut attrs =
                    <BscNextBlockEnvAttributes as BuildPendingEnv<Header>>::build_pending_env(
                        &parent, None,
                    );
                attrs.inner.timestamp = timestamp;
                attrs.inner.slot_number = supplied;
                let env = config.next_evm_env(&parent, &attrs).unwrap();
                let ctx = config.context_for_next_block(&parent, attrs).unwrap();
                assert_eq!(ctx.base.slot_number, expected);
                assert_eq!(env.block_env.slot_num, expected.unwrap_or_default());
            }
        }
    }

    /// Regression guard for <https://github.com/bnb-chain/reth-bsc/issues/464>.
    ///
    /// `context_for_next_block` must carry the mode from the attributes, never re-decide it:
    /// forcing finalization made `eth_getBlockByNumber("pending")` return `null` on any node
    /// without a validator key.
    #[test]
    fn next_block_ctx_carries_the_mode_from_the_attributes() {
        let chain_spec = Arc::new(BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet()));
        let evm_config = BscEvmConfig::new(chain_spec);
        let parent = SealedHeader::seal_slow(Header::default());

        // The RPC pending-block / `eth_simulateV1` entry point.
        let pending_attrs =
            <BscNextBlockEnvAttributes as BuildPendingEnv<Header>>::build_pending_env(
                &parent, None,
            );
        let ctx = evm_config.context_for_next_block(&parent, pending_attrs).unwrap();
        assert_eq!(
            ctx.mode,
            BscExecutionMode::Simulation,
            "pending-block ctx must not require a validator key to finalize"
        );

        // The miner passes its attributes through the same hook and must keep finalizing.
        let mut mining_attrs =
            <BscNextBlockEnvAttributes as BuildPendingEnv<Header>>::build_pending_env(
                &parent, None,
            );
        mining_attrs.mode = BscExecutionMode::Mining;
        let ctx = evm_config.context_for_next_block(&parent, mining_attrs).unwrap();
        assert_eq!(ctx.mode, BscExecutionMode::Mining, "mining must still run Parlia finalization");
    }
}

/// Parent-derived information shared by speculative executors; never updated by workers.
#[derive(Debug, Clone)]
pub(crate) struct BscBalWorkerContext {
    pub inner: InnerExecutionContext,
    pub lane: crate::consensus::payment_lane::state::LaneState,
}
