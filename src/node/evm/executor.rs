use super::{
    bal::BscBalRecorder,
    config::{revm_spec_by_timestamp_and_block_number, BscBlockExecutionCtx, BscExecutionMode},
    gas::{AmsterdamGas, ProducerGasLimits},
    patch::HertzPatchManager,
};
use crate::{
    consensus::{
        parlia::{
            util::calculate_millisecond_timestamp, Parlia, Snapshot, SnapshotProvider, VoteAddress,
        },
        payment_lane::{
            state::LaneState, LaneError, LaneLiveState, LaneType, PAYMENT_LANE_CONTRACT,
        },
    },
    evm::{
        blacklist::{self, BlacklistedAddressError},
        precompiles,
        transaction::BscTxEnv,
    },
    hardforks::BscHardforks,
    metrics::{
        BscBlockchainMetrics, BscConsensusMetrics, BscExecutorMetrics, BscRewardsMetrics,
        BscVoteMetrics,
    },
    node::evm::{
        config::BscExecutionSharedCtx,
        error::{lane_reject, BscBlockExecutionError, BscBlockValidationError},
    },
    system_contracts::{
        feynman_fork::ValidatorElectionInfo, get_upgrade_system_contracts, is_system_transaction,
        SystemContract,
    },
};
use alloy_consensus::{constants::KECCAK_EMPTY, Header, Transaction as _, TxReceipt, TxType};
use alloy_eips::{
    eip2935::{HISTORY_STORAGE_ADDRESS, HISTORY_STORAGE_CODE},
    eip7685::Requests,
    Encodable2718,
};
use alloy_evm::{
    block::{ExecutableTx, GasOutput, TxResult},
    eth::receipt_builder::ReceiptBuilderCtx,
};
use alloy_primitives::{hex, keccak256, uint, Address, BlockNumber, Bytes, U256};
use reth_chainspec::{EthChainSpec, EthereumHardforks, Hardforks};
use reth_ethereum_primitives::TransactionSigned;
use reth_evm::{
    block::BlockValidationError,
    eth::receipt_builder::ReceiptBuilder,
    execute::{BlockExecutionError, BlockExecutor},
    Evm, FromRecoveredTx, FromTxWithEncoded, IntoTxEnv,
};
use reth_primitives_traits::Recovered;
use reth_provider::BlockExecutionResult;
use revm::{
    context::result::{ExecutionResult, Output, ResultAndState, ResultGas, SuccessReason},
    context_interface::{block::Block, result::InvalidTransaction},
    database_interface::DBErrorMarker,
    state::{Account as RevmAccount, Bytecode, EvmState},
    Database as _, DatabaseCommit,
};
use std::{collections::HashMap, sync::Arc};
use tracing::{debug, error, info, trace, warn};

/// Result of executing a single BSC transaction.
pub struct BscTxResult<H> {
    pub inner: ResultAndState<H>,
    pub blob_gas_used: u64,
    pub tx_type: TxType,
    pub tx: TransactionSigned,
    pub is_system: bool,
    pub lane_type: LaneType,
}

impl<H: Send + 'static> TxResult for BscTxResult<H> {
    type HaltReason = H;

    fn result(&self) -> &ResultAndState<H> {
        &self.inner
    }

    fn into_result(self) -> ResultAndState<H> {
        self.inner
    }
}

/// Helper type for the input of post execution.
#[allow(clippy::type_complexity)]
#[derive(Debug, Clone)]
pub(crate) struct InnerExecutionContext {
    pub(crate) current_validators: Option<(Vec<Address>, HashMap<Address, VoteAddress>)>,
    pub(crate) expected_turn_length: Option<u8>,
    pub(crate) max_elected_validators: Option<U256>,
    pub(crate) validators_election_info: Option<Vec<ValidatorElectionInfo>>,
    pub(crate) snap: Option<Snapshot>,
    /// Computed once from the parent snapshot when building a block or simulating a bid.
    pub(crate) system_gas_reserve: u64,
    pub(crate) header: Option<Header>,
    pub(crate) parent_header: Option<Header>,
}

pub struct BscBlockExecutor<'a, EVM, Spec, R: ReceiptBuilder>
where
    Spec: EthChainSpec,
{
    /// Reference to the specification object.
    pub(super) spec: Spec,
    /// Inner EVM.
    pub(super) evm: EVM,
    /// Gas used in the block.
    pub(super) gas_used: u64,
    pub(super) amsterdam_gas: Option<AmsterdamGas>,
    /// Whether the DB still holds the parent's post-state, i.e. nothing in this block has been
    /// committed yet. The `LaneParentState` impl refuses to read `0x2007` once it is false.
    pub(super) db_at_parent_state: bool,
    /// Whether this block has changed `0x2007` — its code as much as its storage, since a
    /// replaced contract can change what the getters mean. Invalidates the lane config the
    /// block's children would otherwise inherit. Maintained by [`Self::commit_state`].
    pub(super) lane_contract_changed: bool,
    /// This block's BEP-703 lane. Switched off until the parent is Jenner-active.
    pub(super) lane: LaneState,
    /// Total blob gas used in the block.
    pub(super) blob_gas_used: u64,
    /// Receipts of executed transactions.
    pub(super) receipts: Vec<R::Receipt>,
    /// System txs
    pub(super) system_txs: Vec<R::Transaction>,
    /// Receipt builder.
    pub(super) receipt_builder: R,
    /// System contracts used to trigger fork specific logic.
    pub(super) system_contracts: SystemContract<Spec>,
    /// Hertz patch manager for compatibility.
    hertz_patch_manager: HertzPatchManager,
    /// Context for block execution.
    pub(super) ctx: BscBlockExecutionCtx<'a>,
    /// BSC-specific BAL recorder; absent when BAL recording is disabled.
    pub(super) bal_recorder: Option<BscBalRecorder<EVM>>,
    /// Snapshot provider for accessing Parlia validator snapshots.
    pub(super) snapshot_provider: Option<Arc<dyn SnapshotProvider + Send + Sync>>,
    /// Parlia consensus instance.
    pub(crate) parlia: Arc<Parlia<Spec>>,
    /// Inner execution context.
    pub(super) inner_ctx: InnerExecutionContext,
    /// Shared context for block execution.
    pub(super) shared_ctx: BscExecutionSharedCtx,
    /// Consensus metrics for tracking block height and other consensus stats.
    pub(super) consensus_metrics: BscConsensusMetrics,
    /// Blockchain metrics for tracking receipts and block processing.
    pub(super) blockchain_metrics: BscBlockchainMetrics,
    /// Vote metrics for tracking attestation errors.
    pub(super) vote_metrics: BscVoteMetrics,
    /// Executor metrics for tracking block execution.
    pub(super) executor_metrics: BscExecutorMetrics,
    /// Rewards metrics for tracking reward distributions.
    pub(super) rewards_metrics: BscRewardsMetrics,
    /// Deferred error from commit_transaction (e.g. hertz patch), returned from finish().
    pub(super) deferred_error: Option<BlockExecutionError>,
    execution_diagnostics: crate::node::miner::state_read_diagnostics::ExecutionObservation,
}

impl<'a, EVM, Spec, R: ReceiptBuilder> BscBlockExecutor<'a, EVM, Spec, R>
where
    EVM: Evm<
        DB: alloy_evm::block::StateDB,
        Tx: FromRecoveredTx<R::Transaction>
                + FromRecoveredTx<TransactionSigned>
                + FromTxWithEncoded<TransactionSigned>,
        BlockEnv = crate::evm::block_env::BscBlockEnv,
    >,
    Spec: EthereumHardforks + BscHardforks + EthChainSpec + Hardforks + Clone + 'static,
    R: ReceiptBuilder<Transaction = TransactionSigned, Receipt: TxReceipt>,
    <R as ReceiptBuilder>::Transaction: Unpin + From<TransactionSigned>,
    <EVM as alloy_evm::Evm>::Tx: FromTxWithEncoded<<R as ReceiptBuilder>::Transaction>,
    BscTxEnv: IntoTxEnv<<EVM as alloy_evm::Evm>::Tx>,
    R::Transaction: Into<TransactionSigned>,
{
    /// Creates a new BscBlockExecutor.
    pub(crate) fn new(
        evm: EVM,
        ctx: BscBlockExecutionCtx<'a>,
        shared_ctx: BscExecutionSharedCtx,
        spec: Spec,
        receipt_builder: R,
        system_contracts: SystemContract<Spec>,
    ) -> Self {
        let is_mainnet = spec.chain().id() == 56; // BSC mainnet chain ID
        let hertz_patch_manager = HertzPatchManager::new(is_mainnet);

        trace!("Succeed to new block executor, header: {:?}", ctx.header);
        if let Some(ref header) = ctx.header {
            crate::node::evm::util::insert_header_to_cache_with_hash(
                header.clone(),
                ctx.header_hash,
            );
        } else if ctx.mode == BscExecutionMode::Import {
            warn!(
                "No header found in the context, block_number: {:?}",
                evm.block().number().to::<u64>()
            );
        }

        let parlia = Arc::new(Parlia::new(Arc::new(spec.clone()), 200));
        let execution_diagnostics =
            crate::node::miner::state_read_diagnostics::ExecutionObservation::new(
                ctx.finish_diagnostics,
            );
        let amsterdam_gas = evm.cfg_env().enable_amsterdam_eip8037.then(AmsterdamGas::default);
        let worker = ctx.bal_worker.clone();
        let mut executor = Self {
            amsterdam_gas,
            execution_diagnostics,
            spec,
            evm,
            gas_used: 0,
            db_at_parent_state: true,
            lane_contract_changed: false,
            lane: LaneState::off(),
            blob_gas_used: 0,
            receipts: vec![],
            system_txs: vec![],
            receipt_builder,
            system_contracts,
            hertz_patch_manager,
            ctx,
            shared_ctx,
            bal_recorder: None,
            snapshot_provider: crate::shared::get_snapshot_provider().cloned(),
            parlia,
            inner_ctx: InnerExecutionContext {
                current_validators: None,
                expected_turn_length: None,
                max_elected_validators: None,
                validators_election_info: None,
                snap: None,
                system_gas_reserve: 0,
                header: None,
                parent_header: None,
            },
            consensus_metrics: BscConsensusMetrics::default(),
            blockchain_metrics: BscBlockchainMetrics::default(),
            vote_metrics: BscVoteMetrics::default(),
            executor_metrics: BscExecutorMetrics::default(),
            rewards_metrics: BscRewardsMetrics::default(),
            deferred_error: None,
        };
        if let Some(worker) = worker {
            executor.inner_ctx = worker.inner.clone();
            executor.lane = worker.lane.clone();
        }
        executor
    }

    /// Applies system contract upgrades if the Feynman fork is not yet active.
    ///
    /// Pre-Feynman upgrades run at block begin, later ones at block end. The upgraded state reaches
    /// the incremental state-root computation automatically: the DB-level state hook streams on
    /// every `commit` (see the note in `commit_transaction`).
    fn upgrade_contracts(
        &mut self,
        block_number: BlockNumber,
        block_timestamp: u64,
        parent_timestamp: u64,
    ) -> Result<(), BlockExecutionError> {
        trace!(
            target: "bsc::executor::upgrade",
            block_number,
            block_timestamp,
            parent_timestamp,
            "Calling get_upgrade_system_contracts"
        );

        let contracts = get_upgrade_system_contracts(
            &self.spec,
            block_number,
            block_timestamp,
            parent_timestamp,
        )
        .map_err(|_| BlockExecutionError::msg("Failed to get upgrade system contracts"))?;

        for (address, maybe_code) in contracts {
            if let Some(code) = maybe_code {
                debug!(
                    target: "bsc::executor::upgrade",
                    block_number,
                    address = ?address,
                    code_len = code.len(),
                    "Upgrading system contract"
                );
                self.upgrade_system_contract(address, code)?;
            }
        }

        Ok(())
    }

    /// Mimics Geth-BSC's TryUpdateBuildInSystemContract function
    fn try_update_build_in_system_contract(
        &mut self,
        block_number: BlockNumber,
        block_timestamp: u64,
        parent_timestamp: u64,
        at_block_begin: bool,
    ) -> Result<(), BlockExecutionError> {
        if at_block_begin {
            // Upgrade system contracts before Feynman at block begin
            if !self.spec.is_feynman_active_at_timestamp(block_number, parent_timestamp) {
                trace!(
                    target: "bsc::executor::upgrade",
                    block_number,
                    parent_timestamp,
                    "Upgrading system contracts at block begin (before Feynman)"
                );
                self.upgrade_contracts(block_number, block_timestamp, parent_timestamp)?;
            }

            // HistoryStorageAddress is a special system contract in BSC, which can't be upgraded
            // This must be done at block begin when Prague activates
            if self.spec.is_prague_transition_at_block_and_timestamp(
                block_number,
                block_timestamp,
                parent_timestamp,
            ) {
                info!(
                    target: "bsc::executor::prague",
                    block_number,
                    block_timestamp,
                    "Deploying HistoryStorageAddress contract (Prague transition at block begin)"
                );
                self.apply_history_storage_account(block_number)?;
            }

            // BEP-702 3.16: the CAS20 registries get their account sentinels when
            // Jenner activates, so EIP-161 cannot clear them and GovHub sees code.
            if self.spec.is_jenner_transition_at_timestamp(
                block_number,
                block_timestamp,
                parent_timestamp,
            ) {
                self.seed_cas20_registries(block_number)?;
            }
        } else {
            // Upgrade system contracts after Feynman at block end
            if self.spec.is_feynman_active_at_timestamp(block_number, parent_timestamp) {
                trace!(
                    target: "bsc::executor::upgrade",
                    block_number,
                    parent_timestamp,
                    "Upgrading system contracts at block end (Feynman active)"
                );
                self.upgrade_contracts(block_number, block_timestamp, parent_timestamp)?;
            }
        }
        Ok(())
    }

    /// Initializes the feynman contracts
    fn initialize_feynman_contracts(
        &mut self,
        beneficiary: Address,
    ) -> Result<(), BlockExecutionError> {
        let txs = self.system_contracts.feynman_contracts_txs();
        for tx in txs {
            self.transact_system_tx(tx.into(), beneficiary)?;
        }
        Ok(())
    }

    /// Initializes the genesis contracts
    fn deploy_genesis_contracts(
        &mut self,
        beneficiary: Address,
    ) -> Result<(), BlockExecutionError> {
        let txs = self.system_contracts.genesis_contracts_txs();
        for tx in txs {
            self.transact_system_tx(tx.into(), beneficiary)?;
        }
        Ok(())
    }

    /// Replaces the code of a system contract in state.
    fn upgrade_system_contract(
        &mut self,
        address: Address,
        code: Bytecode,
    ) -> Result<(), BlockExecutionError> {
        let info = self
            .evm
            .db_mut()
            .basic(address)
            .map_err(BlockExecutionError::other)?
            .unwrap_or_default();
        // Build the account from the PRE-upgrade info and mutate afterwards.
        // `impl From<AccountInfo> for Account` snapshots the value it is given into
        // `original_info`, and reth's `evm_state_to_hashed_post_state` decides whether an
        // account changed with `info != original_info()`. Mutating before the conversion makes
        // those two equal, so the state-root task silently drops the new code hash while
        // the commit below still applies it -- the sparse root then disagrees with the serial
        // one and the block seals an invalid state root.
        let mut account = RevmAccount::from(info);
        account.info.code_hash = code.hash_slow();
        account.info.code = Some(code);
        account.mark_touch();
        let mut changes: EvmState = Default::default();
        changes.insert(address, account);

        // The upgraded account's new `code_hash` must reach the incremental state-root
        // computation, or the block commits a root describing the un-upgraded contract (this
        // split bsc-qanet at the Pasteur transition, block 21323714: geth computed the true root
        // and rejected the block while every reth node agreed on the stale one). The DB-level
        // state hook streams every `commit` to the state-root task, so committing alone suffices.
        self.commit_state(changes);
        Ok(())
    }

    /// Plants the CAS20 registries' account sentinels (BEP-702 3.16), the way go-bsc's
    /// `SeedCAS20Activation` does at the Jenner transition. An account that already
    /// carries code is left alone: overwriting it would destroy it.
    pub(crate) fn seed_cas20_registries(
        &mut self,
        block_number: BlockNumber,
    ) -> Result<(), BlockExecutionError> {
        use crate::evm::precompiles::cas20;

        for address in [cas20::ACTIVATION_REGISTRY_ADDRESS, cas20::POLICY_REGISTRY_ADDRESS] {
            let db = self.evm.db_mut();
            let old_info = db.basic(address).map_err(BlockExecutionError::other)?;
            let info = old_info.unwrap_or_default();
            if info.code_hash != revm::primitives::KECCAK_EMPTY &&
                info.code_hash != alloy_primitives::B256::ZERO
            {
                error!(
                    target: "bsc::executor::cas20",
                    block_number,
                    ?address,
                    code_hash = ?info.code_hash,
                    "CAS20 registry already carries code"
                );
                continue;
            }
            let code = cas20::marker_bytecode();
            // Build from the pre-seed info and mutate afterwards: `From<AccountInfo>` snapshots
            // its input into `original_info`, and the state-root task skips accounts whose
            // `info == original_info()`, so mutating first would drop the sentinel from the
            // sealed root while `commit` still applies it.
            let mut account = RevmAccount::from(info);
            account.info.code_hash = code.hash_slow();
            account.info.code = Some(code);
            account.mark_touch();
            let mut changes: EvmState = Default::default();
            changes.insert(address, account);
            // As for every other block-begin write, the DB-level state hook streams this
            // commit to the incremental state-root task.
            self.commit_state(changes);
            info!(target: "bsc::executor::cas20", block_number, ?address, "Seeded CAS20 registry sentinel (Jenner transition)");
        }
        Ok(())
    }

    pub(crate) fn apply_history_storage_account(
        &mut self,
        block_number: BlockNumber,
    ) -> Result<bool, BlockExecutionError> {
        info!(
            target: "bsc::executor::prague",
            block_number,
            address = ?HISTORY_STORAGE_ADDRESS,
            "Deploying HistoryStorageAddress contract (Prague transition)"
        );

        let db = self.evm.db_mut();
        let old_info = db.basic(HISTORY_STORAGE_ADDRESS).map_err(|err| {
            error!(
                target: "bsc::executor::prague",
                block_number,
                error = ?err,
                "Failed to load HistoryStorageAddress account",
            );
            BlockExecutionError::other(err)
        })?;
        debug!(
            target: "bsc::executor::prague",
            block_number,
            old_nonce = ?old_info.as_ref().map(|i| i.nonce),
            old_code_hash = ?old_info.as_ref().map(|i| i.code_hash),
            "HistoryStorageAddress account before deployment"
        );

        // Same ordering requirement as `upgrade_system_contract`: construct from the
        // pre-deployment info so `original_info` holds the old value, then mutate. Building
        // from the already-mutated info makes `info == original_info()` and the deployment
        // never reaches the incremental state-root computation.
        let mut account = RevmAccount::from(old_info.unwrap_or_default());
        account.info.code_hash = keccak256(HISTORY_STORAGE_CODE.clone());
        account.info.code = Some(Bytecode::new_raw(Bytes::from_static(&HISTORY_STORAGE_CODE)));
        account.info.nonce = 1_u64;
        account.info.balance = U256::ZERO;
        account.mark_touch();
        let mut changes: EvmState = Default::default();
        changes.insert(HISTORY_STORAGE_ADDRESS, account);
        // Same reasoning as `upgrade_system_contract`: the DB-level state hook streams this
        // deployment to the incremental state-root pipeline on `commit`, so the Prague transition
        // block commits a root that includes it.
        self.commit_state(changes);

        info!(
            target: "bsc::executor::prague",
            block_number,
            "Successfully deployed HistoryStorageAddress contract"
        );
        Ok(true)
    }
    /// Protocol and system transaction commits can share a BAL index.
    pub(super) fn commit_state(&mut self, changes: EvmState) {
        if let Some(recorder) = &mut self.bal_recorder {
            recorder.record(&changes);
        }
        self.commit_to_db(changes);
    }

    /// Commits state, preserving lane metadata across read-only calls.
    fn commit_to_db(&mut self, changes: EvmState) {
        self.db_at_parent_state = false;
        if let Some(account) = changes
            .get(&PAYMENT_LANE_CONTRACT)
            .filter(|account| !self.lane_contract_changed && account.is_touched())
        {
            self.lane_contract_changed = account.is_created() ||
                account.is_selfdestructed() ||
                account.changed_storage_slots().next().is_some() ||
                // Upgrades can populate `original_info` with the new code.
                match self.evm.db_mut().basic(PAYMENT_LANE_CONTRACT) {
                    Ok(before) => before.map(|b| b.code_hash) != Some(account.info.code_hash),
                    // An unreadable old account must disable reuse.
                    Err(_) => true,
                };
        }
        self.evm.db_mut().commit(changes);
    }

    pub(super) fn validate_tx_gas_limit(&self, tx_limit: u64) -> Result<(), BlockExecutionError> {
        if let Some(gas) = &self.amsterdam_gas {
            return gas.validate(self.evm.block().gas_limit(), tx_limit, self.execution_gas_cap());
        }
        let available = self.evm.block().gas_limit().saturating_sub(self.gas_used);
        if tx_limit > available {
            return Err(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit: tx_limit,
                block_available_gas: available,
            }
            .into());
        }
        Ok(())
    }

    /// Advances only after pre-execution or an actually committed transaction.
    pub(super) fn advance_bal_index(&mut self) -> Result<(), BlockExecutionError> {
        if let Some(recorder) = &mut self.bal_recorder {
            recorder.advance()?;
        }
        Ok(())
    }

    /// Remaining producer gas after Parlia's system reserve and executed transactions.
    /// Unlike final block validation, this withholds the full reserve, not actual system gas.
    fn producer_shared_gas(&self) -> u64 {
        self.evm
            .block()
            .gas_limit()
            .saturating_sub(self.inner_ctx.system_gas_reserve)
            .saturating_sub(self.gas_used)
    }

    /// Validates total block gas after all system transactions have executed.
    pub(crate) fn verify_payment_lane(&self, gas_used: u64) -> Result<(), BlockExecutionError> {
        if !self.lane.on() {
            return Ok(());
        }

        let lane_result = if let Some(gas) = &self.amsterdam_gas {
            gas.verify_final_lane(self.evm.block().gas_limit(), gas_used, self.lane.quota())
        } else {
            self.lane.verify(gas_used)
        };
        if let Err(err) = lane_result {
            if matches!(self.ctx.mode, BscExecutionMode::Mining | BscExecutionMode::BidSimulation) {
                crate::metrics::LANE_METRICS.produce_declined.increment(1);
            }
            let (payment_gas_used, idle) = self.payment_lane_usage();
            error!(
                target: "bsc::payment_lane",
                mode = ?self.ctx.mode,
                block = self.evm.block().number().to::<u64>(),
                timestamp = self.evm.block().timestamp().to::<u64>(),
                parent = %self.ctx.base.parent_hash,
                gas_limit = self.evm.block().gas_limit(),
                gas_used,
                quota = self.lane.quota(),
                payment_gas_used,
                idle,
                ratio = self.lane.ratio(),
                listed = self.lane.listed_len(),
                receipts = self.receipts.len(),
                system_txs = self.system_txs.len(),
                "payment lane violated"
            );
            return Err(lane_reject(err));
        }

        self.record_imported();
        self.try_inherit_lane_meta();
        Ok(())
    }

    /// Report imported blocks only, so bid simulations cannot overwrite chain gauges.
    fn record_imported(&self) {
        if self.ctx.mode != BscExecutionMode::Import {
            return;
        }
        let (used, idle) = self.payment_lane_usage();
        let metrics = &crate::metrics::LANE_METRICS;
        metrics.quota.set(self.lane.quota() as f64);
        metrics.payment_gas_used.set(used as f64);
        metrics.idle.set(idle as f64);
    }

    fn try_inherit_lane_meta(&self) {
        if self.lane_contract_changed {
            return;
        }
        if let Some(hash) = self.ctx.header_hash {
            self.lane.inherit_to(hash);
        }
    }
}

impl<E, Spec, R> LaneLiveState for BscBlockExecutor<'_, E, Spec, R>
where
    E: Evm<DB: alloy_evm::block::StateDB>,
    Spec: EthChainSpec,
    R: ReceiptBuilder,
{
    fn lane_code_is_empty(&mut self, addr: Address) -> Result<bool, LaneError> {
        let block = self.evm.block().number().to::<u64>();
        match self.evm.db_mut().basic(addr) {
            Ok(None) => Ok(true),
            Ok(Some(acc)) => Ok(acc.code_hash.is_zero() || acc.code_hash == KECCAK_EMPTY),
            // Revm marks missing BAL accesses as non-fatal. They invalidate the supplied
            // consensus witness; genuine database failures remain local faults.
            Err(err) if !err.is_fatal() => Err(LaneError::InvalidAccess(err.to_string())),
            Err(err) => {
                error!(
                    target: "bsc::payment_lane",
                    block,
                    address = %addr,
                    error = %err,
                    "cannot read code for lane classification"
                );
                Err(LaneError::StateUnavailable(err.to_string()))
            }
        }
    }
}

/// Payment-lane admission for producer-selected transactions.
pub trait LaneAdmission {
    /// Largest transaction limit that fits after producer reservations.
    fn pool_gas_available(&self, limits: ProducerGasLimits) -> u64;

    /// Checks the transaction against a producer ceiling after system/pay-bid reservations.
    fn gas_admits_pool_tx(&self, tx_limit: u64, ceiling: ProducerGasLimits) -> bool;

    /// `limits` excludes system and pay-bid gas reservations, before subtracting gas used.
    /// State-read errors must abort the build, not skip the transaction.
    fn lane_admits_pool_tx(
        &mut self,
        tx: &Recovered<TransactionSigned>,
        limits: ProducerGasLimits,
    ) -> Result<bool, BlockExecutionError>;
}

impl<E, Spec, R> BscBlockExecutor<'_, E, Spec, R>
where
    E: Evm<DB: alloy_evm::block::StateDB>,
    Spec: EthChainSpec,
    R: ReceiptBuilder,
{
    /// Payment usage and idle quota for gauges and diagnostics.
    pub(super) fn payment_lane_usage(&self) -> (u64, u64) {
        match &self.amsterdam_gas {
            Some(gas) => gas.payment_lane_usage(self.lane.quota()),
            None => (self.lane.used(), self.lane.idle_lane()),
        }
    }

    fn execution_gas_cap(&self) -> u64 {
        self.evm
            .cfg_env()
            .tx_gas_limit_cap
            .unwrap_or(reth_primitives_traits::constants::MAX_TX_GAS_LIMIT_OSAKA)
    }

    fn lane_admits(&self, tx: &TransactionSigned, lane_type: LaneType, shared: u64) -> bool {
        let admitted = if let Some(gas) = &self.amsterdam_gas {
            gas.admits(
                shared.saturating_add(gas.used()),
                self.lane.quota(),
                lane_type,
                tx.gas_limit(),
                self.execution_gas_cap(),
            )
        } else {
            self.lane.admits(shared, lane_type, tx.gas_limit())
        };
        if !admitted {
            self.record_lane_yield(tx, lane_type, shared);
        }
        admitted
    }

    fn record_lane_yield(&self, tx: &TransactionSigned, lane_type: LaneType, shared: u64) {
        crate::metrics::LANE_METRICS.general_lane_yielded.increment(1);
        let (payment_gas_used, idle) = self.payment_lane_usage();
        debug!(
            target: "bsc::payment_lane",
            block = self.evm.block().number().to::<u64>(),
            tx = %tx.hash(),
            ?lane_type,
            tx_gas_limit = tx.gas_limit(),
            shared,
            quota = self.lane.quota(),
            payment_gas_used,
            idle,
            "yielding the idle payment lane"
        );
    }
}

impl<E, Spec, R> LaneAdmission for BscBlockExecutor<'_, E, Spec, R>
where
    E: Evm<DB: alloy_evm::block::StateDB>,
    Spec: EthChainSpec,
    R: ReceiptBuilder,
{
    fn pool_gas_available(&self, limits: ProducerGasLimits) -> u64 {
        if let Some(gas) = &self.amsterdam_gas {
            gas.available(limits, self.execution_gas_cap())
        } else {
            limits.execution.saturating_sub(self.gas_used)
        }
    }

    fn gas_admits_pool_tx(&self, tx_limit: u64, ceiling: ProducerGasLimits) -> bool {
        if let Some(gas) = &self.amsterdam_gas {
            gas.validate_limits(ceiling, tx_limit, self.execution_gas_cap()).is_ok()
        } else {
            tx_limit <= ceiling.execution.saturating_sub(self.gas_used)
        }
    }

    fn lane_admits_pool_tx(
        &mut self,
        tx: &Recovered<TransactionSigned>,
        limits: ProducerGasLimits,
    ) -> Result<bool, BlockExecutionError> {
        let signed = tx.inner();
        let is_system = is_system_transaction(signed, tx.signer(), self.evm.block().beneficiary());
        let lane_type = self.lane.clone().classify(self, is_system, signed).map_err(lane_reject)?;
        Ok(if let Some(gas) = &self.amsterdam_gas {
            let admitted = gas.admits_limits(
                limits,
                self.lane.quota(),
                lane_type,
                signed.gas_limit(),
                self.execution_gas_cap(),
            );
            if !admitted {
                self.record_lane_yield(signed, lane_type, self.pool_gas_available(limits));
            }
            admitted
        } else {
            self.lane_admits(signed, lane_type, limits.execution.saturating_sub(self.gas_used))
        })
    }
}

impl<'a, E, Spec, R> BlockExecutor for BscBlockExecutor<'a, E, Spec, R>
where
    E: Evm<
        DB: alloy_evm::block::StateDB,
        Tx: FromRecoveredTx<R::Transaction>
                + FromRecoveredTx<TransactionSigned>
                + FromTxWithEncoded<TransactionSigned>,
        BlockEnv = crate::evm::block_env::BscBlockEnv,
    >,
    Spec: EthereumHardforks + BscHardforks + EthChainSpec + Hardforks + 'static,
    R: ReceiptBuilder<Transaction = TransactionSigned, Receipt: TxReceipt>,
    <R as ReceiptBuilder>::Transaction: Unpin + From<TransactionSigned>,
    <E as alloy_evm::Evm>::Tx: FromTxWithEncoded<<R as ReceiptBuilder>::Transaction>,
    BscTxEnv: IntoTxEnv<<E as alloy_evm::Evm>::Tx>,
    R::Transaction: Into<TransactionSigned>,
{
    type Transaction = TransactionSigned;
    type Receipt = R::Receipt;
    type Evm = E;
    type Result = BscTxResult<E::HaltReason>;

    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        if let Some(recorder) = &self.bal_recorder {
            recorder.disable_native_builder(&mut self.evm);
        }
        let block_env = self.evm.block().clone();
        trace!(
            target: "bsc::executor",
            block_id = %block_env.number(),
            mode = ?self.ctx.mode,
            "Start to apply_pre_execution_changes"
        );

        // Update current block height and header height metrics
        let block_number = block_env.number().to::<u64>();
        self.consensus_metrics.current_block_height.set(block_number as f64);

        // pre check and prepare some intermediate data for commit parlia snapshot in finish
        // function.
        if self.ctx.mode == BscExecutionMode::Import {
            self.check_new_block(&block_env)
                .map_err(crate::node::evm::error::mark_pre_execution_error)?;
        } else {
            self.prepare_new_block(&block_env)?;
        }

        let parent_timestamp = self
            .inner_ctx
            .parent_header
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing parent header in execution context"))?
            .timestamp;
        self.try_update_build_in_system_contract(
            self.evm.block().number().to::<u64>(),
            self.evm.block().timestamp().to::<u64>(),
            parent_timestamp,
            true,
        )?;

        // Apply historical block hashes if Prague is active
        if self.spec.is_prague_active_at_block_and_timestamp(
            self.evm.block().number().to::<u64>(),
            self.evm.block().timestamp().to::<u64>(),
        ) {
            trace!(
                target: "bsc::executor::prague",
                block_number = self.evm.block().number().to::<u64>(),
                parent_hash = ?self.ctx.base.parent_hash,
                "Calling apply_blockhashes_contract_call (Prague active)"
            );
            // Route the commit through the recorder so the protocol call is attributed to
            // index zero. Genesis never executes the history-storage call.
            if !self.evm.block().number().is_zero() &&
                EthereumHardforks::is_prague_active_at_timestamp(
                    &self.spec,
                    self.evm.block().timestamp().saturating_to(),
                )
            {
                let result = self
                    .evm
                    .transact_system_call(
                        alloy_eips::eip4788::SYSTEM_ADDRESS,
                        HISTORY_STORAGE_ADDRESS,
                        self.ctx.base.parent_hash.0.into(),
                    )
                    .map_err(|err| BlockValidationError::BlockHashContractCall {
                        message: err.to_string(),
                    })?;
                self.commit_state(result.state);
            }
        }

        self.advance_bal_index()
    }

    fn execute_transaction_without_commit(
        &mut self,
        tx: impl ExecutableTx<Self>,
    ) -> Result<BscTxResult<E::HaltReason>, BlockExecutionError> {
        let started = self.execution_diagnostics.start();
        let result = (|| {
            use alloy_evm::RecoveredTx as _;

            let (tx_env, recovered) = tx.into_parts();
            let signer = *recovered.signer();
            let tx_signed: TransactionSigned = recovered.tx().clone();
            let tx_type = tx_signed.tx_type();

            // Detect system transactions: skip EVM execution, accumulate for later.
            let is_system =
                is_system_transaction(&tx_signed, signer, self.evm.block().beneficiary());

            let lane_type =
                self.lane.clone().classify(self, is_system, &tx_signed).map_err(lane_reject)?;

            if is_system {
                if self.ctx.bal_worker.is_none() {
                    self.system_txs.push(tx_signed.clone());
                }
                let dummy = ResultAndState {
                    result: ExecutionResult::Success {
                        reason: SuccessReason::Stop,
                        gas: ResultGas::default(),
                        logs: vec![],
                        output: Output::Call(Bytes::new()),
                    },
                    state: Default::default(),
                };
                return Ok(BscTxResult {
                    inner: dummy,
                    blob_gas_used: 0,
                    tx_type,
                    tx: tx_signed,
                    is_system: true,
                    lane_type,
                });
            }

            // From Cancun, system transactions must be at the end of the block.
            if self.ctx.mode == BscExecutionMode::Import &&
                !self.system_txs.is_empty() &&
                BscHardforks::is_cancun_active_at_timestamp(
                    &self.spec,
                    self.evm.block().number().to::<u64>(),
                    self.evm.block().timestamp().to::<u64>(),
                )
            {
                return Err(BscBlockExecutionError::Validation(
                    BscBlockValidationError::UnexpectedNormalTx,
                )
                .into());
            }

            // Nano consensus rule: a blacklisted sender or recipient makes the block invalid.
            if self.spec.is_nano_active_at_block(self.evm.block().number().to::<u64>()) &&
                blacklist::check_tx_basic_blacklist(signer, tx_signed.to())
            {
                return Err(BlockValidationError::InvalidTx {
                    hash: tx_signed.trie_hash(),
                    error: Box::new(BlacklistedAddressError()),
                }
                .into());
            }

            // The Hertz patches replay historical state fixes, so they only apply to a block that
            // already exists.
            if self.ctx.mode == BscExecutionMode::Import {
                self.hertz_patch_manager.patch_before_tx(&tx_signed, self.evm.db_mut())?;
            }

            self.validate_tx_gas_limit(tx_signed.gas_limit())?;

            let tx_hash = tx_signed.trie_hash();
            let block_number = self.evm.block().number().to::<u64>();
            let timestamp = self.evm.block().timestamp().to::<u64>();
            let spec =
                revm_spec_by_timestamp_and_block_number(self.spec.clone(), timestamp, block_number);
            let (to, selector, input_len) = {
                let to = tx_signed.to();
                let input = tx_signed.input();
                let selector = if input.len() >= 4 { Some(hex::encode(&input[..4])) } else { None };
                (to, selector, input.len())
            };

            // Greedy merge checks admission before execution. Mining checks it here and returns
            // InvalidTx so the pool loop skips this sender instead of aborting the build.
            if self.ctx.mode == BscExecutionMode::Mining &&
                self.lane.on() &&
                !self.lane_admits(&tx_signed, lane_type, self.producer_shared_gas())
            {
                return Err(BlockValidationError::InvalidTx {
                    hash: tx_hash,
                    error: Box::new(InvalidTransaction::CallerGasLimitMoreThanBlock),
                }
                .into());
            }

            precompiles::push_precompile_trace_context(
                precompiles::PrecompileTraceContext::from_parts(
                    block_number,
                    spec,
                    false,
                    Some(tx_hash),
                    to,
                    selector,
                    input_len,
                ),
            );
            struct PrecompileTracePopGuard;
            impl Drop for PrecompileTracePopGuard {
                fn drop(&mut self) {
                    precompiles::pop_precompile_trace_context();
                }
            }
            let _precompile_trace_pop_guard = PrecompileTracePopGuard;

            let blob_gas_used =
                if BscHardforks::is_cancun_active_at_timestamp(&self.spec, block_number, timestamp)
                {
                    tx_signed.blob_gas_used().unwrap_or_default()
                } else {
                    0
                };

            let started = self.execution_diagnostics.start();
            let result = self.evm.transact(tx_env);
            self.execution_diagnostics.record(1, started);
            let inner = result.map_err(|err| BlockExecutionError::evm(err, tx_hash))?;

            Ok(BscTxResult {
                inner,
                blob_gas_used,
                tx_type,
                tx: tx_signed,
                is_system: false,
                lane_type,
            })
        })();
        self.execution_diagnostics.record(0, started);
        result
    }

    fn commit_transaction(&mut self, output: BscTxResult<E::HaltReason>) -> GasOutput {
        if output.is_system {
            return GasOutput::new(0);
        }

        let started = self.execution_diagnostics.start();
        let ResultAndState { result, state } = output.inner;

        // NOTE(reth-v2.4.1): previously streamed post-tx state (excluding SYSTEM_ADDRESS) to the
        // state-root task via `system_caller.on_state(..)`. v2.4.1 installs the state hook at the
        // DB level and streams automatically on `commit`, so the manual call is removed; the final
        // state root is computed over the full committed state regardless. Re-introduce the
        // SYSTEM_ADDRESS exclusion via the DB hook if it turns out to be required for BSC.

        let gas_used = result.tx_gas_used();
        let state_gas_used = result.gas().block_state_gas_used();
        if let Some(gas) = &mut self.amsterdam_gas {
            if let Err(err) = gas.record(
                result.gas().block_regular_gas_used(),
                result.gas().block_state_gas_used(),
                output.lane_type,
            ) {
                self.deferred_error = Some(err);
            }
            self.gas_used = gas.used();
        } else {
            self.gas_used += gas_used;
            self.lane.record_used(output.lane_type, gas_used);
        }
        let cumulative_receipt_gas =
            self.receipts.last().map_or(0, |r| r.cumulative_gas_used()) + gas_used;
        self.blob_gas_used = self.blob_gas_used.saturating_add(output.blob_gas_used);

        self.receipts.push(self.receipt_builder.build_receipt(ReceiptBuilderCtx {
            tx_type: output.tx_type,
            evm: &self.evm,
            result,
            state: &state,
            cumulative_gas_used: cumulative_receipt_gas,
        }));

        if let Some(recorder) = &mut self.bal_recorder {
            recorder.record_user_transaction(&state);
        }
        self.commit_to_db(state);

        // commit_transaction cannot return errors in the new API, so defer any error to finish().
        if self.ctx.mode == BscExecutionMode::Import {
            if let Err(e) = self.hertz_patch_manager.patch_after_tx(&output.tx, self.evm.db_mut()) {
                self.deferred_error = Some(e);
            }
        }

        self.execution_diagnostics.record(2, started);
        if let Err(err) = self.advance_bal_index() {
            self.deferred_error = Some(err);
        }

        GasOutput::with_state_gas(gas_used, state_gas_used)
    }

    fn finish(
        mut self,
    ) -> Result<(Self::Evm, BlockExecutionResult<R::Receipt>), BlockExecutionError> {
        if let Some(err) = self.deferred_error.take() {
            return Err(err);
        }
        let block_env = self.evm.block().clone();
        debug!(
            target: "bsc::executor",
            block_id = %block_env.number(),
            mode = ?self.ctx.mode,
            "Start to finish"
        );

        let parent_timestamp = self
            .inner_ctx
            .parent_header
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing parent header in execution context"))?
            .timestamp;
        self.try_update_build_in_system_contract(
            self.evm.block().number().to::<u64>(),
            self.evm.block().timestamp().to::<u64>(),
            parent_timestamp,
            false,
        )?;

        // Both contract-initialization steps below issue Parlia system transactions via
        // `transact_system_tx`, so they require either a block to consume them from (import)
        // or a validator key to sign them with (mining). A simulation has neither, and its
        // caller asked a hypothetical rather than for a sealed block — so skip them, along
        // with the finalization below.
        if self.ctx.mode != BscExecutionMode::Simulation {
            // Initialize Feynman contracts on transition block
            if self.spec.is_feynman_transition_at_timestamp(
                self.evm.block().number().to::<u64>(),
                self.evm.block().timestamp().to::<u64>(),
                parent_timestamp,
            ) {
                info!(
                    target: "bsc::executor::feynman",
                    block_number = self.evm.block().number().to::<u64>(),
                    "Initializing Feynman contracts"
                );
                self.initialize_feynman_contracts(self.evm.block().beneficiary())?;
            }

            // Deploy genesis contracts on Block 1
            if self.evm.block().number() == uint!(1U256) {
                info!(
                    target: "bsc::executor::genesis",
                    "Deploying genesis contracts on Block 1"
                );
                self.deploy_genesis_contracts(self.evm.block().beneficiary())?;
            }
        }

        // Validate the complete bid before finalization consumes the system gas reservation.
        if self.ctx.mode == BscExecutionMode::BidSimulation {
            if let Some(gas) = &self.amsterdam_gas {
                gas.verify_lane(
                    self.producer_shared_gas().saturating_add(gas.used()),
                    self.lane.quota(),
                )
                .map_err(lane_reject)?;
            } else {
                self.lane.verify_packed_bid(self.producer_shared_gas()).map_err(lane_reject)?;
            }
        }

        match self.ctx.mode {
            // Finalize system transactions, then apply the importer's lane rule.
            BscExecutionMode::Mining | BscExecutionMode::BidSimulation => {
                self.finalize_new_block(&self.evm.block().clone())?;
                self.verify_payment_lane(self.gas_used)?;
            }
            // Validate the received system transactions and total lane budget.
            BscExecutionMode::Import => self.post_check_new_block(&self.evm.block().clone())?,
            // Neither: return the executed block as-is, matching BSC geth's simulation path.
            BscExecutionMode::Simulation => {
                trace!(
                    target: "bsc::executor",
                    block_id = %block_env.number(),
                    "Skipping Parlia finalization for simulated block"
                );
            }
        }

        // Update receipt height metric
        let block_number = self.evm.block().number().to::<u64>();
        self.blockchain_metrics.current_receipt_height.set(block_number as f64);

        // Update block execution metrics
        self.executor_metrics.executed_blocks_total.increment(1);

        // Update block insert metrics
        // Calculate total transaction size in bytes (simplified estimation)
        // Each receipt contributes approximately:
        // - Base tx overhead: ~100 bytes
        // - Per log: ~100 bytes (address + topics + data average)
        let tx_size_bytes: usize = self
            .receipts
            .iter()
            .map(|r| {
                let logs_count = r.logs().len();
                100 + logs_count * 100 // Base + logs estimation
            })
            .sum();
        self.blockchain_metrics.block_tx_size_bytes.set(tx_size_bytes as f64);

        // Record the block timestamp interval, including BSC's sub-second component.
        if let Some(parent_header) = &self.inner_ctx.parent_header {
            let current_timestamp_ms = self.evm.block().milli_timestamp();
            let parent_timestamp_ms = calculate_millisecond_timestamp(parent_header);
            let time_diff_ms = current_timestamp_ms as i128 - parent_timestamp_ms as i128;
            self.blockchain_metrics
                .block_receive_time_diff_seconds
                .set(time_diff_ms as f64 / 1000.0);
        }

        // Note: For gas-related metrics, use reth's ExecutorMetrics:
        // - sync.execution.gas_used_histogram
        // - sync.execution.gas_per_second (can be converted to MGas/s)
        // - sync.execution.execution_duration

        if let Some(recorder) = self.bal_recorder.take() {
            recorder.finish(&mut self.evm);
        }

        Ok((
            self.evm,
            BlockExecutionResult {
                receipts: self.receipts,
                requests: Requests::default(),
                gas_used: self.gas_used,
                blob_gas_used: self.blob_gas_used,
            },
        ))
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        &mut self.evm
    }

    fn evm(&self) -> &Self::Evm {
        &self.evm
    }

    fn receipts(&self) -> &[Self::Receipt] {
        &self.receipts
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        chainspec::parser::parse_genesis_json,
        node::{
            evm::{config::BscEvmConfig, error::BscBlockValidationError},
            primitives::BscBlock,
        },
        system_contracts::VALIDATOR_CONTRACT,
    };
    use alloy_consensus::{Header, TxLegacy};
    use alloy_evm::block::{BlockExecutionError, BlockExecutor, BlockValidationError};
    use alloy_primitives::{address, Address, Signature, TxKind};
    use reth_ethereum_primitives::{Transaction, TransactionSigned};
    use reth_evm::ConfigureEvm;
    use reth_primitives_traits::{Recovered, SealedBlock};
    use revm::database::{InMemoryDB, State};

    const NANO_BLOCK: u64 = 100;
    const CANCUN_TIME: u64 = 1_000;
    const BLACKLISTED: Address = address!("0x489A8756C18C0b8B24EC2a2b9FF3D4d447F79BEc");
    const NORMAL: Address = address!("0x1000000000000000000000000000000000000001");
    const VALIDATOR: Address = address!("0x2000000000000000000000000000000000000002");
    const SYSTEM_TX: (Address, Address) = (VALIDATOR, VALIDATOR_CONTRACT);
    const NORMAL_TX: (Address, Address) = (NORMAL, NORMAL);

    #[test]
    fn producer_system_gas_reserve_uses_parent_snapshot() {
        use crate::{
            chainspec::{bsc::bsc_mainnet, BscChainSpec},
            consensus::parlia::{Snapshot, SnapshotProvider},
            node::evm::config::BscExecutionMode,
        };
        use alloy_primitives::B256;
        use std::sync::Arc;

        struct ParentSnapshot;
        impl SnapshotProvider for ParentSnapshot {
            fn snapshot_by_hash(&self, hash: &B256) -> Option<Snapshot> {
                Some(Snapshot::new(vec![VALIDATOR], 39_999_999, *hash, 200, None))
            }

            fn insert(&self, _: Snapshot) {}
        }

        let config = BscEvmConfig::bsc(Arc::new(BscChainSpec::from(bsc_mainnet())));
        let parent = Header { number: 39_999_999, timestamp: 1_713_484_800, ..Default::default() };
        for (beneficiary, available) in [(VALIDATOR, 99_000_000), (NORMAL, 94_000_000)] {
            // The candidate header has no final difficulty yet.
            let block = SealedBlock::seal_slow(BscBlock {
                header: Header {
                    parent_hash: parent.hash_slow(),
                    number: parent.number + 1,
                    timestamp: parent.timestamp + 1,
                    gas_limit: 100_000_000,
                    beneficiary,
                    ..Default::default()
                },
                body: Default::default(),
            });
            let mut db = State::builder().with_database(InMemoryDB::default()).build();
            let mut executor = config.executor_for_block(&mut db, &block).unwrap();
            executor.ctx.mode = BscExecutionMode::Mining;
            executor.inner_ctx.parent_header = Some(parent.clone());
            executor.snapshot_provider = Some(Arc::new(ParentSnapshot));
            executor.apply_pre_execution_changes().unwrap();
            assert_eq!(executor.producer_shared_gas(), available);
            executor.gas_used = 21_000;
            assert_eq!(executor.producer_shared_gas(), available - 21_000);
        }
    }

    #[test]
    fn miner_observation_preserves_execution_gas_state_and_validation_error() {
        use crate::node::miner::state_read_diagnostics::ExecutionObservation;
        use metrics_exporter_prometheus::PrometheusBuilder;
        use revm::Database;

        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let run = |enabled: bool| {
            let spec = parse_genesis_json(
                r#"{
                "config": {"chainId": 714, "ramanujanBlock": 0},
                "difficulty": "0x1", "gasLimit": "0x2625a00", "alloc": {}
            }"#,
            )
            .unwrap();
            let block = SealedBlock::seal_slow(BscBlock {
                header: Header { number: 1, gas_limit: 40_000_000, ..Default::default() },
                body: Default::default(),
            });
            let config = BscEvmConfig::bsc(spec);
            let mut db = State::builder().with_database(InMemoryDB::default()).build();
            let mut executor = config.executor_for_block(&mut db, &block).unwrap();
            executor.execution_diagnostics =
                ExecutionObservation::new(enabled.then_some(("regular", "inturn")));
            let tx = TransactionSigned::new_unhashed(
                Transaction::Legacy(TxLegacy {
                    to: TxKind::Call(NORMAL),
                    gas_limit: 21_000,
                    ..Default::default()
                }),
                Signature::test_signature(),
            );
            let tx = Recovered::new_unchecked(tx, NORMAL);
            let output = executor.execute_transaction_without_commit(tx.clone()).unwrap();
            let gas = executor.commit_transaction(output).tx_gas_used();
            let error = executor
                .execute_transaction_without_commit(tx)
                .err()
                .expect("reused nonce must fail")
                .to_string();
            let receipts = executor.receipts.clone();
            drop(executor);
            let account = db.basic(NORMAL).unwrap();
            (gas, error, receipts, account)
        };
        metrics::with_local_recorder(&recorder, || {
            let baseline = run(false);
            assert!(!handle.render().contains("bsc_build_diagnostics_transaction_stage"));
            let observed = run(true);
            assert_eq!(baseline, observed);
            assert_eq!(observed.0, 21_000);
            assert_eq!(observed.3.unwrap().nonce, 1);
        });
        let rendered = handle.render();
        for (stage, count) in [("executor_prepare", 2), ("evm_transact", 2), ("receipt_commit", 1)]
        {
            assert!(
                rendered.lines().any(|l| l
                    .starts_with("bsc_build_diagnostics_transaction_stage_calls_total") &&
                    l.contains(stage) &&
                    l.ends_with(&format!(" {count}"))),
                "{rendered}"
            );
        }
    }

    #[test]
    fn block_interval_metric_preserves_milliseconds() {
        use crate::{
            consensus::parlia::util::set_millisecond_part_of_timestamp,
            metrics::BscBlockchainMetrics, node::evm::config::BscExecutionMode,
        };
        use metrics_exporter_prometheus::PrometheusBuilder;

        let spec = parse_genesis_json(
            r#"{
                "config": {"chainId": 714, "ramanujanBlock": 0},
                "difficulty": "0x1", "gasLimit": "0x2625a00", "alloc": {}
            }"#,
        )
        .expect("genesis should parse");
        let evm_config = BscEvmConfig::bsc(spec);

        for (parent_ms, current_ms, expected_seconds) in [
            (1_000_100, 1_000_550, 0.45), // Both blocks within the same second.
            (1_000_800, 1_001_250, 0.45), // Cross a second boundary.
            (1_000_500, 1_001_250, 0.75),
            (1_000_750, 1_002_250, 1.5),
            (1_000_000, 1_003_000, 3.0), // Legacy whole-second timestamps.
        ] {
            let mut parent = Header {
                number: 100,
                timestamp: parent_ms / 1000,
                gas_limit: 40_000_000,
                ..Default::default()
            };
            set_millisecond_part_of_timestamp(parent_ms, &mut parent);
            let mut header = Header {
                number: parent.number + 1,
                timestamp: current_ms / 1000,
                gas_limit: parent.gas_limit,
                ..Default::default()
            };
            set_millisecond_part_of_timestamp(current_ms, &mut header);
            let block = SealedBlock::seal_slow(BscBlock { header, body: Default::default() });
            let mut db = State::builder().with_database(InMemoryDB::default()).build();
            let mut executor = evm_config.executor_for_block(&mut db, &block).unwrap();
            executor.inner_ctx.parent_header = Some(parent);
            // Exercise finish's metric emission without requiring Parlia system transactions.
            executor.ctx.mode = BscExecutionMode::Simulation;
            let recorder = PrometheusBuilder::new().build_recorder();
            executor.blockchain_metrics = metrics::with_local_recorder(&recorder, || {
                BscBlockchainMetrics::new_with_labels(&[] as &[(&str, &str)])
            });
            executor.finish().expect("empty block should finish");

            let output = recorder.handle().render();
            let value = output
                .lines()
                .find_map(|line| {
                    line.strip_prefix("bsc_blockchain_block_receive_time_diff_seconds ")
                })
                .expect("block interval gauge should be exported")
                .parse::<f64>()
                .unwrap();
            assert_eq!(value, expected_seconds, "parent={parent_ms}ms, block={current_ms}ms");
        }
    }

    /// Imports `txs`, zero-gas-price calls given as `(from, to)`, into a block mined by
    /// `VALIDATOR`, so a call from it to a system contract is a system transaction.
    fn import(
        number: u64,
        timestamp: u64,
        txs: &[(Address, Address)],
    ) -> Result<(), BlockExecutionError> {
        let spec = parse_genesis_json(&format!(
            r#"{{
                "config": {{
                    "chainId": 714, "ramanujanBlock": 0, "nielsBlock": 0, "nanoBlock": {NANO_BLOCK},
                    "berlinBlock": 0, "londonBlock": 0, "shanghaiTime": 0, "keplerTime": 0,
                    "cancunTime": {CANCUN_TIME}
                }},
                "difficulty": "0x1", "gasLimit": "0x2625a00", "alloc": {{}}
            }}"#
        ))
        .expect("genesis should parse");
        let block = SealedBlock::seal_slow(BscBlock {
            header: Header {
                number,
                timestamp,
                beneficiary: VALIDATOR,
                gas_limit: 40_000_000,
                blob_gas_used: Some(0),
                excess_blob_gas: Some(0),
                ..Default::default()
            },
            body: Default::default(),
        });
        let evm_config = BscEvmConfig::bsc(spec);
        let mut db = State::builder().with_database(InMemoryDB::default()).build();
        let mut executor = evm_config.executor_for_block(&mut db, &block).unwrap();
        for &(from, to) in txs {
            let tx = TransactionSigned::new_unhashed(
                Transaction::Legacy(TxLegacy {
                    to: TxKind::Call(to),
                    gas_limit: 21_000,
                    ..Default::default()
                }),
                Signature::test_signature(),
            );
            executor.execute_transaction_without_commit(Recovered::new_unchecked(tx, from))?;
        }
        Ok(())
    }

    #[test]
    fn blacklisted_sender_or_recipient_is_rejected_from_nano() {
        for tx in [(BLACKLISTED, NORMAL), (NORMAL, BLACKLISTED)] {
            assert!(matches!(
                import(NANO_BLOCK, 0, &[tx]),
                Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx { .. }))
            ));
            import(NANO_BLOCK - 1, 0, &[tx]).expect("blacklist is not enforced before Nano");
        }
        import(NANO_BLOCK, 0, &[NORMAL_TX]).expect("clean tx executes");
    }

    #[test]
    fn normal_tx_after_system_tx_is_rejected_from_cancun() {
        let expected = BscBlockValidationError::UnexpectedNormalTx.to_string();
        assert!(matches!(
            import(NANO_BLOCK, CANCUN_TIME, &[SYSTEM_TX, NORMAL_TX]),
            Err(BlockExecutionError::Validation(BlockValidationError::DepositRequestDecode(msg)))
                if msg.ends_with(&expected)
        ));
        import(NANO_BLOCK, CANCUN_TIME - 1, &[SYSTEM_TX, NORMAL_TX])
            .expect("order is not enforced before Cancun");
        import(NANO_BLOCK, CANCUN_TIME, &[NORMAL_TX, SYSTEM_TX])
            .expect("system txs at the end are allowed");
    }
}

#[cfg(test)]
mod original_info_ordering_tests {
    use super::*;
    use revm::state::AccountInfo;

    /// `impl From<AccountInfo> for Account` snapshots whatever it is handed into
    /// `original_info`, and reth's `evm_state_to_hashed_post_state` decides whether an account
    /// changed with `info != original_info()`. So a hand-built account must be constructed
    /// from the PRE-state info and mutated afterwards; building it from already-mutated info
    /// makes the two equal and the change is silently dropped from the state-root task's
    /// delta while `db.commit` still applies it, producing a wrong sealed state root.
    ///
    /// Guards the ordering in `upgrade_system_contract` and
    /// `apply_history_storage_account`.
    #[test]
    fn mutating_after_conversion_keeps_original_info_distinct() {
        let old = AccountInfo { nonce: 7, balance: U256::from(1_000u64), ..Default::default() };

        // Correct ordering: construct from the pre-state, then mutate.
        let mut account = RevmAccount::from(old.clone());
        account.info.code_hash = keccak256([0xaa_u8, 0xbb]);
        account.mark_touch();

        assert_ne!(
            account.info,
            account.original_info(),
            "account built from pre-state info must read as changed"
        );
        assert_eq!(account.original_info(), old, "original_info must hold the pre-state value");
    }

    /// The inverse: the ordering this fix removed. Kept so the failure mode stays visible --
    /// if this ever stops holding, revm changed its semantics and the guard above can be
    /// revisited.
    #[test]
    fn mutating_before_conversion_hides_the_change() {
        let info = AccountInfo {
            nonce: 7,
            balance: U256::from(1_000u64),
            code_hash: keccak256([0xaa_u8, 0xbb]),
            ..Default::default()
        };

        let mut account = RevmAccount::from(info);
        account.mark_touch();

        assert_eq!(
            account.info,
            account.original_info(),
            "mutating before conversion makes the change invisible to the state-root task"
        );
    }
}
