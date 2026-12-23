use super::startup_diagnostics::StartupTiming;
use crate::{
    chainspec::BscChainSpec,
    consensus::parlia::{
        provider::SnapshotProvider, util::calculate_millisecond_timestamp, Parlia,
    },
    hardforks::BscHardforks,
    metrics::BscConsensusMetrics,
    node::{
        engine::BscBuiltPayload,
        evm::config::BscEvmConfig,
        miner::{
            bid_simulator::{Bid, BidSimulator},
            config::MiningConfig,
            payload::{BscBuildArguments, BscPayloadBuilder, BscPayloadJob, BscPayloadJobHandle},
            signer::init_global_signer_from_k256,
            util::prepare_new_attributes,
        },
        network::{block_import::service::IncomingLocalBlock, BscNewBlock},
    },
    shared::{
        get_local_block_import_sender, BidRequest, BidSenders, BID_QUEUE_CAPACITY, BID_SENDERS,
    },
};
use alloy_consensus::BlockHeader;
use alloy_primitives::{Address, Sealable, U128};
use k256::ecdsa::SigningKey;
use reth::{
    consensus::HeaderValidator,
    transaction_pool::{PoolTransaction, TransactionPool},
};
use reth_basic_payload_builder::{PayloadConfig, PrecachedState};
use reth_chainspec::{EthChainSpec, ForkCondition, Hardforks};
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_ethereum_primitives::TransactionSigned;
use reth_network::message::NewBlockMessage;
use reth_payload_primitives::BuiltPayload;
use reth_primitives_traits::{BlockBody, SealedHeader};
use reth_provider::{
    BlockNumReader, CanonStateNotification, CanonStateSubscriptions, HeaderProvider,
};
use reth_tasks::{ManualCancel, TaskExecutor};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinSet};
use tokio_stream::StreamExt;
use tracing::{debug, error, info, trace, warn};

#[derive(Clone, Debug)]
pub struct MiningContext {
    /// Present only for an early build awaiting independent parent import.
    pub(crate) pending_parent: Option<Arc<super::pending_parent::PendingParent>>,
    pub header: Option<alloy_consensus::Header>, // tmp header for payload building.
    pub parent_header: reth_primitives_traits::SealedHeader,
    pub parent_snapshot: Arc<crate::consensus::parlia::snapshot::Snapshot>,
    pub is_inturn: bool,
    pub cached_reads: Option<reth_revm::cached::CachedReads>,
    /// Block timestamp in milliseconds, computed via `block_time_for_ramanujan_fork`.
    pub block_timestamp_ms: u64,
    /// End timestamp of the mining job (UNIX epoch ms), computed via `delay_for_ramanujan_fork`.
    pub end_mining_timestamp_ms: u128,
    /// Per-job startup observation; absent for bid simulation and synthetic test contexts.
    pub(crate) startup_timing: Option<StartupTiming>,
}

#[derive(Clone)]
pub struct SubmitContext {
    pub mining_ctx: MiningContext,
    pub payload: BscBuiltPayload,
    pub cancel: ManualCancel,
}

/// NewWorkWorker responsible for listening to canonical state changes and triggering mining.
pub struct NewWorkWorker<Provider> {
    validator_address: Address,
    provider: Provider,
    snapshot_provider: Arc<dyn SnapshotProvider + Send + Sync>,
    mining_queue_tx: mpsc::UnboundedSender<MiningContext>,
    consensus: Arc<Parlia<BscChainSpec>>,
    pre_cached: Option<PrecachedState>,
    /// Hash of the tip block for which mining was last triggered, used to suppress
    /// periodic-tick retries when no new canonical head has arrived.
    last_triggered_tip: Option<alloy_primitives::B256>,
}

/// Skip mining when isolated (no peers or network handle not yet installed) to avoid
/// producing a small fork-chain that peers do not know about after reconnect.
fn is_network_ready_to_mine(tip_number: u64) -> bool {
    let Some(network) = crate::shared::get_network_handle() else {
        debug!(
            target: "bsc::miner",
            tip_number,
            "Skip mining due to network handle not yet available"
        );
        return false;
    };

    use reth_network::PeersInfo;
    if network.num_connected_peers() == 0 {
        debug!(
            target: "bsc::miner",
            tip_number,
            "Skip mining due to no peers connected"
        );
        return false;
    }

    true
}

impl<Provider> NewWorkWorker<Provider>
where
    Provider: HeaderProvider<Header = alloy_consensus::Header>
        + BlockNumReader
        + reth_provider::StateProviderFactory
        + reth_provider::NodePrimitivesProvider
        + CanonStateSubscriptions<
            Primitives = <Provider as reth_provider::NodePrimitivesProvider>::Primitives,
        > + Clone
        + Send
        + Sync
        + 'static,
{
    pub fn new(
        validator_address: Address,
        provider: Provider,
        snapshot_provider: Arc<dyn SnapshotProvider + Send + Sync>,
        mining_queue_tx: mpsc::UnboundedSender<MiningContext>,
        consensus: Arc<Parlia<BscChainSpec>>,
    ) -> Self {
        Self {
            validator_address,
            provider,
            snapshot_provider,
            mining_queue_tx,
            consensus,
            pre_cached: None,
            last_triggered_tip: None,
        }
    }

    pub async fn run(mut self) {
        info!("Succeed to spawn new work worker, address: {}", self.validator_address);

        let mut notifications = self.provider.canonical_state_stream();
        let mut early_parents = super::pending_parent::subscribe();
        let mut last_early_base = None;
        let mut watched_parent: Option<(
            Arc<super::pending_parent::PendingParent>,
            std::time::Instant,
        )> = None;
        let mut early_status_tick = tokio::time::interval(Duration::from_millis(50));
        early_status_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        debug!(target: "bsc::miner", "Subscribed to canonical_state_stream");

        // Don't block the canonical notifications loop on potentially slow startup checks (DB
        // reads / snapshot locks). If this blocks, we can miss the first few canonical commits and
        // never emit the per-commit "Try new work" log.
        let startup_tip = self.get_tip_header_at_startup();
        if let Some(ref tip_header) = startup_tip {
            debug!("Try new work at startup, tip_block={}", tip_header.number());
            let validator_address = self.validator_address;
            let provider = self.provider.clone();
            let snapshot_provider = Arc::clone(&self.snapshot_provider);
            let mining_queue_tx = self.mining_queue_tx.clone();
            let consensus = Arc::clone(&self.consensus);
            let tip_header = tip_header.clone();
            tokio::spawn(async move {
                let worker = NewWorkWorker::new(
                    validator_address,
                    provider,
                    snapshot_provider,
                    mining_queue_tx,
                    consensus,
                );
                let timing = StartupTiming::new(
                    tip_header.hash(),
                    calculate_millisecond_timestamp(tip_header.header()),
                    "startup",
                );
                worker.try_new_work(&tip_header, timing).await;
            });
        }

        // Periodic ticker: retries try_new_work when no canonical events arrive.
        // This is essential for deadlock recovery when all validators restart simultaneously
        // and the sync gate times out — without this ticker, try_new_work would never be
        // re-invoked after the startup attempt.
        let mut periodic_tick = tokio::time::interval(Duration::from_secs(3));
        periodic_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Burn the first immediate tick so we don't double-fire with the startup spawn above.
        periodic_tick.tick().await;

        loop {
            tokio::select! {
            biased; // prefer canonical events over the ticker
            notification = notifications.next() => {
            let Some(event) = notification else {
                warn!("Canonical state notification stream ended, exiting...");
                break;
            };
            let event = event; // rebind to avoid move issues
                    let committed = event.committed();
                    let tip = committed.tip();
                    let mut startup_timing = StartupTiming::new(tip.hash(), super::startup_diagnostics::header_ms(tip.header()), "canonical");
                    let is_reorg = matches!(event, CanonStateNotification::Reorg { .. });
                    debug!(
                        target: "bsc::miner",
                        tip_block = committed.tip().number(),
                        hash = ?committed.tip().hash(),
                        parent_hash = ?committed.tip().parent_hash(),
                        miner = ?committed.tip().beneficiary(),
                        diff = %committed.tip().difficulty(),
                        committed_blocks = committed.len(),
                        is_reorg,
                        "Try new work"
                    );

                    // If this is a reorg event, validate it using bsc fork choice rules
                    if let CanonStateNotification::Reorg { old, new } = &event {
                        match self.validate_reorg(old, new).await {
                            Ok(true) => {
                                // Reorg is valid, proceed with mining
                                debug!(
                                    target: "bsc::miner",
                                    old_tip_number = old.tip().number(),
                                    new_tip_number = new.tip().number(),
                                    old_tip_hash = ?old.tip().hash(),
                                    new_tip_hash = ?new.tip().hash(),
                                    "Reorg validated by fork choice rules, proceeding with mining"
                                );
                            }
                            Ok(false) => {
                                // Reorg is invalid according to fork choice rules, skip mining
                                warn!(
                                    target: "bsc::miner",
                                    old_tip_number = old.tip().number(),
                                    new_tip_number = new.tip().number(),
                                    old_tip_hash = ?old.tip().hash(),
                                    new_tip_hash = ?new.tip().hash(),
                                    "Reorg rejected by fork choice rules, skipping mining on this tip"
                                );
                                continue;
                            }
                            Err(e) => {
                                // Validation failed (engine not initialized or headers unavailable)
                                // Log the error but proceed with mining to maintain availability
                                warn!(
                                    target: "bsc::miner",
                                    old_tip_number = old.tip().number(),
                                    new_tip_number = new.tip().number(),
                                    old_tip_hash = ?old.tip().hash(),
                                    new_tip_hash = ?new.tip().hash(),
                                    error = %e,
                                    "Failed to validate reorg, proceeding with mining"
                                );
                            }
                        }
                    }

                    let tip_header = tip.clone_sealed_header();

                    // Produce and broadcast a local vote for this new canonical head, if eligible
                    if crate::node::vote_producer::vote_ready_on_head() {
                        let sp = Arc::clone(&self.snapshot_provider);
                        let spec = self.consensus.spec.clone();
                        match self.provider.header(tip_header.hash()) {
                            Ok(Some(h)) => {
                                tracing::debug!(target: "bsc::vote", "Succeed to get header for tip block, validator: {}, tip: {}", self.validator_address, tip_header.number());
                                tokio::spawn(async move {
                                    crate::node::vote_producer::produce_vote_for_head(
                                        spec,
                                        sp.as_ref(),
                                        &h,
                                    );
                                });
                            }
                            Ok(None) => {
                                if let Some(h) = crate::node::evm::util::get_header_by_hash_from_cache(&tip_header.hash()) {
                                    tracing::debug!(target: "bsc::vote", "Succeed to get header for tip block from cache, validator: {}, tip: {}", self.validator_address, tip_header.number());
                                    tokio::spawn(async move {
                                        crate::node::vote_producer::produce_vote_for_head(
                                            spec,
                                            sp.as_ref(),
                                            &h,
                                        );
                                    });
                                } else {
                                    tracing::error!(target: "bsc::vote", "Failed to get header for tip block, validator: {}, tip: {}", self.validator_address, tip_header.number());
                                }
                            }
                            Err(e) => {
                                tracing::error!(target: "bsc::vote", "Failed to get header for tip block, validator: {}, tip: {}, due to {}", self.validator_address, tip_header.number(), e);
                            }
                        }
                    }

                    let cache_started = std::time::Instant::now();
                    self.cache_for_next(&committed);
                    startup_timing.cache_finished(cache_started.elapsed());

                    self.last_triggered_tip = Some(tip_header.hash());
                    self.try_new_work(&tip_header, startup_timing).await;
                }
            _ = periodic_tick.tick() => {
                // Periodic retry: fires when no canonical events have arrived recently.
                // Critical for breaking the all-validators-restart deadlock: once the
                // sync gate timeout elapses, this ticker drives try_new_work to actually
                // attempt mining.
                if let Some(tip) = self.get_tip_header_at_startup() {
                    if self.last_triggered_tip == Some(tip.hash()) {
                        // A canonical event already triggered mining for this tip.
                        // But if no new canonical events are arriving (all-validators-restart
                        // deadlock), we must keep retrying via the ticker. Clear the guard
                        // so the next tick fires even if the tip hasn't changed.
                        self.last_triggered_tip = None;
                        continue;
                    }
                    debug!(
                        target: "bsc::miner",
                        tip_number = tip.number(),
                        "Periodic sync-gate retry"
                    );
                    self.last_triggered_tip = Some(tip.hash());
                    self.try_new_work(&tip, StartupTiming::new(tip.hash(), calculate_millisecond_timestamp(tip.header()), "retry")).await;
                    // Clear so the next tick retries if try_new_work was skipped (e.g.
                    // backfill still active). If a canonical event fires before the next
                    // tick it will set last_triggered_tip again, preventing a duplicate.
                    self.last_triggered_tip = None;
                }
            }
            parent = early_parents.recv() => {
                if let Ok(parent) = parent {
                    if last_early_base != Some(parent.header.parent_hash) && parent.viable() {
                        last_early_base = Some(parent.header.parent_hash);
                        if self.try_early_work(parent.clone()) {
                            watched_parent = Some((parent, std::time::Instant::now()));
                        }
                    }
                }
            }
            _ = early_status_tick.tick(), if watched_parent.is_some() => {
                if let Some((parent, started)) = &watched_parent {
                    if parent.ready() {
                        watched_parent = None;
                    } else if !parent.viable() || started.elapsed() >= Duration::from_secs(2) {
                        // Resume ordinary mining immediately; do not wait for the recovery ticker.
                        watched_parent = None;
                        if let Some(tip) = self.get_tip_header_at_startup() {
                            let timing = StartupTiming::new(
                                tip.hash(),
                                calculate_millisecond_timestamp(tip.header()),
                                "early_parent_fallback",
                            );
                            self.try_new_work(&tip, timing).await;
                        }
                    }
                }
            }
            } // end tokio::select!
        }
    }

    /// Validate if a reorg is justified according to BSC fork choice rules.
    ///
    /// # Arguments
    ///
    /// * `old` - The old chain that was reverted
    /// * `new` - The new chain that replaced it
    ///
    /// # Returns
    ///
    /// Returns a `Result<bool, Box<dyn Error>>`:
    /// - `Ok(true)` - Reorg is valid and justified, should proceed with mining
    /// - `Ok(false)` - Reorg is invalid according to fork choice rules, should skip mining
    /// - `Err(error)` - Validation failed (engine not initialized or headers unavailable), error
    ///   contains reason
    async fn validate_reorg<N>(
        &self,
        old: &Arc<reth::providers::Chain<N>>,
        new: &Arc<reth::providers::Chain<N>>,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>>
    where
        N: reth_primitives_traits::NodePrimitives,
    {
        debug!(
            target: "bsc::miner",
            old_tip_number = old.tip().number(),
            old_tip_hash = ?old.tip().hash(),
            new_tip_number = new.tip().number(),
            new_tip_hash = ?new.tip().hash(),
            "Reorg detected, validating with fork choice rules"
        );

        let forkchoice_engine = crate::shared::get_fork_choice_engine().ok_or_else(
            || -> Box<dyn std::error::Error + Send + Sync> {
                "Fork choice engine not initialized".into()
            },
        )?;

        let old_header = match self.provider.sealed_header_by_hash(old.tip().hash()) {
            Ok(Some(header)) => header,
            Ok(None) => {
                // Old header not found (may have been pruned), accept the reorg as valid
                debug!(
                    target: "bsc::miner",
                    old_tip_hash = ?old.tip().hash(),
                    "Old header not found, accepting reorg as valid"
                );
                return Ok(true);
            }
            Err(e) => {
                return Err(format!("Failed to get old header: {}", e).into());
            }
        };

        let new_header = self
            .provider
            .sealed_header_by_hash(new.tip().hash())
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                format!("Failed to get new header: {}", e).into()
            })?
            .ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
                format!("New header not found for block hash {:?}", new.tip().hash()).into()
            })?;

        match forkchoice_engine.is_need_reorg(new_header.header(), old_header.header()).await {
            Ok(true) => {
                debug!(
                    target: "bsc::miner",
                    "Reorg validated by fork choice rules (is_need_reorg=true)"
                );
                Ok(true)
            }
            Ok(false) => {
                debug!(
                    target: "bsc::miner",
                    "Reorg rejected by fork choice rules (is_need_reorg=false)"
                );
                Ok(false)
            }
            Err(e) => Err(format!("Fork choice validation error: {}", e).into()),
        }
    }

    fn get_tip_header_at_startup(&self) -> Option<reth_primitives_traits::SealedHeader> {
        let best_number = self.provider.best_block_number().ok()?;
        let tip_header = self.provider.sealed_header(best_number).ok()??;
        Some(tip_header)
    }

    /// Cache state from the current block for building the next block.
    ///
    /// Extracts changed accounts and storage from the execution outcome and stores them
    /// in a cache associated with the tip block hash for faster subsequent block building.
    fn cache_for_next(
        &mut self,
        committed: &Arc<
            reth::providers::Chain<<Provider as reth_provider::NodePrimitivesProvider>::Primitives>,
        >,
    ) {
        let cached = super::parent_state::cached_reads(&committed.execution_outcome().bundle);

        self.pre_cached = Some(PrecachedState { block: committed.tip().hash(), cached });
    }

    /// Returns the pre-cached reads for the given parent header if it matches the cached state's
    /// block.
    fn maybe_pre_cached(
        &self,
        parent: alloy_primitives::B256,
    ) -> Option<reth_revm::cached::CachedReads> {
        let _stage = super::startup_diagnostics::HandoffStage::new(
            "cached_reads_clone",
            super::startup_diagnostics::handoff_source(parent),
        );
        self.pre_cached.as_ref().filter(|pc| pc.block == parent).map(|pc| pc.cached.clone())
    }

    fn try_early_work(&self, pending: Arc<super::pending_parent::PendingParent>) -> bool {
        if !crate::node::startup_recovery::is_ready() {
            return false;
        }
        let parent = &pending.header;
        if crate::shared::get_best_canonical_block_number().and_then(|number| number.checked_add(1)) !=
            Some(parent.number)
        {
            return false;
        }
        if !crate::shared::is_mining_enabled() || !is_network_ready_to_mine(parent.number) {
            return false;
        }
        let spec = self.consensus.chain_spec();
        if !spec.is_bep732_active_at_timestamp(parent.number, parent.timestamp) {
            return false;
        }
        let Ok(Some(base)) = self.provider.sealed_header_by_hash(parent.parent_hash) else {
            return false
        };
        let Some(base_snapshot) = self.snapshot_provider.snapshot_by_hash(&base.hash()) else {
            return false
        };
        let epoch = self.consensus.get_epoch_length(parent);
        let remainder = parent.number % epoch;
        // Exclude checkpoint persistence, epoch validator handover and all nearby fork boundaries.
        if parent.number.is_multiple_of(crate::consensus::parlia::CHECKPOINT_INTERVAL) ||
            remainder <= base_snapshot.miner_history_check_len() + 1 ||
            remainder + 1 >= epoch
        {
            return false;
        }
        let consensus = crate::node::consensus::BscConsensus::new(Arc::new(spec.clone()));
        if consensus.validate_header(parent).is_err() ||
            consensus.validate_header_against_parent(parent, &base).is_err() ||
            self.consensus
                .block_time_verify_for_ramanujan_fork(&base_snapshot, parent, &base)
                .is_err()
        {
            return false;
        }
        let Some(snapshot) = self.snapshot_provider.snapshot_by_hash(&parent.hash()) else {
            return false
        };
        if !snapshot.validators.contains(&self.validator_address) ||
            snapshot.sign_recently(self.validator_address)
        {
            return false;
        }
        let mut ctx = MiningContext {
            startup_timing: Some(StartupTiming::new(
                parent.hash(),
                calculate_millisecond_timestamp(parent.header()),
                "early_parent",
            )),
            pending_parent: Some(pending.clone()),
            header: None,
            parent_header: parent.clone(),
            is_inturn: snapshot.is_inturn(self.validator_address),
            parent_snapshot: Arc::new(snapshot),
            cached_reads: None,
            block_timestamp_ms: 0,
            end_mining_timestamp_ms: 0,
        };
        // Compute the exact child timestamp before checking time-based transition boundaries.
        let mut probe = ctx.clone();
        prepare_new_attributes(&mut probe, self.consensus.clone(), parent, self.validator_address);
        let child_time = probe.block_timestamp_ms / 1000;
        if crate::consensus::parlia::util::is_breathe_block(base.timestamp, child_time) ||
            spec.forks_iter().any(|(_, fork)| match fork {
                ForkCondition::Block(number) => number > base.number && number <= parent.number + 1,
                ForkCondition::Timestamp(time) => time > base.timestamp && time <= child_time,
                _ => false,
            })
        {
            return false;
        }
        if let Some(timing) = &mut ctx.startup_timing {
            timing.queued();
        }
        if let Err(error) = self.mining_queue_tx.send(ctx) {
            debug!(target: "bsc::miner", %error, "Early mining queue closed");
            false
        } else {
            metrics::counter!("bsc_parallel_parent_total", "result" => "queued").increment(1);
            true
        }
    }

    async fn try_new_work<H>(&self, tip: &SealedHeader<H>, startup_timing: StartupTiming)
    where
        H: alloy_consensus::BlockHeader + Sealable,
    {
        if !crate::node::startup_recovery::is_ready() {
            debug!(target: "bsc::miner", "Skip mining: persisted finalized history is not restored");
            return;
        }
        // Check if mining is disabled via miner_stop RPC
        if !crate::shared::is_mining_enabled() {
            debug!("Skip mining: mining is disabled via miner_stop RPC");
            return;
        }

        if !is_network_ready_to_mine(tip.number()) {
            return;
        }

        let parent_header = match self.provider.sealed_header_by_hash(tip.hash()) {
            Ok(Some(header)) => {
                trace!(
                    target: "bsc::miner",
                    tip_number = tip.number(),
                    tip_hash = ?tip.hash(),
                    parent_header_hash = ?header.hash(),
                    "Found parent header for mining"
                );
                header
            }
            Ok(None) => {
                warn!(
                    target: "bsc::miner",
                    tip_number = tip.number(),
                    tip_hash = ?tip.hash(),
                    "Skip to mine new block due to head block header not found"
                );
                return;
            }
            Err(e) => {
                warn!(
                    target: "bsc::miner",
                    tip_number = tip.number(),
                    tip_hash = ?tip.hash(),
                    error = %e,
                    "Skip to mine new block due to error getting header"
                );
                return;
            }
        };

        let parent_snapshot = match self.snapshot_provider.snapshot_by_hash(&tip.hash()) {
            Some(snapshot) => snapshot,
            None => {
                debug!(
                    "Skip to mine new block due to no snapshot available, validator: {}, tip: {}",
                    self.validator_address,
                    tip.number()
                );
                return;
            }
        };

        if !parent_snapshot.validators.contains(&self.validator_address) {
            debug!(
                "Skip to mine new block due to not authorized, validator: {}, tip: {}",
                self.validator_address,
                tip.number()
            );
            return;
        }

        let mut is_inturn = true;
        if !parent_snapshot.is_inturn(self.validator_address) {
            is_inturn = false;
            debug!(
                "Try off-turn mining, validator: {}, next_block: {}",
                self.validator_address,
                tip.number() + 1
            );
        }

        if parent_snapshot.sign_recently(self.validator_address) {
            debug!(
                "Skip to mine new block due to signed recently, validator: {}, tip: {}",
                self.validator_address,
                tip.number()
            );
            return;
        }

        let parent_hash = parent_header.hash();
        let mut mining_ctx = MiningContext {
            pending_parent: None,
            header: None,
            parent_header,
            parent_snapshot: Arc::new(parent_snapshot),
            is_inturn,
            cached_reads: self.maybe_pre_cached(parent_hash),
            block_timestamp_ms: 0,
            end_mining_timestamp_ms: 0,
            startup_timing: Some(startup_timing),
        };

        debug!("Queuing mining context, next_block: {}", tip.number() + 1);
        if let Some(timing) = &mut mining_ctx.startup_timing {
            timing.queued();
        }
        if let Err(e) = self.mining_queue_tx.send(mining_ctx) {
            error!("Failed to send mining context to queue due to {}", e);
        }
    }
}

/// MainWorkWorker responsible for processing mining tasks and block building.
/// Built payloads are sent to ResultWorkWorker for submission.
pub struct MainWorkWorker<Pool, Provider> {
    validator_address: Address,
    pool: Pool,
    provider: Provider,
    chain_spec: Arc<crate::chainspec::BscChainSpec>,
    parlia: Arc<crate::consensus::parlia::Parlia<crate::chainspec::BscChainSpec>>,
    mining_queue_rx: mpsc::UnboundedReceiver<MiningContext>,
    payload_tx: mpsc::UnboundedSender<SubmitContext>,
    running_job_handle: Option<BscPayloadJobHandle>,
    payload_job_join_set: JoinSet<Result<(), Box<crate::node::miner::payload::BscPayloadJobError>>>,
    simulator: Arc<BidSimulator<Provider, Pool>>, // No outer RwLock, each map has its own lock
    desired_gas_limit: u64,
    desired_min_gas_tip: u128,
}

impl<Pool, Provider> MainWorkWorker<Pool, Provider>
where
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = TransactionSigned>>
        + Clone
        + 'static,
    Provider: HeaderProvider<Header = alloy_consensus::Header>
        + BlockNumReader
        + reth_provider::StateProviderFactory
        + CanonStateSubscriptions
        + Clone
        + Send
        + Sync
        + 'static,
{
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        validator_address: Address,
        pool: Pool,
        provider: Provider,
        chain_spec: Arc<crate::chainspec::BscChainSpec>,
        parlia: Arc<crate::consensus::parlia::Parlia<crate::chainspec::BscChainSpec>>,
        mining_queue_rx: mpsc::UnboundedReceiver<MiningContext>,
        simulator: Arc<BidSimulator<Provider, Pool>>, // No outer RwLock needed
        payload_tx: mpsc::UnboundedSender<SubmitContext>,
        desired_gas_limit: u64,
        desired_min_gas_tip: u128,
    ) -> Self {
        Self {
            pool,
            provider,
            chain_spec,
            parlia,
            validator_address,
            mining_queue_rx,
            payload_tx,
            running_job_handle: None,
            simulator,
            payload_job_join_set: JoinSet::new(),
            desired_gas_limit,
            desired_min_gas_tip,
        }
    }

    pub async fn run(mut self) {
        info!("Succeed to spawn main work worker, address: {}", self.validator_address);

        loop {
            tokio::select! {
                mining_ctx = self.mining_queue_rx.recv() => {
                    match mining_ctx {
                        Some(mut ctx) => {
                            if let Some(timing) = &mut ctx.startup_timing { timing.dequeued(); }
                            let next_block = ctx.parent_header.number() + 1;
                            let parent_hash = ctx.parent_header.hash();
                            if !self.recheck_mining_ctx(&ctx) {
                                continue;
                            }
                            match self.try_mine_block(ctx).await {
                                Ok(()) => {
                                    debug!("Succeed to try mine block, next_block: {}, parent_hash: 0x{:x}", next_block, parent_hash);
                                }
                                Err(e) => {
                                    error!("Failed to mine block due to {}, next_block: {}, parent_hash: 0x{:x}", e, next_block, parent_hash);
                                }
                            }
                        }
                        None => {
                            warn!("Mining queue closed, exiting main work worker");
                            break;
                        }
                    }
                }

                _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {
                    self.check_payload_job_results().await;
                }
            }
        }

        warn!("Mining worker stopped");
    }

    /// Check if the mining context is still valid (parent is still the canonical head).
    ///
    /// This is a best-effort check to avoid wasting resources on stale mining contexts.
    /// It does NOT guarantee complete accuracy due to:
    /// - Race conditions: The canonical head may change between this check and actual mining
    /// - Time window: Multiple chain events may occur in quick succession
    ///
    /// Purpose: Skip obviously stale contexts to reduce unnecessary work, not to provide
    /// strict correctness guarantees.
    fn recheck_mining_ctx(&self, ctx: &MiningContext) -> bool {
        if let Some(parent) = &ctx.pending_parent {
            return parent.viable();
        }
        let parent_hash = ctx.parent_header.hash();
        let current_best = match self.provider.best_block_number() {
            Ok(num) => num,
            Err(_) => return true, // On error, proceed to avoid blocking mining
        };

        if ctx.parent_header.number() != current_best {
            debug!(
                target: "bsc::miner",
                ctx_parent_number = ctx.parent_header.number(),
                ctx_parent_hash = ?parent_hash,
                current_best_number = current_best,
                "Discarding stale mining context due to chain head number changed"
            );
            return false;
        }

        if let Ok(Some(canonical_header)) = self.provider.sealed_header(current_best) {
            if canonical_header.hash() != parent_hash {
                debug!(
                    target: "bsc::miner",
                    ctx_parent_number = ctx.parent_header.number(),
                    ctx_parent_hash = ?parent_hash,
                    canonical_hash = ?canonical_header.hash(),
                    "Discarding stale mining context due to same-height reorg"
                );
                return false;
            }
        }

        true
    }

    async fn try_mine_block(
        &mut self,
        mut mining_ctx: MiningContext,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if self
            .running_job_handle
            .as_ref()
            .is_some_and(|handle| handle.reuses_early_parent(mining_ctx.parent_header.hash()))
        {
            return Ok(());
        }
        if let Some(handle) = self.running_job_handle.take() {
            handle.abort();
        }

        let source = super::startup_diagnostics::handoff_source(mining_ctx.parent_header.hash());
        let attributes_stage =
            super::startup_diagnostics::HandoffStage::new("job_attributes", source);
        let parent_header = mining_ctx.parent_header.clone();
        let block_number = parent_header.number() + 1;
        let attributes = prepare_new_attributes(
            &mut mining_ctx,
            self.parlia.clone(),
            &parent_header,
            self.validator_address,
        );

        if mining_ctx.pending_parent.is_some() &&
            (crate::consensus::parlia::util::is_breathe_block(parent_header.timestamp, attributes.timestamp) ||
             self.chain_spec.forks_iter().any(|(_, fork)| matches!(fork, ForkCondition::Timestamp(time) if time > parent_header.timestamp && time <= attributes.timestamp))) {
            return Err(std::io::Error::other("Early child crosses a time transition").into());
        }

        // Read dynamic config from shared state (updated by miner_* RPC), fall back to init values
        let gas_limit = crate::shared::get_miner_gas_limit().unwrap_or(self.desired_gas_limit);

        drop(attributes_stage);
        let arguments_stage =
            super::startup_diagnostics::HandoffStage::new("job_builder_arguments", source);
        let evm_config = BscEvmConfig::new(self.chain_spec.clone());
        let payload_builder = BscPayloadBuilder::new(
            self.provider.clone(),
            self.pool.clone(),
            evm_config,
            EthereumBuilderConfig::new().with_gas_limit(gas_limit),
            self.chain_spec.clone(),
            self.parlia.clone(),
            mining_ctx.clone(),
        );
        let build_args = BscBuildArguments {
            cached_reads: mining_ctx.cached_reads.clone().unwrap_or_default(),
            // `% 1000` matches `set_millisecond_part_of_timestamp`, which seals the same
            // remainder into the header's mix_hash at finalize time.
            milli_remainder: mining_ctx.block_timestamp_ms % 1000,
            config: PayloadConfig::new(
                Arc::new(mining_ctx.parent_header.clone()),
                attributes,
                alloy_rpc_types_engine::PayloadId::new([0u8; 8]),
            ),
            cancel: ManualCancel::default(),
            trace_id: crate::node::miner::payload::generate_trace_id(),
            min_gas_tip: crate::shared::get_miner_gas_tip()
                .map(|v| v as u128)
                .unwrap_or(self.desired_min_gas_tip),
            // Filled in by BscPayloadJob::start when sparse-trie state-root is enabled
            // and the engine has registered a spawner. Falls back to legacy path when None.
            state_root_precomputed: std::sync::Arc::new(std::sync::Mutex::new(None)),
            trie_handle: std::sync::Arc::new(std::sync::Mutex::new(None)),
            // R2: bound the sparse-trie state_root() wait to this slot so an in-turn
            // block never blocks past its deadline (then falls back to sync root).
            build_control: None,
            state_root_deadline_ms: Some(
                (mining_ctx.end_mining_timestamp_ms as u64)
                    .saturating_sub(crate::node::miner::payload::STATE_ROOT_WAIT_MARGIN_MS),
            ),
        };

        let parent_hash = mining_ctx.parent_header.hash();
        drop(arguments_stage);
        let job_stage = super::startup_diagnostics::HandoffStage::new("job_create", source);
        let (mut payload_job, job_handle) = BscPayloadJob::new(
            self.parlia.clone(),
            mining_ctx,
            payload_builder,
            build_args,
            self.simulator.clone(),
            self.payload_tx.clone(),
        );

        drop(job_stage);
        let start_time = std::time::Instant::now();
        self.running_job_handle = Some(job_handle);
        payload_job.mark_scheduled();
        self.payload_job_join_set.spawn(async move { payload_job.start().await });
        debug!("Succeed to async start payload job, cost_time: {:?}, block_number: {}, parent_hash: 0x{:x}",
            start_time.elapsed(), block_number, parent_hash);

        Ok(())
    }

    /// Check and print completed payload job tasks results
    pub async fn check_payload_job_results(&mut self) {
        while let Some(result) = self.payload_job_join_set.try_join_next() {
            match result {
                Ok(Ok(())) => {
                    trace!("Succeed to execute payload job");
                }
                Ok(Err(e)) => {
                    trace!("Failed to execute payload job due to {}", e);
                }
                Err(join_err) => {
                    error!("Failed to execute payload job due to task panicked or was cancelled, join_err: {}", join_err);
                }
            }
        }
    }
}

/// Worker responsible for submitting the sealed block to engine-tree and other peers.
///
/// Delay scheduling (out-of-turn back-off) is handled upstream in [`BscPayloadJob`], so
/// every [`SubmitContext`] that arrives here is already ready to be submitted immediately.
pub struct ResultWorkWorker<Provider> {
    /// Validator address
    validator_address: Address,
    /// Provider for blockchain data
    provider: Provider,
    /// Receiver for payloads that are ready to submit (delay already applied by payload job)
    payload_rx: mpsc::UnboundedReceiver<SubmitContext>,
    /// Consensus metrics for tracking double signs and block turn stats
    consensus_metrics: BscConsensusMetrics,
    /// Flag for submitting built payload
    submit_built_payload: bool,
}

impl<Provider> ResultWorkWorker<Provider>
where
    Provider: HeaderProvider + BlockNumReader + Send + Sync + Clone + 'static,
{
    /// Creates a new ResultWorkWorker instance.
    pub fn new(
        validator_address: Address,
        provider: Provider,
        payload_rx: mpsc::UnboundedReceiver<SubmitContext>,
        submit_built_payload: bool,
    ) -> Self {
        tracing::info!("ResultWorkWorker created, submit_built_payload: {}", submit_built_payload);
        Self {
            validator_address,
            provider,
            payload_rx,
            consensus_metrics: BscConsensusMetrics::default(),
            submit_built_payload,
        }
    }

    /// Run the result worker to process and submit payloads
    pub async fn run(mut self) {
        info!("Starting ResultWorkWorker for validator: {}", self.validator_address);

        loop {
            match self.payload_rx.recv().await {
                Some(submit_ctx) => {
                    let is_inturn = submit_ctx.mining_ctx.is_inturn;
                    let block_number = submit_ctx.payload.block().number();
                    let block_hash = submit_ctx.payload.block().hash();
                    match self.submit_payload(submit_ctx.payload).await {
                        Ok(()) => {
                            info!(
                                target: "bsc::miner",
                                block_number,
                                block_hash = %block_hash,
                                is_inturn,
                                "Succeed to submit block"
                            );
                        }
                        Err(e) => {
                            error!(
                                target: "bsc::miner",
                                block_number,
                                block_hash = %block_hash,
                                is_inturn,
                                error = %e,
                                "Failed to submit block"
                            );
                        }
                    }
                }
                None => {
                    warn!(
                        target: "bsc::miner",
                        "Main payload channel closed, stopping ResultWorkWorker"
                    );
                    break;
                }
            }
        }

        warn!("ResultWorkWorker stopped");
    }

    /// Submit a built payload to the engine-tree/network
    async fn submit_payload(
        &self,
        payload: BscBuiltPayload,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let sender =
            get_local_block_import_sender().ok_or("Local block import sender not initialised")?;
        // Reserve one local ingress slot; send consumes it and an early return releases it.
        // Wait in the existing result worker before checking freshness or claiming the
        // signing slot, so congestion cannot make those checks stale before submission.
        let wait_started = std::time::Instant::now();
        let permit = sender.reserve().await.map_err(|_| "Local block import channel closed")?;
        metrics::histogram!("bsc.block_import.local_admission_wait_seconds")
            .record(wait_started.elapsed().as_secs_f64());
        let sealed_block = payload.block();
        let block_hash = sealed_block.hash();
        super::startup_diagnostics::ingress(
            block_hash,
            calculate_millisecond_timestamp(sealed_block.header()),
            "local",
        );
        let block_number = sealed_block.number();
        let parent_hash = sealed_block.header().parent_hash;
        let best_block_number = self.provider.best_block_number()?;
        if block_number <= best_block_number {
            debug!(
                target: "bsc::miner",
                block_number,
                best_block_number,
                "Skip to submit block due to block number is not greater than best block number"
            );
            return Ok(());
        }

        // Check if parent is still canonical (handles reorg during delayed submission)
        let parent_number = block_number.saturating_sub(1);
        match self.provider.sealed_header(parent_number) {
            Ok(Some(canonical_parent)) => {
                if canonical_parent.hash() != parent_hash {
                    debug!(
                        target: "bsc::miner",
                        block_number,
                        parent_number,
                        expected_parent_hash = %parent_hash,
                        canonical_parent_hash = %canonical_parent.hash(),
                        "Skip to submit block due to parent no longer canonical (reorg occurred)"
                    );
                    return Ok(());
                }
            }
            Ok(None) => {
                // Parent header not found - likely reorged away
                debug!(
                    target: "bsc::miner",
                    block_number,
                    parent_number,
                    parent_hash = %parent_hash,
                    "Skip to submit block due to parent not found in canonical chain"
                );
                return Ok(());
            }
            Err(e) => {
                // Provider/DB error - log warning and skip to avoid potential issues
                warn!(
                    target: "bsc::miner",
                    block_number,
                    parent_number,
                    error = %e,
                    "Failed to query canonical parent header, skipping block submission"
                );
                return Ok(());
            }
        }

        // Check double sign via the cache shared with the BidBlock path
        // (`try_submit_winning_bid_block` in payload.rs) — a validator must not sign two
        // different blocks at the same height on the same parent, regardless of which path
        // produced either one.
        if !crate::shared::check_and_record_mined_block(block_number, parent_hash) {
            error!(
                "Reject Double Sign!! block: {}, hash: 0x{:x}, root: 0x{:x}, ParentHash: 0x{:x}",
                block_number,
                block_hash,
                sealed_block.header().state_root,
                parent_hash
            );
            // Update double sign metrics (both reth-bsc native and geth-compatible)
            self.consensus_metrics.double_signs_detected_total.increment(1);
            metrics::counter!("parlia.doublesign").increment(1);
            return Ok(());
        }

        let block_hash = sealed_block.hash();
        let difficulty = sealed_block.header().difficulty();
        let turn_status = if difficulty == crate::consensus::parlia::constants::DIFF_INTURN {
            // Update in-turn block metric
            self.consensus_metrics.inturn_blocks_total.increment(1);
            "inturn"
        } else {
            // Update out-of-turn block metric
            self.consensus_metrics.noturn_blocks_total.increment(1);
            "offturn"
        };
        debug!(
            target: "bsc::miner",
            block_number,
            hash = ?block_hash,
            parent_hash = ?parent_hash,
            txs = sealed_block.body().transaction_count(),
            gas_used = sealed_block.gas_used(),
            build_kind = ?payload.build_kind,
            exec_duration_ms = payload.exec_duration.as_millis(),
            trie_root_duration_ms = payload.trie_root_duration.as_millis(),
            turn_status,
            "Submitting block"
        );

        // Update miner metrics: best work gas used (in MGas)
        use crate::metrics::BscMinerMetrics;
        use once_cell::sync::Lazy;
        static MINER_METRICS: Lazy<BscMinerMetrics> = Lazy::new(BscMinerMetrics::default);

        // Count empty-fallback payloads at submission time (this preserves the signal even if the
        // payload job saw multiple candidates).
        if payload.build_kind == crate::node::engine::BuildKind::EmptyFallback {
            MINER_METRICS.empty_fallback_candidates_total.increment(1);
            warn!(
                target: "bsc::miner",
                block_hash = %sealed_block.hash(),
                block_number = sealed_block.number(),
                "Submitting empty-fallback block"
            );
        }

        // Record payload build timings.
        MINER_METRICS.block_exec_duration_seconds.record(payload.exec_duration.as_secs_f64());
        MINER_METRICS
            .block_trie_root_duration_seconds
            .record(payload.trie_root_duration.as_secs_f64());
        MINER_METRICS.blocks_produced_total.increment(1);

        let gas_used_mgas = sealed_block.gas_used() as f64 / 1_000_000.0;
        MINER_METRICS.best_work_gas_used_mgas.set(gas_used_mgas);

        // Calculate and record block broadcast delay
        // This is the time from block timestamp to current broadcast time, in nanoseconds
        let block_timestamp = sealed_block.header().timestamp;
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();

        // Convert block timestamp (seconds) to nanoseconds
        let block_timestamp_nanos = block_timestamp as u128 * 1_000_000_000;
        // Get current time in nanoseconds
        let now_nanos = now.as_nanos();

        // Calculate delay in nanoseconds (broadcast_time - block_timestamp)
        let broadcast_delay_nanos = if now_nanos >= block_timestamp_nanos {
            (now_nanos - block_timestamp_nanos) as f64
        } else {
            // In case of clock skew, record as 0
            0.0
        };

        MINER_METRICS.block_broadcast_delay_seconds.record(broadcast_delay_nanos);

        debug!(
            target: "bsc::miner",
            block_number,
            block_timestamp,
            broadcast_delay_nanos,
            "Block broadcast delay recorded"
        );

        // TODO: wait more times when huge chain import.
        // Note: sidechain blocks are already filtered by parent canonical check above.
        let parent_td = self
            .provider
            .header_td_by_number(parent_number)
            .map_err(|e| format!("Failed to get parent total difficulty due to {}", e))?
            .unwrap_or_default();
        let current_difficulty = sealed_block.header().difficulty();
        let new_td = parent_td + current_difficulty;

        let td = U128::from(new_td.to::<u128>());
        let new_block = BscNewBlock(
            reth_eth_wire::NewBlock { block: sealed_block.clone_block(), td },
            payload.block_access_list.clone(),
        );
        let msg = NewBlockMessage { hash: block_hash, block: Arc::new(new_block) };

        if let Some(raw) = &payload.block_access_list {
            crate::node::network::consensus_bal::retain_executed(
                sealed_block.header(),
                sealed_block.body().inner.transactions.len(),
                raw.clone(),
            );
        }
        // Both import paths below must publish hints before scheduling block diffusion.
        crate::node::bal::publish(
            block_hash,
            parent_hash,
            block_number,
            payload.bal_read_hint.clone(),
        );

        let incoming = if self.submit_built_payload {
            IncomingLocalBlock::Mined(Box::new((payload, msg)))
        } else {
            IncomingLocalBlock::Unexecuted(msg)
        };
        // The permit guarantees capacity, not receipt or propagation. Keep the signing
        // record even if the receiver shuts down after we reserved the slot.
        permit.send(incoming);
        debug!("Submitted local block to import service");

        Ok(())
    }
}

pub struct MevWorkWorker<Provider, Pool> {
    simulator: Arc<BidSimulator<Provider, Pool>>, // No outer RwLock, each map has its own lock
    provider: Provider,
}

impl<Provider, Pool> MevWorkWorker<Provider, Pool>
where
    Provider: HeaderProvider<Header = alloy_consensus::Header>
        + BlockNumReader
        + reth_provider::StateProviderFactory
        + CanonStateSubscriptions
        + Clone
        + Send
        + Sync
        + 'static,
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = TransactionSigned>> + 'static,
{
    pub fn new(simulator: Arc<BidSimulator<Provider, Pool>>, provider: Provider) -> Self {
        Self { simulator, provider }
    }

    pub(super) async fn run(self, mut requests: mpsc::Receiver<BidRequest<Bid>>) {
        info!("Starting MevWorkWorker");
        let mut clear_bid_interval = tokio::time::interval(Duration::from_secs(1));
        let mut running: Option<(tokio::task::JoinHandle<Option<Bid>>, Arc<AtomicBool>)> = None;

        loop {
            let (admission, feedback) = tokio::select! {
                request = requests.recv() => {
                    let Some(request) = request else { break };
                    (self.simulator.commit_new_bid(request.bid), Some(request.feedback))
                }
                completed = async {
                    match &mut running {
                        Some((task, _)) => task.await,
                        None => std::future::pending().await,
                    }
                } => {
                    running = None;
                    let Some(bid) = completed.expect("bid simulation task failed") else { continue };
                    // Like go-bsc's recommit probe, yield to incoming ordinary bids.
                    if !requests.is_empty() { continue }
                    (self.simulator.commit_bid_inner(bid), None)
                }
                _ = clear_bid_interval.tick() => {
                    let last_block_number = self.provider.last_block_number().unwrap_or(0);
                    self.simulator.clear(last_block_number);
                    continue;
                }
            };

            let result = match admission {
                Ok(Some(mut runtime)) => {
                    // Hand off one simulation at a time. A replacement supersedes the old
                    // simulation's recommit probe, including when the parent has changed.
                    if let Some((task, interrupt)) = running.take() {
                        interrupt.store(true, Ordering::Relaxed);
                        task.await.expect("bid simulation task failed");
                    }
                    self.simulator.start_simulation(&mut runtime);
                    let interrupt = runtime.bid.interrupt_flag.clone();
                    let simulator = self.simulator.clone();
                    let task = tokio::task::spawn_blocking(move || simulator.bid_simulate(runtime));
                    running = Some((task, interrupt));
                    Ok(())
                }
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Some(feedback) = feedback {
                let _ = feedback.send(result);
            }
        }
        if let Some((task, interrupt)) = running {
            interrupt.store(true, Ordering::Relaxed);
            task.await.expect("bid simulation task failed");
        }
    }
}

/// Miner that handles block production for BSC.
pub struct BscMiner<Pool, Provider> {
    validator_address: Address,
    signing_key: SigningKey,
    new_work_worker: NewWorkWorker<Provider>,
    main_work_worker: MainWorkWorker<Pool, Provider>,
    result_work_worker: ResultWorkWorker<Provider>,
    mev_work_worker: MevWorkWorker<Provider, Pool>,
    task_executor: TaskExecutor,
}

impl<Pool, Provider> BscMiner<Pool, Provider>
where
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = TransactionSigned>>
        + Clone
        + 'static,
    Provider: HeaderProvider<Header = alloy_consensus::Header>
        + BlockNumReader
        + reth_provider::StateProviderFactory
        + reth_provider::NodePrimitivesProvider
        + CanonStateSubscriptions<
            Primitives = <Provider as reth_provider::NodePrimitivesProvider>::Primitives,
        > + Clone
        + Send
        + Sync
        + 'static,
{
    pub fn new(
        pool: Pool,
        provider: Provider,
        snapshot_provider: Arc<dyn SnapshotProvider + Send + Sync>,
        chain_spec: Arc<crate::chainspec::BscChainSpec>,
        mining_config: MiningConfig,
        task_executor: TaskExecutor,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        mining_config.validate()?;
        let validator_address = mining_config
            .validator_address
            .ok_or(eyre::eyre!("No validator address configured"))?;
        let signing_key =
            mining_config.signing_key.clone().ok_or(eyre::eyre!("No signing key configured"))?;

        // Reuse a dedicated pool so the slot's winner does not wait for worker creation
        // or queue behind unrelated Rayon jobs.
        let bid_block_signature_pool = mining_config
            .get_bid_block_enabled()
            .then(|| {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(mining_config.bid_block_verify_threads.get())
                    .thread_name(|index| format!("bid-signature-{index}"))
                    .build()
            })
            .transpose()?;
        if let Some(pool) = &bid_block_signature_pool {
            info!(threads = pool.current_num_threads(), "BidBlock signature verification workers");
        }

        let (mining_queue_tx, mining_queue_rx) = mpsc::unbounded_channel::<MiningContext>();
        let (payload_tx, payload_rx) = mpsc::unbounded_channel::<SubmitContext>();

        let chain_id = chain_spec.as_ref().chain().id();
        let desired_gas_limit = mining_config.get_gas_limit(chain_id);
        let desired_min_gas_tip = mining_config.get_min_gas_tip();
        info!(
            "Mining configuration: validator={}, chain_id={}, gas_limit={}, min_gas_tip={}",
            validator_address, chain_id, desired_gas_limit, desired_min_gas_tip
        );

        // Initialize dynamic miner config in shared state so miner_* RPC can update them
        crate::shared::init_miner_dynamic_config(
            desired_gas_limit,
            desired_min_gas_tip as u64,
            validator_address,
        );

        let parlia = Arc::new(crate::consensus::parlia::Parlia::new(chain_spec.clone(), 200));
        let new_work_worker = NewWorkWorker::new(
            validator_address,
            provider.clone(),
            snapshot_provider.clone(),
            mining_queue_tx.clone(),
            parlia.clone(),
        );

        let parlia = Arc::new(crate::consensus::parlia::Parlia::new(chain_spec.clone(), 200));
        let simulator = Arc::new(BidSimulator::new(
            provider.clone(),
            pool.clone(),
            chain_spec.clone(),
            parlia.clone(),
            validator_address,
            snapshot_provider.clone(),
            crate::shared::miner_gas_limit_handle(desired_gas_limit),
            mining_config.validator_commission.unwrap_or(100),
            mining_config.greedy_merge,
            mining_config.get_no_interrupt_left_over(),
            mining_config.get_bid_block_enabled().then(|| mining_config.get_delay_left_over()),
            bid_block_signature_pool,
        ));
        let main_work_worker = MainWorkWorker::new(
            validator_address,
            pool.clone(),
            provider.clone(),
            chain_spec.clone(),
            parlia.clone(),
            mining_queue_rx,
            simulator.clone(),
            payload_tx,
            desired_gas_limit,
            desired_min_gas_tip,
        );

        let result_work_worker = ResultWorkWorker::new(
            validator_address,
            provider.clone(),
            payload_rx,
            mining_config.submit_built_payload,
        );

        let mev_work_worker = MevWorkWorker::new(simulator.clone(), provider.clone());

        let miner = Self {
            validator_address,
            signing_key,
            new_work_worker,
            main_work_worker,
            result_work_worker,
            mev_work_worker,
            task_executor,
        };
        info!("Succeed to new miner, address: {}", validator_address);
        Ok(miner)
    }

    pub async fn start(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Err(e) = init_global_signer_from_k256(&self.signing_key) {
            return Err(format!("Failed to initialize global signer due to {}", e).into());
        } else {
            info!("Succeed to initialize global signer");
        }
        self.spawn_workers()
    }

    fn spawn_workers(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Match go-bsc's independent newBidCh and newBidBlockCh.
        let (bid_tx, bid_rx) = mpsc::channel(BID_QUEUE_CAPACITY);
        let (bid_block_tx, mut bid_block_rx) = mpsc::channel(BID_QUEUE_CAPACITY);
        BID_SENDERS
            .set(BidSenders { bid: bid_tx, bid_block: bid_block_tx })
            .map_err(|_| "Bid intake already initialized")?;
        let simulator = self.mev_work_worker.simulator.clone();
        self.task_executor.spawn_critical_task("bid_block_worker", async move {
            while let Some(request) = bid_block_rx.recv().await {
                let bid_hash = request.bid.hash();
                let result = simulator.commit_bid_block(request.bid);
                if let Err(error) = &result {
                    debug!(%bid_hash, %error, "BidBlock discarded");
                }
                // A caller may have timed out while the worker was preparing its candidate.
                let _ = request.feedback.send(result);
            }
        });
        self.task_executor.spawn_critical_task("mev_work_worker", self.mev_work_worker.run(bid_rx));
        if let Err(e) = crate::shared::set_mev_running(Arc::new(AtomicBool::new(true))) {
            warn!("MEV running status already set: {:?}", e);
        }
        self.task_executor.spawn_critical_task("new_work_worker", self.new_work_worker.run());
        self.task_executor.spawn_critical_task("main_work_worker", self.main_work_worker.run());
        self.task_executor.spawn_critical_task("result_work_worker", self.result_work_worker.run());
        info!("Succeed to start mining, address: {}", self.validator_address);
        Ok(())
    }
}
