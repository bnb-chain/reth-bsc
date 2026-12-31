use crate::{
    chainspec::BscChainSpec,
    consensus::{
        eip4844::{calc_blob_fee, is_blob_eligible_block},
        parlia::{provider::SnapshotProvider, Snapshot},
    },
    hardforks::BscHardforks,
    node::{
        engine::BscBuiltPayload,
        evm::{
            config::{
                BscEvmConfig, BscExecutionMode, BscNextBlockEnvAttributes, ValidatorCacheSink,
            },
            LaneAdmission, ProducerGasLimits,
        },
        miner::{
            bid_block::DecodedBidBlock,
            bsc_miner::MiningContext,
            config::{get_global_mining_config, MiningConfig},
            payload::DELAY_LEFT_OVER,
            util::prepare_new_attributes,
        },
        primitives::BscBlobTransactionSidecar,
    },
};
use alloy_consensus::{BlobTransactionSidecar, Transaction};
use alloy_eips::eip4895::Withdrawals;
use alloy_evm::{block::BlockExecutor, Evm};
use alloy_primitives::{Address, B256, U256};
use parking_lot::RwLock;
use reth::transaction_pool::BestTransactionsAttributes;
use reth_chainspec::EthChainSpec;
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_ethereum_primitives::TransactionSigned;
use reth_evm::{
    execute::{BlockBuilder, BlockBuilderOutcome, BlockExecutionError, BlockValidationError},
    ConfigureEvm, NextBlockEnvAttributes,
};
use reth_execution_types::BlockExecutionOutput;
use reth_node_ethereum::engine::EthPayloadAttributes;
use reth_payload_primitives::{BuiltPayloadExecutedBlock, PayloadBuilderError};
use reth_primitives_traits::{constants::MAX_TX_GAS_LIMIT_OSAKA, SealedHeader, SignerRecoverable};
use reth_provider::{
    BlockHashReader, EvmStateProviderAdapter, HeaderProvider, StateProviderFactory,
};
use reth_revm::{database::StateProviderDatabase, db::State};
use revm::{context_interface::Block as EvmBlock, Database};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tracing::{debug, trace};
const PAY_BID_TX_GAS_LIMIT: u64 = 25000;
const TX_GAS: u64 = 21000;

#[cfg(test)]
mod sidecar_tests;

/// Returns the gas available to legacy bid transactions after both reservations, provided the
/// declared gas usage fits. An unfunded reservation must reject even a bid declaring zero gas.
fn legacy_bid_gas_limit(gas_limit: u64, system_txs_gas: u64, bid_gas_used: u64) -> Option<u64> {
    gas_limit
        .checked_sub(system_txs_gas)?
        .checked_sub(PAY_BID_TX_GAS_LIMIT)
        .filter(|available| bid_gas_used <= *available)
}

#[derive(Clone)]
pub struct Bid {
    pub builder: Address,
    pub block_number: u64,
    pub parent_hash: B256,
    pub txs: Vec<TransactionSigned>,
    pub blob_sidecars: HashMap<B256, BlobTransactionSidecar>,
    pub un_revertible: Vec<B256>,
    pub gas_used: u64,
    pub gas_fee: U256,
    pub builder_fee: U256,
    pub committed: bool,
    pub bid_hash: B256,
    pub interrupt_flag: Arc<AtomicBool>,
}

impl Bid {
    fn is_committed(&self) -> bool {
        self.committed
    }
}

/// Validate private bid blobs before execution or insertion into the blob store.
/// `insert_blob` only stores data; it does not run transaction-pool validation.
pub(crate) fn validate_bid_blob_sidecar(
    tx: &TransactionSigned,
    sidecar: Option<&BlobTransactionSidecar>,
) -> Result<(), String> {
    let Some(hashes) = tx.blob_versioned_hashes() else {
        return Ok(());
    };
    let sidecar = sidecar.ok_or_else(|| format!("missing blob sidecar for {}", tx.hash()))?;
    if hashes.is_empty() {
        return Err("blob transaction has no versioned hashes".into());
    }
    if sidecar.blobs.len() != hashes.len() ||
        sidecar.commitments.len() != hashes.len() ||
        sidecar.proofs.len() != hashes.len()
    {
        return Err(format!("blob sidecar length mismatch for {}", tx.hash()));
    }
    sidecar
        .validate(hashes, alloy_eips::eip4844::env_settings::EnvKzgSettings::Default.get())
        .map_err(|err| format!("invalid blob sidecar for {}: {err}", tx.hash()))
}

/// go-bsc `canBeInterrupted`: a newly arrived bid may preempt the in-flight simulation only if
/// the raw wall-clock time left until the block's target timestamp still fits one worst-case
/// simulation plus the finalize reserve (`no_interrupt_left_over_ms`). Compares against the raw
/// block target — not a mining-delay value, which is leftover-subtracted and interval-clamped and
/// would distort the comparison. A zero `block_time_ms` (unknown target) disables the check.
fn can_be_interrupted(block_time_ms: u64, now_ms: u64, no_interrupt_left_over_ms: u64) -> bool {
    if block_time_ms == 0 {
        return true;
    }
    block_time_ms.saturating_sub(now_ms) >= no_interrupt_left_over_ms
}

/// Per-block tally of simulations preempted by a higher-value bid, keyed by parent hash. Carries
/// the block number so [`BidSimulator::clear`] can prune it alongside the bid maps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct InterruptTally {
    block_number: u64,
    count: u64,
}

/// Bumps the preempted-simulation tally for `parent_hash`. Split out as a free function (as with
/// [`retain_recent_interrupt_tallies`]) so the bookkeeping is testable without a full
/// `BidSimulator`.
fn record_interrupt_tally(
    map: &mut HashMap<B256, InterruptTally>,
    parent_hash: B256,
    block_number: u64,
) {
    let tally = map.entry(parent_hash).or_insert(InterruptTally { block_number, count: 0 });
    // A parent hash is unique to a height, but keep the number fresh so pruning stays correct even
    // if a caller ever tallies against a re-observed parent.
    tally.block_number = block_number;
    tally.count += 1;
}

/// Evicts tallies older than `min_block_number`, mirroring [`retain_recent_bid_blocks`].
fn retain_recent_interrupt_tallies(map: &mut HashMap<B256, InterruptTally>, min_block_number: u64) {
    map.retain(|_, tally| tally.block_number >= min_block_number);
}

/// Drops each sender's bid prefix while preserving the pool iterator's order.
fn filter_bid_txs<T>(txs: Vec<T>, of: impl Fn(&T) -> (Address, u64, bool)) -> Vec<T> {
    let mut last_bid_nonce: HashMap<Address, u64> = HashMap::new();
    for tx in &txs {
        let (sender, nonce, in_bid) = of(tx);
        if in_bid {
            let last = last_bid_nonce.entry(sender).or_default();
            *last = (*last).max(nonce);
        }
    }
    txs.into_iter()
        .filter(|tx| {
            let (sender, nonce, _) = of(tx);
            last_bid_nonce.get(&sender).is_none_or(|last| nonce > *last)
        })
        .collect()
}

/// Evicts entries older than `min_block_number` from the `best_bid_block` map, keyed by parent
/// hash. Split out as a free function (from [`BidSimulator::clear`]) so it's directly testable
/// without constructing a full `BidSimulator`.
fn retain_recent_bid_blocks(map: &mut HashMap<B256, Arc<DecodedBidBlock>>, min_block_number: u64) {
    map.retain(|_, bid| bid.block_number() >= min_block_number);
}

fn store_best_bid_block(
    best: &mut HashMap<B256, Arc<DecodedBidBlock>>,
    bid: DecodedBidBlock,
) -> Result<(), String> {
    let parent_hash = bid.parent_hash();
    if let Some(current) = best.get(&parent_hash) {
        if bid.gas_fee <= current.gas_fee {
            return Err(format!(
                "BidBlock gasFee not higher than current best: bidHash={} got {}, bestBidHash={} best {}",
                bid.hash(), bid.gas_fee, current.hash(), current.gas_fee
            ));
        }
    }
    best.insert(parent_hash, Arc::new(bid));
    Ok(())
}

enum SimulationFailure {
    NoTimeLeft,
    Issue(String),
}

// bid loop receive bid from client and commit bid to simulator
// 1. last block number check
// 2. pack bid runtime and calculate bid value
// 3. find best bid
// 4. can be interrupt the last bid and commit
pub struct BidSimulator<Client, Pool> {
    client: Client,
    snapshot_provider: Arc<dyn SnapshotProvider + Send + Sync>,
    parlia: Arc<crate::consensus::parlia::Parlia<crate::chainspec::BscChainSpec>>,
    pool: Pool,
    validator_address: Address,

    // Each map has its own lock for fine-grained concurrency control
    // This avoids writer starvation when one operation needs write access
    best_bid_to_run: Arc<RwLock<HashMap<B256, Bid>>>,
    simulating_bid: Arc<RwLock<HashMap<B256, Bid>>>,
    best_bid: Arc<RwLock<HashMap<B256, BidRuntime<Pool, BscEvmConfig>>>>,
    /// Highest-fee admitted BidBlock per parent (go-bsc `AddBidBlock`/`GetBestBidBlock`).
    /// The selection path signs and seals only the winner.
    best_bid_block: Arc<RwLock<HashMap<B256, Arc<DecodedBidBlock>>>>,
    pending_bid: Arc<RwLock<HashMap<String, u8>>>,
    chain_spec: Arc<BscChainSpec>,
    min_gas_price: U256,
    /// Shared with miner_setGasLimit; snapshot once when admitting each legacy bid.
    gas_target: Arc<AtomicU64>,
    validator_commission: u64,
    greedy_merge: bool,
    /// go-bsc `Mev.NoInterruptLeftOver`: minimum raw time-to-block-target required for a new bid
    /// to preempt an in-flight simulation. See [`can_be_interrupted`].
    no_interrupt_left_over: u64,
    pub(super) bid_block_delay_left_over_ms: Option<u64>,
    pub(super) bid_block_signature_pool: Option<rayon::ThreadPool>,
    /// Simulations preempted per parent hash, so the seal path can tell whether an interrupt
    /// actually bought a better block. See [`Self::take_interrupt_count`].
    interrupt_counts: Arc<RwLock<HashMap<B256, InterruptTally>>>,

    // MEV metrics
    mev_metrics: crate::metrics::BscMevMetrics,
}

#[allow(clippy::too_many_arguments)]
impl<Client, Pool> BidSimulator<Client, Pool>
where
    Client: HeaderProvider<Header = alloy_consensus::Header>
        + BlockHashReader
        + StateProviderFactory
        + Clone
        + 'static,
    Pool: reth::transaction_pool::TransactionPool<
            Transaction: reth::transaction_pool::PoolTransaction<Consensus = TransactionSigned>,
        > + 'static,
{
    pub fn new(
        client: Client,
        pool: Pool,
        chain_spec: Arc<BscChainSpec>,
        parlia: Arc<crate::consensus::parlia::Parlia<crate::chainspec::BscChainSpec>>,
        validator_address: Address,
        snapshot_provider: Arc<dyn SnapshotProvider + Send + Sync>,
        gas_target: Arc<AtomicU64>,
        validator_commission: u64,
        greedy_merge: bool,
        no_interrupt_left_over: u64,
        bid_block_delay_left_over_ms: Option<u64>,
        bid_block_signature_pool: Option<rayon::ThreadPool>,
    ) -> Self {
        Self {
            client,
            parlia,
            pool,
            validator_address,
            chain_spec,
            snapshot_provider,
            gas_target,
            best_bid_to_run: Arc::new(RwLock::new(HashMap::new())),
            simulating_bid: Arc::new(RwLock::new(HashMap::new())),
            best_bid: Arc::new(RwLock::new(HashMap::new())),
            best_bid_block: Arc::new(RwLock::new(HashMap::new())),
            pending_bid: Arc::new(RwLock::new(HashMap::new())),
            min_gas_price: U256::from(get_global_mining_config().map_or_else(
                || MiningConfig::default().get_min_gas_tip(),
                MiningConfig::get_min_gas_tip,
            )),
            mev_metrics: crate::metrics::BscMevMetrics::default(),
            validator_commission,
            greedy_merge,
            no_interrupt_left_over,
            bid_block_delay_left_over_ms,
            bid_block_signature_pool,
            interrupt_counts: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn validate_bid_gas_price(&self, gas_fee: U256, gas_used: u64) -> Result<(), ()> {
        if gas_used != 0 {
            let bid_gas_price = gas_fee / U256::from(gas_used);
            // Read at simulation time so miner_setGasPrice also applies to legacy bids.
            let min_gas_price =
                crate::shared::get_miner_gas_tip().map(U256::from).unwrap_or(self.min_gas_price);
            if bid_gas_price < min_gas_price {
                debug!(
                    "bid gas price is lower than min gas price, bid:{}, min:{}",
                    bid_gas_price, min_gas_price
                );
                return Err(());
            }
        }
        Ok(())
    }

    pub fn check_pending_bid(&self, block_number: u64, builder: Address, bid_hash: B256) -> bool {
        let key = format!("{}-{}-{}", block_number, builder, bid_hash);
        let pending_bid = self.pending_bid.read();
        if let Some(exist) = pending_bid.get(&key) {
            if *exist > 0 {
                return false;
            }
        }
        true
    }

    pub fn add_pending_bid(&self, block_number: u64, builder: Address, bid_hash: B256) {
        let key = format!("{}-{}-{}", block_number, builder, bid_hash);
        self.pending_bid.write().insert(key, 1);
        self.mev_metrics.pending_bids.increment(1);
    }

    pub(crate) fn commit_new_bid(&self, bid: Bid) -> Result<Option<BidRuntime<Pool>>, String> {
        if !self.check_pending_bid(bid.block_number, bid.builder, bid.bid_hash) {
            return Err("bid already exists".into());
        }
        self.add_pending_bid(bid.block_number, bid.builder, bid.bid_hash);
        self.commit_bid_inner(bid)
    }

    // Admission shared by new bids and the post-simulation recommit probe (go-bsc
    // newBidLoop). The probe re-enters with a bid that is already in pending_bid, so
    // it must skip commit_new_bid's dedup — go-bsc has no dedup on the newBidCh path.
    pub(crate) fn commit_bid_inner(&self, bid: Bid) -> Result<Option<BidRuntime<Pool>>, String> {
        let latest = self.client.best_block_number().map_err(|error| error.to_string())?;
        if bid.block_number <= latest {
            return Err(format!(
                "bid is discarded, stale block number: {}, latest block: {latest}",
                bid.block_number
            ));
        }

        let parent_hash = bid.parent_hash;
        let parent_header = self
            .client
            .header(parent_hash)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("parent header unavailable: {parent_hash}"))?;
        let parent_header = SealedHeader::new(parent_header, parent_hash);
        let parent_snapshot = self
            .snapshot_provider
            .snapshot_by_hash(&parent_hash)
            .ok_or_else(|| format!("parent snapshot unavailable: {parent_hash}"))?;
        let mut mining_ctx = MiningContext {
            parent_snapshot: Arc::new(parent_snapshot),
            parent_header: parent_header.clone(),
            header: None,
            is_inturn: true,
            cached_reads: None,
            block_timestamp_ms: 0,
            end_mining_timestamp_ms: 0,
            startup_timing: None,
        };
        let attributes = prepare_new_attributes(
            &mut mining_ctx,
            self.parlia.clone(),
            &parent_header,
            self.validator_address,
        );

        let mut runtime = self.new_bid_runtime(&bid, attributes.clone(), mining_ctx.clone())?;
        // Amsterdam reserves the payment transaction's declared gas during simulation.
        if !self.chain_spec.is_bsc_amsterdam_active(parent_header.number + 1, attributes.timestamp) {
            self.validate_legacy_bid_gas(&runtime)?;
        }
        // A same-height reorg can put the canonical head on the other side of a fork.
        // Apply both caps using the parent identified by the bid.
        let cap = if self
            .chain_spec
            .is_bsc_amsterdam_active(parent_header.number, parent_header.timestamp)
        {
            u32::MAX as u64
        } else if BscHardforks::is_osaka_active_at_timestamp(
            self.chain_spec.as_ref(),
            parent_header.number,
            parent_header.timestamp,
        ) {
            MAX_TX_GAS_LIMIT_OSAKA
        } else {
            u64::MAX
        };
        if let Some(gas) = bid.txs.iter().map(Transaction::gas_limit).find(|gas| *gas > cap) {
            return Err(format!(
                "bid rejected: transaction gas limit too high (cap: {cap}, tx: {gas})"
            ));
        }

        let best_bid_opt = self.best_bid_to_run.read().get(&parent_hash).cloned();
        if let Some(best_bid) = best_bid_opt {
            let best_bid_runtime =
                self.new_bid_runtime(&best_bid, attributes, mining_ctx.clone())?;
            if runtime.is_expected_better_than(&best_bid_runtime) {
                debug!(
                    "new bid has better expectedBlockReward builder:{}, bid_hash:{}",
                    runtime.bid.builder, runtime.bid.bid_hash,
                );
            } else if !best_bid.is_committed() {
                runtime = best_bid_runtime;
                debug!("discard new bid and to simulate the non-committed bestBidToRun builder:{}, bid_hash:{}", runtime.bid.builder, runtime.bid.bid_hash);
            } else {
                debug!(
                    "new bid will be discarded builder:{}, bid_hash:{}",
                    runtime.bid.builder, runtime.bid.bid_hash,
                );
                return Ok(None);
            }
        }

        self.best_bid_to_run.write().insert(parent_hash, runtime.bid.clone());
        if self.is_simulating(parent_hash) {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            if !can_be_interrupted(
                mining_ctx.block_timestamp_ms,
                now_ms,
                self.no_interrupt_left_over,
            ) {
                // Keep the better bid parked for the post-simulation recommit probe.
                if bid.bid_hash == runtime.bid.bid_hash {
                    let left_ms = i128::from(mining_ctx.block_timestamp_ms) - i128::from(now_ms);
                    return Err(format!("bid is pending as no enough time to interrupt, left:{left_ms}, NoInterruptLeftOver:{}", self.no_interrupt_left_over));
                }
                return Ok(None);
            }
            self.record_interrupt(parent_hash, bid.block_number);
        }
        Ok(Some(self.commit_bid(5, runtime)))
    }

    /// Records that an in-flight simulation building on `parent_hash` was preempted by a
    /// higher-value bid. Bumps the process-wide counter (the thrash-ratio denominator) and the
    /// per-block tally that [`Self::take_interrupt_count`] reports at seal time.
    fn record_interrupt(&self, parent_hash: B256, block_number: u64) {
        self.mev_metrics.bid_interrupt_total.increment(1);
        record_interrupt_tally(&mut self.interrupt_counts.write(), parent_hash, block_number);
    }

    /// Number of simulations preempted while building on `parent_hash`, **consuming** the tally.
    /// The seal path adds this to `bid_interrupt_wasted_total` when the sealed block turned out not
    /// to come from a bid, so the count is a weight and not just a yes/no. Taking the tally means a
    /// second build attempt at the same height cannot double-count. Sole reader — a future second
    /// caller would observe 0, so peek separately rather than calling this twice.
    pub fn take_interrupt_count(&self, parent_hash: B256) -> u64 {
        self.interrupt_counts.write().remove(&parent_hash).map_or(0, |tally| tally.count)
    }

    /// Whether a simulation for `parent_hash` is still running right now. Sampled by the payload
    /// job at bid-collection time to tell a wasted interrupt whose replacement was simply *too
    /// late* from one whose replacement did finish but lost on merit — only the former indicts
    /// `no_interrupt_left_over`.
    ///
    /// Relies on `simulating_bid` being a true in-flight registry: inserted before
    /// `simulate_bid_inner` and removed on every exit path, aborts included.
    pub fn is_simulating(&self, parent_hash: B256) -> bool {
        self.simulating_bid.read().contains_key(&parent_hash)
    }

    pub fn clear(&self, block_number: u64) {
        let clear_threshold = 5; //todo: config
        let min_block_number = block_number.saturating_sub(clear_threshold);

        // Clear old bids from best_bid_to_run, simulating_bid, and best_bid
        self.best_bid_to_run.write().retain(|_, bid| bid.block_number >= min_block_number);
        self.simulating_bid.write().retain(|_, bid| bid.block_number >= min_block_number);
        self.best_bid.write().retain(|_, bid| bid.bid.block_number >= min_block_number);

        // Clear old BEP-675 BidBlocks (go-bsc `clearLoop` prunes `bestBidBlock[parentHash]` the
        // same way). Without this, every parent hash that ever received an admitted BidBlock keeps
        // its full sealed block — including blob data — in memory forever.
        retain_recent_bid_blocks(&mut self.best_bid_block.write(), min_block_number);

        // Same for the preempted-simulation tallies: without pruning, every parent hash that ever
        // saw an interrupt is retained for the process's lifetime.
        retain_recent_interrupt_tallies(&mut self.interrupt_counts.write(), min_block_number);

        // Clear old pending bids by parsing block_number from key prefix
        // Key format: "{block_number}-{builder}-{bid_hash}"
        self.pending_bid.write().retain(|key, _| {
            // Parse block_number from the key (first part before '-')
            if let Some(block_num_str) = key.split('-').next() {
                if let Ok(bid_block_number) = block_num_str.parse::<u64>() {
                    // Keep only if block_number >= min_block_number
                    return bid_block_number >= min_block_number;
                }
            }
            // If parsing fails, keep the entry (safe default)
            true
        });
        self.mev_metrics.pending_bids.set(self.pending_bid.read().len() as f64);
    }

    fn new_bid_runtime(
        &self,
        bid: &Bid,
        attributes: EthPayloadAttributes,
        mining_ctx: MiningContext,
    ) -> Result<BidRuntime<Pool>, String> {
        let mut runtime = BidRuntime::new(
            bid.clone(),
            self.pool.clone(),
            BscEvmConfig::new(self.chain_spec.clone()),
            attributes,
            self.chain_spec.clone(),
            mining_ctx,
            EthereumBuilderConfig::new().with_gas_limit(self.gas_target.load(Ordering::Relaxed)),
        );
        let expected_block_reward = bid.gas_fee;
        let mut expected_validator_reward =
            expected_block_reward * U256::from(self.validator_commission);
        expected_validator_reward /= U256::from(10000u64);
        if expected_validator_reward < bid.builder_fee {
            debug!("BidSimulator: invalid bid, builder fee exceeds validator reward, ignore expected_validator_reward:{} builder_fee:{}", expected_validator_reward, bid.builder_fee);
            return Err(format!(
                "validator reward is less than 0, value: -{}, commissionConfig: {}",
                bid.builder_fee - expected_validator_reward,
                self.validator_commission
            ));
        }
        expected_validator_reward -= bid.builder_fee;
        runtime.expected_block_reward = expected_block_reward;
        runtime.expected_validator_reward = expected_validator_reward;
        Ok(runtime)
    }

    fn commit_bid(
        &self,
        reason: u32,
        mut bid_runtime: BidRuntime<Pool, BscEvmConfig>,
    ) -> BidRuntime<Pool, BscEvmConfig> {
        debug!("bid committed reason:{}, bid hash:{}", reason, bid_runtime.bid.bid_hash);
        bid_runtime.bid.committed = true;
        // go-bsc shares one *types.Bid between bestBidToRun and the dispatched runtime,
        // so Commit() marks both. Our map holds a clone inserted before this call —
        // mark it too, or best_bid_to_run never reads as committed and admission would
        // re-simulate an already-dispatched bid instead of discarding the newcomer.
        if let Some(existing) = self.best_bid_to_run.write().get_mut(&bid_runtime.bid.parent_hash) {
            if existing.bid_hash == bid_runtime.bid.bid_hash {
                existing.committed = true;
            }
        }

        bid_runtime
    }

    // Register before the worker handles another admission, even if the blocking task has
    // not started yet. Each run, including a recommit, gets its own interruption flag.
    pub(crate) fn start_simulation(&self, runtime: &mut BidRuntime<Pool>) {
        runtime.bid.interrupt_flag = Arc::new(AtomicBool::new(false));
        self.simulating_bid.write().insert(runtime.bid.parent_hash, runtime.bid.clone());
    }

    // sim_bid commit tx and set best bid (go-bsc simBid). On a clean simulation this
    // returns the best bid for the admission worker to reconsider when its queue is empty.
    pub(crate) fn bid_simulate(
        &self,
        mut bid_runtime: BidRuntime<Pool, BscEvmConfig>,
    ) -> Option<Bid> {
        // Track simulation start time
        let sim_start = std::time::Instant::now();
        let is_first_bid = self.best_bid.read().is_empty();
        let parent_hash = bid_runtime.bid.parent_hash;

        // Count every started simulation regardless of
        // how it exits — the denominator for the interrupt-thrash ratio must include aborted runs,
        // which `bid_simulation_duration_seconds` below deliberately excludes.
        self.mev_metrics.bid_simulation_started_total.increment(1);
        let outcome = self.simulate_bid_inner(&mut bid_runtime);

        // go-bsc simBid runs all of this in a defer so it covers every exit path.
        // Previously the early error returns skipped it, leaving a phantom in-flight
        // simulation that parked incoming bids until clear() pruned it blocks later.
        self.simulating_bid.write().remove(&parent_hash);
        bid_runtime.finished.store(true, Ordering::Relaxed);
        let success = matches!(outcome, Ok(true));
        if !success {
            // go-bsc DelBestBidToRun: hash-matched, so aborting this bid can't evict a
            // newer bid parked in best_bid_to_run while this one was simulating.
            let mut to_run = self.best_bid_to_run.write();
            if to_run.get(&parent_hash).is_some_and(|b| b.bid_hash == bid_runtime.bid.bid_hash) {
                to_run.remove(&parent_hash);
            }
        }

        // Aborted simulations keep their site-specific debug logs; metrics and the
        // recommit probe only apply to simulations that ran to completion.
        if let Err(failure) = outcome {
            if let SimulationFailure::Issue(message) = failure {
                if !bid_runtime.bid.interrupt_flag.load(Ordering::Relaxed) {
                    if let Some(builders) = crate::shared::get_builder_whitelist() {
                        builders.report_issue(
                            self.validator_address,
                            bid_runtime.bid.builder,
                            bid_runtime.bid.bid_hash,
                            message,
                        );
                    }
                }
            }
            return None;
        }

        // Update metrics after simulation
        let sim_duration = sim_start.elapsed().as_secs_f64();
        self.mev_metrics.bid_simulation_duration_seconds.record(sim_duration);

        if is_first_bid {
            self.mev_metrics.first_bid_simulation_seconds.record(sim_duration);
        }

        if success {
            self.mev_metrics.valid_bids_total.increment(1);

            // Update best bid gas used (in MGas)
            let gas_used_mgas = bid_runtime.gas_used as f64 / 1_000_000.0;
            self.mev_metrics.best_bid_gas_used_mgas.set(gas_used_mgas);

            // Calculate simulation speed (MGas/s)
            if sim_duration > 0.0 {
                let mgasps = gas_used_mgas / sim_duration;
                self.mev_metrics.bid_simulation_speed_mgasps.set(mgasps);
            }
        } else {
            self.mev_metrics.invalid_bids_total.increment(1);
        }

        debug!("bidSimulator: sim_bid finished, block number:{}, parent hash:{}, builder:{}, bid hash:{}, gas used:{}, gas fee:{}, success:{}",
         bid_runtime.bid.block_number,
         bid_runtime.bid.parent_hash,
         bid_runtime.bid.builder,
         bid_runtime.bid.bid_hash,
         bid_runtime.gas_used,
         bid_runtime.gas_fee,
         success,
        );

        // go-bsc simBid defer: after a clean simulation, re-commit the best simulated
        // bid ("recommit probe") when no new bids are queued. The probe re-runs
        // admission, which does one of two things: if a better bid was parked
        // non-committed in best_bid_to_run while this one simulated (no-interrupt
        // window), the probe loses the expected-reward comparison and the parked bid
        // finally gets simulated; otherwise (is_expected_better_than is >=, matching
        // go-bsc) the probe wins against itself and the best bid is re-simulated,
        // deliberately re-running greedy merge over the current mempool. The
        // no-time-left guard in simulate_bid_inner is what terminates this loop at
        // DELAY_LEFT_OVER before the seal deadline.
        self.best_bid.read().get(&parent_hash).map(|rt| rt.bid.clone())
    }

    /// Use the same candidate limit and fork-dependent reservations at admission and simulation.
    fn validate_legacy_bid_gas(&self, runtime: &BidRuntime<Pool>) -> Result<u64, String> {
        let parent = &runtime.parent_header;
        let gas_limit = runtime.builder_config.gas_limit(parent.gas_limit);
        let system_txs_gas = self.parlia.estimate_gas_reserved_for_system_txs(
            Some(parent.timestamp),
            parent.number + 1,
            runtime.attributes.timestamp,
            runtime.mining_ctx.is_inturn,
        );
        legacy_bid_gas_limit(gas_limit, system_txs_gas, runtime.bid.gas_used).ok_or_else(|| {
            format!(
                "bid rejected: insufficient gas for bid and reserved transactions \
                 (gas_limit: {gas_limit}, system_txs_gas: {system_txs_gas}, \
                 pay_bid_tx_gas: {PAY_BID_TX_GAS_LIMIT}, bid_gas_used: {})",
                runtime.bid.gas_used,
            )
        })
    }

    fn simulate_bid_inner(
        &self,
        bid_runtime: &mut BidRuntime<Pool, BscEvmConfig>,
    ) -> Result<bool, SimulationFailure> {
        let parent_hash = bid_runtime.bid.parent_hash;
        let mut success = false;

        // go-bsc simBid aborts with errNoTimeLeft when engine.Delay(header, delayLeftOver)
        // has run out. Without this, a bid dispatched near the seal deadline (or one that
        // sat queued behind another simulation — the simulate loop is sequential) starts a
        // simulation that can't finish before sealing, and delays viable bids for the next
        // block queued behind it. We reserve DELAY_LEFT_OVER (120ms) rather than go-bsc's
        // delayLeftOver (15ms) because that is this codebase's finalize reserve: with less
        // than that remaining, sealing is already under way and no result can land in time.
        if let Some(header) = bid_runtime.mining_ctx.header.as_ref() {
            let delay_ms = self.parlia.delay_for_bid_simulation(
                &bid_runtime.mining_ctx.parent_snapshot,
                header,
                DELAY_LEFT_OVER,
            );
            if delay_ms == 0 {
                debug!(
                    "bidSimulator: abort simulation, no time left, block number:{}, bid hash:{}",
                    bid_runtime.bid.block_number, bid_runtime.bid.bid_hash,
                );
                return Err(SimulationFailure::NoTimeLeft);
            }
        }

        let mut txs_except_last = bid_runtime.bid.txs.clone();
        let pay_bid_tx = txs_except_last.pop();

        let state_provider = match self.client.state_by_block_hash(bid_runtime.parent_header.hash())
        {
            Ok(provider) => provider,
            Err(e) => {
                debug!("Failed to get state provider by block hash: {:?}", e);
                return Err(SimulationFailure::Issue(
                    "State unavailable for bid simulation".into(),
                ));
            }
        };
        let sp_db = StateProviderDatabase::new(EvmStateProviderAdapter(&state_provider));
        let mut db = State::builder().with_database(sp_db).with_bundle_update().build();

        // Clone necessary fields to avoid borrow conflicts
        let evm_config = bid_runtime.evm_config.clone();
        let parent_header = bid_runtime.parent_header.clone();
        let attributes = bid_runtime.attributes.clone();
        let builder_config = bid_runtime.builder_config.clone();
        let gas_limit = builder_config.gas_limit(parent_header.gas_limit);
        let system_txs_gas = self.parlia.estimate_gas_reserved_for_system_txs(
            Some(parent_header.timestamp),
            parent_header.number + 1,
            attributes.timestamp,
            bid_runtime.mining_ctx.is_inturn,
        );
        let amsterdam =
            self.chain_spec.is_bsc_amsterdam_active(parent_header.number + 1, attributes.timestamp);
        if self.chain_spec.is_bsc_amsterdam_transition(
            parent_header.number,
            parent_header.timestamp,
            attributes.timestamp,
        ) {
            debug!("builder bids disabled on Amsterdam activation block");
            return Err(SimulationFailure::Issue("Builder bids disabled on Amsterdam activation block".into()));
        }
        let system_ceiling = gas_limit.checked_sub(system_txs_gas).ok_or_else(|| {
            SimulationFailure::Issue("Insufficient gas for system transactions".into())
        })?;
        let mut block_gas_limit = if amsterdam {
            ProducerGasLimits::reserve_payment(
                system_ceiling,
                pay_bid_tx.as_ref().map_or(0, Transaction::gas_limit),
                MAX_TX_GAS_LIMIT_OSAKA,
            )
            .ok_or_else(|| SimulationFailure::Issue("Insufficient gas for bid payment".into()))?
        } else {
            self.validate_legacy_bid_gas(bid_runtime).map_err(SimulationFailure::Issue)?.into()
        };

        // Sinks transport current_validators / turn_length from the builder so that
        // pick_best_payload() can write to VALIDATOR_CACHE / TURN_LENGTH_CACHE with the
        // definitive block hash after finalize_new_header() runs.
        let bid_validator_cache_sink: ValidatorCacheSink = Arc::new(Mutex::new(None));
        let bid_turn_length_sink: Arc<Mutex<Option<u8>>> = Arc::new(Mutex::new(None));

        let mut builder = match evm_config
            .builder_for_next_block(
                &mut db,
                &parent_header,
                BscNextBlockEnvAttributes {
                    inner: NextBlockEnvAttributes {
                        timestamp: attributes.timestamp,
                        suggested_fee_recipient: attributes.suggested_fee_recipient,
                        prev_randao: attributes.prev_randao,
                        gas_limit,
                        parent_beacon_block_root: attributes.parent_beacon_block_root,
                        withdrawals: attributes
                            .withdrawals
                            .as_ref()
                            .map(|w| Withdrawals::new(w.clone())),
                        extra_data: builder_config.extra_data.clone(),
                        slot_number: None,
                    },
                    // MEV bid simulation reproduces the block this validator would seal, so
                    // it must run the full Parlia finalization the miner runs — unlike
                    // `eth_simulateV1`, which is a caller-facing hypothetical.
                    mode: BscExecutionMode::BidSimulation,
                    // Same remainder the miner would seal into mix_hash for this slot.
                    milli_remainder: bid_runtime.mining_ctx.block_timestamp_ms % 1000,
                    validator_cache_sink: Some(bid_validator_cache_sink.clone()),
                    turn_length_sink: Some(bid_turn_length_sink.clone()),
                    // Bid simulation does not run alongside a sparse-trie task —
                    // builder will fall through to state_root_with_updates.
                    state_root_precomputed_sink: None,
                    trie_handle: None,
                    state_root_deadline_ms: None,
                    build_control: None,
                    finish_diagnostics: None,
                },
            )
            .map_err(PayloadBuilderError::other)
        {
            Ok(builder) => builder,
            Err(e) => {
                debug!("Failed to create builder for next block: {:?}", e);
                return Err(SimulationFailure::Issue("Could not create block builder".into()));
            }
        };
        // todo: prefetch transactions
        if let Err(e) = builder.apply_pre_execution_changes().map_err(PayloadBuilderError::other) {
            debug!("Failed to apply pre-execution changes: {:?}", e);
            return Err(SimulationFailure::Issue("Failed to apply pre-execution changes".into()));
        }

        // First commit: bid transactions
        if let Err(e) =
            bid_runtime.commit_transaction(txs_except_last.clone(), &mut builder, block_gas_limit)
        {
            debug!("Failed to commit bid transactions: {:?}", e);
            return Err(SimulationFailure::Issue(format!(
                "Failed to commit bid transactions: {e}"
            )));
        }

        // go-bsc simBid re-checks engine.Delay after committing the bid txs
        // (errNoTimeLeft): executing them may have consumed the remaining window.
        if let Some(header) = bid_runtime.mining_ctx.header.as_ref() {
            if self.parlia.delay_for_bid_simulation(
                &bid_runtime.mining_ctx.parent_snapshot,
                header,
                DELAY_LEFT_OVER,
            ) == 0
            {
                debug!(
                    "bidSimulator: no time left after committing bid txs, bid hash:{}",
                    bid_runtime.bid.bid_hash,
                );
                return Err(SimulationFailure::NoTimeLeft);
            }
        }

        if let Err(e) =
            bid_runtime.pack_reward(self.validator_commission, bid_runtime.system_balance)
        {
            debug!("Failed to pack reward: {:?}", e);
            return Err(SimulationFailure::Issue(format!("Failed to pack reward: {e}")));
        }
        if !bid_runtime.valid_reward() {
            debug!("bidSimulator: invalid bid, ignore");
            return Err(SimulationFailure::Issue("Invalid bid reward".into()));
        }

        self.validate_bid_gas_price(bid_runtime.gas_fee, bid_runtime.gas_used)
            .map_err(|()| SimulationFailure::Issue("Bid gas price below minimum".into()))?;

        // if enable greedy merge, fill bid env with transactions from mempool
        if self.greedy_merge {
            let ending_bids_extra = 20;
            let min_time_left_for_ending_bids = DELAY_LEFT_OVER + ending_bids_extra;
            let Some(header) = bid_runtime.mining_ctx.header.as_ref() else {
                debug!("bidSimulator: no header in the mining context, skipping bid");
                return Err(SimulationFailure::Issue("Missing mining header".into()));
            };
            let delay_ms = self.parlia.delay_for_bid_simulation(
                &bid_runtime.mining_ctx.parent_snapshot,
                header,
                min_time_left_for_ending_bids,
            );
            if delay_ms > 0 {
                // Track greedy merge execution time
                let greedy_merge_start = std::time::Instant::now();

                if let Err(e) = bid_runtime.fill_tx_from_pool(
                    &mut builder,
                    txs_except_last,
                    block_gas_limit,
                    delay_ms,
                ) {
                    debug!("Failed to commit tx pool transactions: {:?}", e);
                    return Err(SimulationFailure::Issue(
                        "Failed to commit pool transactions".into(),
                    ));
                }
                if let Err(e) =
                    bid_runtime.pack_reward(self.validator_commission, bid_runtime.system_balance)
                {
                    debug!("Failed to pack reward: {:?}", e);
                    return Err(SimulationFailure::Issue(format!("Failed to pack reward: {e}")));
                }

                // Record greedy merge duration
                let greedy_merge_duration = greedy_merge_start.elapsed().as_secs_f64();
                self.mev_metrics.greedy_merge_duration_seconds.record(greedy_merge_duration);
                debug!(
                    "bidSimulator: greedy merge completed in {:.3}s, block_number: {}",
                    greedy_merge_duration, bid_runtime.bid.block_number
                );
            }
        }

        // Second commit: pay bid transaction (gas limit already includes space for this)
        if let Some(pay_bid_tx) = pay_bid_tx {
            block_gas_limit = system_ceiling.into();
            let pay_bid_txs = vec![pay_bid_tx];
            if let Err(e) =
                bid_runtime.commit_transaction(pay_bid_txs, &mut builder, block_gas_limit)
            {
                debug!("Failed to commit pay bid transaction: {:?}", e);
                return Err(SimulationFailure::Issue(format!(
                    "Failed to commit payment transaction: {e}"
                )));
            }
        } else {
            debug!("No pay bid transaction found, skipping bid");
            return Err(SimulationFailure::Issue("Missing payment transaction".into()));
        }

        // Finish the builder. Bid simulation does not run alongside a sparse-trie task —
        // no precomputed root, so the builder falls through to state_root_with_updates.
        let out = match builder.finish(&state_provider, None).map_err(PayloadBuilderError::other) {
            Ok(outcome) => outcome,
            Err(e) => {
                debug!("Failed to finish builder: {:?}", e);
                return Err(SimulationFailure::Issue("Failed to finalize simulated block".into()));
            }
        };
        let BlockBuilderOutcome {
            execution_result,
            hashed_state,
            trie_updates,
            block,
            block_access_list,
        } = out;
        let mut sealed_block = Arc::new(block.sealed_block().clone());

        // Check if any un_revertible transaction failed
        // Receipts and transactions are in the same order, so we can zip them together
        let transactions: Vec<_> = sealed_block.body().transactions().collect();
        for (receipt, tx) in execution_result.receipts.iter().zip(transactions.iter()) {
            let tx_hash = *tx.hash();
            // Check if this is an un_revertible transaction that failed
            if !receipt.success && bid_runtime.un_revertible_set.contains(&tx_hash) {
                debug!(
                    "bidSimulator: un_revertible transaction failed, rejecting bid. tx_hash: {:?}, bid_hash: {:?}, block_number: {}",
                    tx_hash,
                    bid_runtime.bid.bid_hash,
                    bid_runtime.bid.block_number
                );
                return Err(SimulationFailure::Issue(format!(
                    "Non-revertible transaction failed: {tx_hash}"
                )));
            }
        }

        // Update block_hash for all blob sidecars and insert into pool's blob store
        let block_hash = sealed_block.hash();
        for sidecar in bid_runtime.blob_sidecars.iter_mut() {
            sidecar.block_hash = block_hash;
        }

        let mut plain = sealed_block.clone_block();
        plain.body.sidecars = if bid_runtime.blob_sidecars.is_empty() {
            None
        } else {
            Some(bid_runtime.blob_sidecars.clone())
        };
        sealed_block = Arc::new(plain.into());

        let requests = execution_result.requests.clone();
        let execution_outcome =
            BlockExecutionOutput { state: db.take_bundle(), result: execution_result };
        let executed_block = BuiltPayloadExecutedBlock {
            recovered_block: Arc::new(block.clone()),
            execution_output: Arc::new(execution_outcome),
            hashed_state: Arc::new(hashed_state),
            trie_updates: Arc::new(trie_updates),
        };

        // Read validator/turn-length data transported via sinks from the now-consumed builder.
        let pending_validators = bid_validator_cache_sink.lock().unwrap().take();
        let pending_turn_length = bid_turn_length_sink.lock().unwrap().take();

        bid_runtime.bsc_payload = Some(BscBuiltPayload {
            block_access_list: block_access_list.map(|bal| bal.split().1),
            diagnostics: None,
            block: sealed_block.clone(),
            fees: bid_runtime.gas_fee,
            requests: Some(requests),
            build_kind: crate::node::engine::BuildKind::NormalAttempt,
            exec_duration: std::time::Duration::ZERO,
            trie_root_duration: std::time::Duration::ZERO,
            executed_block,
            pending_validators,
            pending_turn_length,
            bid_builder: Some(bid_runtime.bid.builder),
        });

        // Acquire write lock to update best_bid
        {
            let mut best_bid_map = self.best_bid.write();
            let best_bid = best_bid_map.get(&parent_hash);
            if let Some(best_bid) = best_bid {
                if best_bid.packed_block_reward < bid_runtime.packed_block_reward {
                    best_bid_map.insert(parent_hash, bid_runtime.clone());
                    success = true;
                } else {
                    debug!("current best bid is better than new bid, ignore");
                }
            } else {
                best_bid_map.insert(parent_hash, bid_runtime.clone());
                success = true;
            }
        }

        Ok(success)
    }

    /// Get the best bid for a given parent hash
    pub fn get_best_bid(&self, parent_hash: B256) -> Option<BidRuntime<Pool, BscEvmConfig>> {
        self.best_bid.read().get(&parent_hash).cloned()
    }

    /// Store an RPC-validated BidBlock without signing or sealing it. The head may have advanced
    /// while this request was queued, so recheck its height before admitting it to the store.
    pub(crate) fn commit_bid_block(&self, decoded: DecodedBidBlock) -> Result<(), String> {
        let parent_hash = decoded.parent_hash();
        let bid_hash = decoded.hash();
        let block_number = decoded.block_number();
        let gas_fee = decoded.gas_fee;
        let head_number = self.client.best_block_number().map_err(|error| error.to_string())?;
        if block_number <= head_number {
            return Err(format!(
                "BidBlock is discarded, stale block number: {block_number}, latest block: {head_number}, builder={}, bidHash={bid_hash}",
                decoded.builder,
            ));
        }
        store_best_bid_block(&mut self.best_bid_block.write(), decoded)?;
        debug!("BidBlock stored: parentHash={parent_hash}, blockNumber={block_number}, gasFee={gas_fee}, replace=true, bidHash={bid_hash}");
        Ok(())
    }

    /// Read the candidate without copying its transactions or sidecars under the store lock.
    pub fn best_bid_block(&self, parent_hash: B256) -> Option<Arc<DecodedBidBlock>> {
        self.best_bid_block.read().get(&parent_hash).cloned()
    }
}

#[derive(Clone)]
pub struct BidRuntime<Pool, EvmConfig = BscEvmConfig> {
    pub bid: Bid,
    pub parent_snapshot: Arc<Snapshot>,
    pub mining_ctx: MiningContext,
    expected_block_reward: U256,
    expected_validator_reward: U256,
    packed_block_reward: U256,
    packed_validator_reward: U256,

    finished: Arc<AtomicBool>,
    pool: Pool,
    evm_config: EvmConfig,
    parent_header: SealedHeader,
    attributes: EthPayloadAttributes,
    builder_config: EthereumBuilderConfig,
    chain_spec: Arc<BscChainSpec>,
    pub bsc_payload: Option<BscBuiltPayload>,

    gas_used: u64,
    gas_fee: U256,
    system_balance: U256,
    blob_sidecars: Vec<BscBlobTransactionSidecar>,
    block_blob_count: u64,
    un_revertible_set: std::collections::HashSet<B256>,
}

impl<Pool, EvmConfig> BidRuntime<Pool, EvmConfig>
where
    Pool: reth::transaction_pool::TransactionPool<
            Transaction: reth::transaction_pool::PoolTransaction<Consensus = TransactionSigned>,
        > + Clone
        + 'static,
    EvmConfig: ConfigureEvm<NextBlockEnvCtx = BscNextBlockEnvAttributes> + 'static,
    <EvmConfig as ConfigureEvm>::Primitives: reth_primitives_traits::NodePrimitives<
        BlockHeader = alloy_consensus::Header,
        SignedTx = alloy_consensus::EthereumTxEnvelope<alloy_consensus::TxEip4844>,
        Block = crate::node::primitives::BscBlock,
    >,
{
    fn new(
        bid: Bid,
        pool: Pool,
        evm_config: EvmConfig,
        attributes: EthPayloadAttributes,
        chain_spec: Arc<BscChainSpec>,
        mining_ctx: MiningContext,
        builder_config: EthereumBuilderConfig,
    ) -> Self {
        // Convert un_revertible array to HashSet for fast lookup
        let un_revertible_set: std::collections::HashSet<B256> =
            bid.un_revertible.iter().copied().collect();

        Self {
            bid,
            pool,
            evm_config,
            builder_config,
            bsc_payload: None,
            expected_block_reward: U256::ZERO,
            expected_validator_reward: U256::ZERO,
            packed_block_reward: U256::ZERO,
            packed_validator_reward: U256::ZERO,
            parent_header: mining_ctx.parent_header.clone(),
            attributes,
            gas_used: 0,
            gas_fee: U256::ZERO,
            system_balance: U256::ZERO,
            block_blob_count: 0,
            finished: Arc::new(AtomicBool::new(false)),
            chain_spec,
            blob_sidecars: Vec::new(),
            parent_snapshot: mining_ctx.parent_snapshot.clone(),
            mining_ctx,
            un_revertible_set,
        }
    }

    fn is_expected_better_than(&self, ohter: &BidRuntime<Pool, EvmConfig>) -> bool {
        self.expected_block_reward >= ohter.expected_block_reward &&
            self.expected_validator_reward >= ohter.expected_validator_reward
    }

    fn commit_transaction<B>(
        &mut self,
        bid_txs: Vec<TransactionSigned>,
        builder: &mut B,
        block_gas_limit: ProducerGasLimits,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    where
        B: BlockBuilder,
        B::Executor: LaneAdmission,
        B::Primitives: reth_primitives_traits::NodePrimitives<SignedTx = TransactionSigned>,
    {
        let recovered_txs: Result<Vec<_>, _> =
            bid_txs.into_iter().map(|tx| tx.try_into_recovered()).collect();

        let recovered_txs = match recovered_txs {
            Ok(txs) => txs,
            Err(err) => {
                debug!("Failed to recover transaction signature: {:?}", err);
                return Err("Failed to recover transaction signature".into());
            }
        };
        self.commit_transaction_recovered(recovered_txs, builder, block_gas_limit, false, 0)
    }

    fn commit_transaction_recovered<B>(
        &mut self,
        recovered_txs: Vec<reth_primitives_traits::Recovered<TransactionSigned>>,
        builder: &mut B,
        block_gas_limit: ProducerGasLimits,
        from_pool: bool,
        delay_ms: u64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    where
        B: BlockBuilder,
        B::Executor: LaneAdmission,
        B::Primitives: reth_primitives_traits::NodePrimitives<SignedTx = TransactionSigned>,
    {
        // Validate the entire builder prefix before executing any of it. This
        // also protects callers that construct a Bid without going through RPC.
        if !from_pool {
            for tx in &recovered_txs {
                validate_bid_blob_sidecar(tx, self.bid.blob_sidecars.get(tx.hash()))?;
            }
        }
        let base_fee: u64 = builder.evm().block().basefee();
        let min_gas_tip = crate::node::pool::tip::current_tip_floor();
        let blob_params = self.chain_spec.blob_params_at_timestamp(self.attributes.timestamp);
        let header = self.mining_ctx.header.as_ref().ok_or("no header in the mining context")?;
        let min_tx_gas = if self.chain_spec.is_bsc_amsterdam_active(header.number, header.timestamp)
        {
            revm::primitives::eip2780::TX_BASE_COST
        } else {
            TX_GAS
        };
        let blob_eligible =
            is_blob_eligible_block(&self.chain_spec, header.number, header.timestamp);
        let mut max_blob_count =
            blob_params.as_ref().map(|params| params.max_blob_count).unwrap_or_default();
        if !blob_eligible {
            max_blob_count = 0;
        }

        let start_time = std::time::Instant::now();
        let delay_duration = std::time::Duration::from_millis(delay_ms);

        // Like go-bsc's Pop: skip descendants of a blocked transaction, but not of a stale nonce.
        let mut skipped_senders = std::collections::HashSet::new();

        for (index, recovered_tx) in recovered_txs.into_iter().enumerate() {
            let signer = recovered_tx.signer();
            if from_pool {
                let elapsed = start_time.elapsed();
                if elapsed >= delay_duration {
                    trace!("Time limit reached ({}ms), processed {} transactions", delay_ms, index);
                    break;
                }
                if builder.executor().pool_gas_available(block_gas_limit) < min_tx_gas {
                    trace!(min_tx_gas, "insufficient gas for another pool transaction");
                    break;
                }
                if skipped_senders.contains(&signer) {
                    continue;
                }
            }
            // Check interrupt flag before processing each transaction
            if self.bid.interrupt_flag.load(Ordering::Relaxed) {
                debug!("Bid runtime interrupted before processing transaction");
                return Err("bid runtime interrupted".into());
            }
            if from_pool {
                // Skip consumed nonces before capacity checks can suppress their descendants.
                let nonce = builder.evm_mut().db_mut().basic(signer)?.map_or(0, |info| info.nonce);
                if recovered_tx.nonce() < nonce {
                    continue;
                }
                if !crate::node::pool::tip::meets_tip_floor(
                    recovered_tx.effective_tip_per_gas(base_fee),
                    min_gas_tip,
                ) {
                    skipped_senders.insert(signer);
                    continue;
                }
            }
            let is_blob_tx = recovered_tx.is_eip4844();
            let tx_hash = *recovered_tx.hash();
            if is_blob_tx && !blob_eligible {
                if from_pool {
                    skipped_senders.insert(signer);
                    continue;
                }
                return Err("blob transactions not allowed in this block".into());
            }
            if from_pool {
                let gas_limit = recovered_tx.gas_limit();
                if !builder.executor().gas_admits_pool_tx(gas_limit, block_gas_limit) ||
                    !builder
                        .executor_mut()
                        .lane_admits_pool_tx(&recovered_tx, block_gas_limit)?
                {
                    trace!(%tx_hash, gas_limit,
                        available = builder.executor().pool_gas_available(block_gas_limit),
                        "skipping pool transaction over gas or lane budget");
                    skipped_senders.insert(signer);
                    continue;
                }
            }

            // Check blob transaction limits and retrieve sidecar if needed
            if let Some(blob_tx) = recovered_tx.as_eip4844() {
                let tx_blob_count = blob_tx.tx().blob_versioned_hashes.len() as u64;

                if self.block_blob_count + tx_blob_count > max_blob_count {
                    if from_pool {
                        trace!("bidSimulator: blob transaction limit exceeded, ignore tx:{}, tx blob count:{}, block blob count:{}, max blob count:{}", tx_hash, tx_blob_count, self.block_blob_count, max_blob_count);
                        skipped_senders.insert(signer);
                        continue;
                    }
                    debug!(target: "payload_builder", tx=?tx_hash, ?self.block_blob_count, "skipping blob transaction because it would exceed the max blob count per block");
                    return Err("blob transaction limit exceeded".into());
                }
            }

            // Pool additions carry their sidecars in the pool, not in the bid.
            // Resolve and validate before execution so a missing/invalid sidecar
            // cannot leave an executed transaction without available blob data.
            let sidecar = if is_blob_tx {
                let sidecar = if from_pool {
                    self.pool.get_blob(tx_hash)?.and_then(|sidecar| match sidecar.as_ref() {
                        alloy_eips::eip7594::BlobTransactionSidecarVariant::Eip4844(inner) => {
                            Some(inner.clone())
                        }
                        _ => None,
                    })
                } else {
                    self.bid.blob_sidecars.get(&tx_hash).cloned()
                };
                if from_pool {
                    if let Err(err) = validate_bid_blob_sidecar(&recovered_tx, sidecar.as_ref()) {
                        trace!(%tx_hash, %err, "skipping pool transaction with invalid blob sidecar");
                        skipped_senders.insert(signer);
                        continue;
                    }
                }
                sidecar
            } else {
                None
            };

            // Match Go-BSC's gas pool even before Amsterdam. Admission checks the bid's
            // declared gas used, but each transaction must fit at its full gas limit.
            // The final payment gets the payment reserve back, never the system reserve.
            if !from_pool &&
                !builder.executor().gas_admits_pool_tx(recovered_tx.gas_limit(), block_gas_limit)
            {
                return Err("bid transaction exceeds reserved gas budget".into());
            }

            let tx_index = builder.executor().receipts().len() as u64;

            let tx_gas_used = match builder.execute_transaction(recovered_tx.clone()) {
                Ok(tx_gas_used) => tx_gas_used,
                Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                    error,
                    ..
                })) => {
                    if error.is_nonce_too_low() {
                        // if the nonce is too low, we can skip this transaction
                        debug!(target: "payload_builder", %error, ?recovered_tx, "skipping nonce too low transaction");
                    } else {
                        // if the transaction is invalid, we can skip it and all of its
                        // descendants
                        debug!(target: "payload_builder", %error, ?recovered_tx, "skipping invalid transaction and its descendants");
                    }
                    if from_pool {
                        trace!("bidSimulator: invalid transaction, ignore tx:{}, error:{}, recovered tx:{:?}", tx_hash, error, recovered_tx);
                        if !error.is_nonce_too_low() {
                            skipped_senders.insert(signer);
                        }
                        continue;
                    }
                    return Err("invalid transaction".into());
                }
                Err(err) => {
                    if from_pool {
                        trace!("bidSimulator: invalid transaction, ignore tx:{}, error:{}, recovered tx:{:?}", tx_hash, err, recovered_tx);
                        skipped_senders.insert(signer);
                        continue;
                    }
                    return Err(Box::new(PayloadBuilderError::evm(err)));
                }
            };

            if let Some(sidecar) = sidecar {
                use alloy_eips::eip7594::BlobTransactionSidecarVariant;
                if !from_pool {
                    // The whole builder prefix passed validation above.
                    self.pool
                        .blob_store()
                        .insert(
                            tx_hash,
                            BlobTransactionSidecarVariant::Eip4844(sidecar.clone()).into(),
                        )
                        .map_err(|err| format!("failed to insert blob sidecar: {err}"))?;
                }
                self.block_blob_count += sidecar.blobs.len() as u64;
                self.blob_sidecars.push(BscBlobTransactionSidecar {
                    inner: sidecar,
                    block_number: self.bid.block_number,
                    block_hash: B256::ZERO, // Will be set when block is sealed
                    tx_index,
                    tx_hash,
                    version: 0,
                });
            }

            self.gas_used += tx_gas_used.tx_gas_used();
            let tx_effective_gas_price = recovered_tx
                .effective_tip_per_gas(base_fee)
                .expect("fee is always valid; execution succeeded");
            self.gas_fee += (U256::from(tx_effective_gas_price) + U256::from(base_fee)) *
                U256::from(tx_gas_used.tx_gas_used());
            self.system_balance +=
                U256::from(tx_effective_gas_price) * U256::from(tx_gas_used.tx_gas_used());
        }

        Ok(())
    }

    fn pack_reward(
        &mut self,
        validator_commission: u64,
        system_balance: U256,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.packed_block_reward = system_balance;
        self.packed_validator_reward =
            self.packed_block_reward * U256::from(validator_commission) / U256::from(10000u64);
        self.packed_validator_reward -= self.bid.builder_fee;
        Ok(())
    }

    fn valid_reward(&self) -> bool {
        self.packed_block_reward >= self.expected_block_reward &&
            self.packed_validator_reward >= self.expected_validator_reward
    }

    fn fill_tx_from_pool<B>(
        &mut self,
        builder: &mut B,
        bid_txs: Vec<TransactionSigned>,
        block_gas_limit: ProducerGasLimits,
        delay_ms: u64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    where
        B: BlockBuilder,
        B::Executor: LaneAdmission,
        B::Primitives: reth_primitives_traits::NodePrimitives<SignedTx = TransactionSigned>,
    {
        let base_fee = builder.evm_mut().block().basefee();
        let mut blob_fee = None;

        if BscHardforks::is_cancun_active_at_timestamp(
            &self.chain_spec,
            self.parent_header.number,
            self.parent_header.timestamp,
        ) {
            let header =
                self.mining_ctx.header.as_ref().ok_or("no header in the mining context")?;
            if let Some(excess) = header.excess_blob_gas {
                if excess != 0 {
                    blob_fee = Some(calc_blob_fee(&self.chain_spec, header));
                }
            }
        }
        debug!("fill_tx_from_pool: base_fee={}", base_fee);
        let best_tx_list: Vec<_> = self
            .pool
            .best_transactions_with_attributes(BestTransactionsAttributes::new(
                base_fee,
                blob_fee.map(|fee| fee as u64),
            ))
            .collect();
        debug!("fill_tx_from_pool: best_tx_list.len={}", best_tx_list.len());

        let bid_tx_hashes: std::collections::HashSet<B256> =
            bid_txs.iter().map(|tx| *tx.hash()).collect();

        let pending_txs: Vec<reth_primitives_traits::Recovered<TransactionSigned>> =
            filter_bid_txs(best_tx_list, |tx| {
                (tx.sender(), tx.nonce(), bid_tx_hashes.contains(tx.hash()))
            })
            .into_iter()
            .map(|pool_tx| pool_tx.to_consensus())
            .collect();
        debug!("fill_tx_from_pool: pending_txs.len={}", pending_txs.len());

        let result = self.commit_transaction_recovered(
            pending_txs,
            builder,
            block_gas_limit,
            true,
            delay_ms,
        );
        if let Err(e) = result {
            debug!("Failed to commit transactions: {:?}", e);
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) use tests::simulator_with_cached_bids;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::miner::bid_block::{BidBlock, BidBlockArgs};
    use alloy_primitives::Bytes;

    fn test_simulator() -> BidSimulator<
        reth_provider::test_utils::MockEthProvider,
        reth_transaction_pool::noop::NoopTransactionPool,
    > {
        test_simulator_with_gas_target(Arc::new(AtomicU64::new(30_000_000)))
    }

    fn test_simulator_with_gas_target(
        gas_target: Arc<AtomicU64>,
    ) -> BidSimulator<
        reth_provider::test_utils::MockEthProvider,
        reth_transaction_pool::noop::NoopTransactionPool,
    > {
        struct TestSnapshots;
        impl SnapshotProvider for TestSnapshots {
            fn snapshot_by_hash(&self, hash: &B256) -> Option<Snapshot> {
                Some(Snapshot::new(vec![Address::ZERO], 10, *hash, 200, None))
            }
            fn insert(&self, _: Snapshot) {}
        }
        let spec =
            Arc::new(BscChainSpec::from(reth_chainspec::ChainSpecBuilder::mainnet().build()));
        BidSimulator::new(
            reth_provider::test_utils::MockEthProvider::default(),
            reth_transaction_pool::noop::NoopTransactionPool::default(),
            spec.clone(),
            Arc::new(crate::consensus::parlia::Parlia::new(spec, 200)),
            Address::ZERO,
            Arc::new(TestSnapshots),
            gas_target,
            100,
            false,
            0,
            None,
            None,
        )
    }

    pub(crate) fn simulator_with_cached_bids(
        spec: Arc<BscChainSpec>,
        ctx: MiningContext,
        attrs: EthPayloadAttributes,
        legacy: BscBuiltPayload,
        block_fee: U256,
    ) -> BidSimulator<
        reth_provider::test_utils::MockEthProvider,
        reth_transaction_pool::noop::NoopTransactionPool,
    > {
        let mut simulator = test_simulator();
        simulator.chain_spec = spec.clone();
        simulator.parlia = Arc::new(crate::consensus::parlia::Parlia::new(spec, 200));
        let parent = ctx.parent_header.hash();
        let number = ctx.parent_header.number + 1;
        simulator.client.add_header(parent, ctx.parent_header.header().clone());
        let mut bid = ordinary_bid(number, legacy.fees.to());
        bid.parent_hash = parent;
        let mut runtime = simulator.new_bid_runtime(&bid, attrs, ctx).unwrap();
        runtime.bsc_payload = Some(legacy);
        simulator.best_bid.write().insert(parent, runtime);
        let mut block = decoded_bid_at(number, parent);
        block.gas_fee = block_fee;
        simulator.commit_bid_block(block).unwrap();
        simulator
    }

    fn ordinary_bid(block_number: u64, fee: u64) -> Bid {
        Bid {
            builder: Address::ZERO,
            block_number,
            parent_hash: B256::ZERO,
            txs: vec![],
            blob_sidecars: HashMap::new(),
            un_revertible: vec![],
            gas_used: 21000,
            gas_fee: U256::from(fee),
            builder_fee: U256::ZERO,
            committed: false,
            bid_hash: B256::random(),
            interrupt_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ordinary_bid_worker_returns_admission_feedback_without_polling() {
        use crate::{node::miner::bsc_miner::MevWorkWorker, shared::BidRequest};
        let simulator = Arc::new(test_simulator());
        let provider = simulator.client.clone();
        provider.add_header(
            B256::ZERO,
            alloy_consensus::Header { number: 10, gas_limit: 30_000_000, ..Default::default() },
        );
        let worker = MevWorkWorker::new(simulator, provider);
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let start = tokio::time::Instant::now();
        let (_, ()) = tokio::join!(worker.run(receiver), async move {
            let mut negative_reward = ordinary_bid(11, 100);
            negative_reward.builder_fee = U256::from(2);
            for (bid, expected) in [
                (
                    ordinary_bid(10, 100),
                    Err("bid is discarded, stale block number: 10, latest block: 10".to_owned()),
                ),
                (
                    negative_reward,
                    Err("validator reward is less than 0, value: -1, commissionConfig: 100"
                        .to_owned()),
                ),
                (ordinary_bid(11, 100), Ok(())),
            ] {
                let (feedback, response) = tokio::sync::oneshot::channel();
                sender.send(BidRequest { bid, feedback }).await.unwrap();
                assert_eq!(response.await.unwrap(), expected);
            }
            assert_eq!(start.elapsed(), std::time::Duration::ZERO);
        });
    }

    #[test]
    fn ordinary_bid_legacy_payment_reserve_only_applies_before_amsterdam() {
        use crate::hardforks::bsc::BscHardfork;
        use alloy_consensus::TxLegacy;
        use alloy_primitives::Signature;
        use reth_chainspec::{ChainSpecBuilder, EthereumHardfork, ForkCondition};

        // 10M remains after the system reserve. The bid fits with its 21k payment,
        // but exceeds the legacy budget for ordinary transactions by one gas.
        let mut bid = ordinary_bid(11, 100);
        bid.gas_used = 9_975_001;
        for gas_limit in [bid.gas_used, 21_000] {
            bid.txs.push(TransactionSigned::new_unhashed(
                TxLegacy { gas_limit, ..Default::default() }.into(),
                Signature::new(U256::from(1), U256::from(1), false),
            ));
        }

        for activation in [u64::MAX, 0] {
            let mut simulator = test_simulator();
            let spec = Arc::new(BscChainSpec::from(
                ChainSpecBuilder::mainnet()
                    .with_fork(EthereumHardfork::London, ForkCondition::Block(0))
                    .with_fork(BscHardfork::Amsterdam, ForkCondition::Timestamp(activation))
                    .build(),
            ));
            simulator.chain_spec = spec.clone();
            simulator.parlia = Arc::new(crate::consensus::parlia::Parlia::new(spec, 200));
            simulator.client.add_header(
                bid.parent_hash,
                alloy_consensus::Header {
                    number: 10,
                    timestamp: 100,
                    gas_limit: 30_000_000,
                    ..Default::default()
                },
            );

            let result = simulator.commit_new_bid(bid.clone());
            if activation == u64::MAX {
                let error = result.err().expect("legacy admission must reject this bid");
                assert!(error.contains("pay_bid_tx_gas: 25000, bid_gas_used: 9975001"), "{error}");
                continue;
            }

            let mut runtime = result.unwrap().expect("Amsterdam admission must dispatch this bid");
            assert_eq!(runtime.bid.bid_hash, bid.bid_hash);
            let finished = runtime.finished.clone();
            simulator.start_simulation(&mut runtime);
            simulator.bid_simulate(runtime);
            assert!(finished.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn ordinary_bid_checks_tx_gas_against_its_parent_across_same_height_reorgs() {
        use crate::hardforks::bsc::BscHardfork;
        use alloy_consensus::TxLegacy;
        use alloy_primitives::Signature;
        use reth_chainspec::{ChainSpecBuilder, EthereumHardfork, ForkCondition};

        let mut simulator = test_simulator();
        let spec = Arc::new(BscChainSpec::from(
            ChainSpecBuilder::mainnet()
                .with_fork(EthereumHardfork::London, ForkCondition::Block(0))
                .with_fork(BscHardfork::Osaka, ForkCondition::Timestamp(99))
                .with_fork(BscHardfork::Amsterdam, ForkCondition::Timestamp(100))
                .build(),
        ));
        simulator.chain_spec = spec.clone();
        simulator.parlia = Arc::new(crate::consensus::parlia::Parlia::new(spec, 200));

        // A height lookup returns just one of these competing parents. Only the bid
        // pointing at the Osaka parent should be subject to the Osaka cap.
        for timestamp in [98, 99, 100] {
            simulator.client.add_header(
                B256::repeat_byte(timestamp),
                alloy_consensus::Header {
                    number: 10,
                    timestamp: timestamp.into(),
                    gas_limit: 30_000_000,
                    ..Default::default()
                },
            );
        }
        for (timestamp, gas, rejected) in [
            (98, MAX_TX_GAS_LIMIT_OSAKA + 1, false),
            (99, MAX_TX_GAS_LIMIT_OSAKA + 1, true),
            (99, MAX_TX_GAS_LIMIT_OSAKA, false),
            (100, MAX_TX_GAS_LIMIT_OSAKA + 1, false),
        ] {
            let mut bid = ordinary_bid(11, 100);
            bid.parent_hash = B256::repeat_byte(timestamp);
            bid.txs.push(TransactionSigned::new_unhashed(
                TxLegacy { gas_limit: gas, ..Default::default() }.into(),
                Signature::new(U256::from(1), U256::from(1), false),
            ));
            let error = simulator.commit_new_bid(bid).err();
            assert_eq!(error, rejected.then(|| format!("bid rejected: transaction gas limit too high (cap: {MAX_TX_GAS_LIMIT_OSAKA}, tx: {gas})")));
        }
    }

    #[test]
    fn ordinary_bid_feedback_distinguishes_parked_bid_from_lower_bid() {
        let mut simulator = test_simulator();
        simulator.no_interrupt_left_over = u64::MAX;
        simulator.client.add_header(
            B256::ZERO,
            alloy_consensus::Header { number: 10, gas_limit: 30_000_000, ..Default::default() },
        );
        let first = ordinary_bid(11, 100);
        let mut running = simulator.commit_new_bid(first).unwrap().unwrap();
        simulator.start_simulation(&mut running);
        // A worse bid is acknowledged without dispatching another simulation, like go-bsc.
        assert!(simulator.commit_new_bid(ordinary_bid(11, 50)).unwrap().is_none());
        let better = ordinary_bid(11, 200);
        let hash = better.bid_hash;
        let err = simulator.commit_new_bid(better).err().unwrap();
        assert!(err.starts_with("bid is pending as no enough time to interrupt, left:"));
        assert_eq!(simulator.best_bid_to_run.read()[&B256::ZERO].bid_hash, hash);
        assert!(!running.bid.interrupt_flag.load(Ordering::Relaxed));
        simulator.simulating_bid.write().remove(&B256::ZERO);
        let recommit = simulator.commit_bid_inner(running.bid).unwrap().unwrap();
        assert_eq!(recommit.bid.bid_hash, hash);
    }

    #[test]
    fn legacy_bid_simulation_checks_declared_limits_before_and_after_payment_release() {
        use alloy_consensus::{Header, TxLegacy};
        use alloy_primitives::{Signature, TxKind};
        use reth_primitives_traits::Recovered;
        use reth_rpc_eth_api::helpers::pending_block::BuildPendingEnv;
        use revm::{database::InMemoryDB, state::AccountInfo};

        // The legacy bid declares only the prefix's actual gas. Each transfer uses
        // 21,000 even if its gas limit is much higher. Only the payment gets the
        // fixed payment reserve back. The system reserve stays withheld throughout.
        let block = 30_000_000u64;
        let system_ceiling = block - 20_000_000;
        let prefix_limit = system_ceiling - PAY_BID_TX_GAS_LIMIT;
        let payment_limit = system_ceiling - TX_GAS;
        for (prefix_gas, payment_gas, reject_prefix, reject_payment) in [
            (prefix_limit, payment_limit, false, false),
            (prefix_limit + 1, TX_GAS, true, false),
            (TX_GAS, payment_limit + 1, false, true),
        ] {
            let simulator = test_simulator();
            simulator.client.add_header(
                B256::ZERO,
                Header { number: 10, gas_limit: block, ..Default::default() },
            );
            let sender = Address::repeat_byte(0xaa);
            let transfer = |nonce, gas_limit| {
                TransactionSigned::new_unhashed(
                    TxLegacy {
                        nonce,
                        gas_limit,
                        gas_price: 1_000_000_000,
                        to: TxKind::Call(Address::repeat_byte(0xcc)),
                        value: U256::from(1),
                        ..Default::default()
                    }
                    .into(),
                    Signature::new(U256::ZERO, U256::ZERO, false),
                )
            };
            let mut bid = ordinary_bid(11, 100);
            bid.txs = vec![transfer(0, prefix_gas), transfer(1, payment_gas)];
            bid.gas_used = TX_GAS;
            let mut runtime = simulator.commit_new_bid(bid).unwrap().unwrap();
            let ceiling = simulator.validate_legacy_bid_gas(&runtime).unwrap();
            assert_eq!(ceiling, prefix_limit);
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                sender,
                AccountInfo {
                    balance: U256::from(1_000_000_000_000_000_000u64),
                    ..Default::default()
                },
            );
            let mut state = State::builder().with_database(db).with_bundle_update().build();
            let parent = runtime.parent_header.clone();
            let config = runtime.evm_config.clone();
            let mut attrs = BscNextBlockEnvAttributes::build_pending_env(&parent, None);
            attrs.inner.gas_limit = block;
            attrs.mode = BscExecutionMode::BidSimulation;
            let mut builder = config.builder_for_next_block(&mut state, &parent, attrs).unwrap();
            for (index, limit, reject) in
                [(0, ceiling, reject_prefix), (1, system_ceiling, reject_payment)]
            {
                let tx = Recovered::new_unchecked(runtime.bid.txs[index].clone(), sender);
                let result = runtime.commit_transaction_recovered(
                    vec![tx],
                    &mut builder,
                    limit.into(),
                    false,
                    0,
                );
                if reject {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        "bid transaction exceeds reserved gas budget"
                    );
                    assert_eq!(runtime.gas_used, index as u64 * TX_GAS);
                    break;
                }
                result.unwrap();
                assert_eq!(runtime.gas_used, (index as u64 + 1) * TX_GAS);
            }
        }
    }

    #[test]
    fn legacy_bid_admission_uses_configured_miner_gas_target() {
        for (target, candidate_limit, accepts_10m) in [
            (30_000_000, 30_000_000, false),
            (140_000_000, 30_029_295, true),
            (20_000_000, 29_970_705, false),
        ] {
            let simulator = test_simulator_with_gas_target(Arc::new(AtomicU64::new(target)));
            simulator.client.add_header(
                B256::ZERO,
                alloy_consensus::Header { number: 10, gas_limit: 30_000_000, ..Default::default() },
            );
            let mut bid = ordinary_bid(11, 100);
            bid.gas_used = 10_000_000;
            let result = simulator.commit_new_bid(bid);
            assert_eq!(result.is_ok(), accepts_10m, "target {target}");

            let available = candidate_limit - 20_000_000 - PAY_BID_TX_GAS_LIMIT;
            let mut boundary = ordinary_bid(11, 200);
            boundary.gas_used = available;
            let runtime = simulator.commit_new_bid(boundary).unwrap().unwrap();
            // Simulation builds its EVM environment and validates reservations from this same
            // stored config, rather than reverting to Ethereum's default 30M target.
            assert_eq!(runtime.builder_config.gas_limit(30_000_000), candidate_limit);
            assert_eq!(simulator.validate_legacy_bid_gas(&runtime), Ok(available));

            let mut oversized = ordinary_bid(11, 300);
            oversized.gas_used = available + 1;
            let error = simulator.commit_new_bid(oversized).err().unwrap();
            assert!(error.contains(&format!("gas_limit: {candidate_limit},")), "{error}");
        }
    }

    #[test]
    fn legacy_bid_gas_target_updates_apply_to_new_runtimes() {
        let target = Arc::new(AtomicU64::new(140_000_000));
        let simulator = test_simulator_with_gas_target(target.clone());
        simulator.client.add_header(
            B256::ZERO,
            alloy_consensus::Header { number: 10, gas_limit: 30_000_000, ..Default::default() },
        );
        let mut bid = ordinary_bid(11, 100);
        bid.gas_used = 10_000_000;
        let runtime = simulator.commit_new_bid(bid).unwrap().unwrap();
        assert_eq!(simulator.validate_legacy_bid_gas(&runtime), Ok(10_004_295));

        // miner_setGasLimit updates the shared atomic. An admitted runtime keeps its budget,
        // while subsequent bids must use the new target.
        target.store(20_000_000, Ordering::Relaxed);
        assert_eq!(simulator.validate_legacy_bid_gas(&runtime), Ok(10_004_295));
        assert_eq!(runtime.builder_config.gas_limit(30_000_000), 30_029_295);
        let mut too_large = ordinary_bid(11, 200);
        too_large.gas_used = 10_000_000;
        let error = simulator.commit_new_bid(too_large).err().unwrap();
        assert!(error.contains("gas_limit: 29970705,"), "{error}");

        let mut fits = ordinary_bid(11, 200);
        fits.gas_used = 9_945_705;
        let runtime = simulator.commit_new_bid(fits).unwrap().unwrap();
        assert_eq!(simulator.validate_legacy_bid_gas(&runtime), Ok(9_945_705));
        assert_eq!(runtime.builder_config.gas_limit(30_000_000), 29_970_705);
    }

    #[tokio::test(start_paused = true)]
    async fn legacy_bid_rpc_accepts_bid_with_configured_140m_target() {
        use crate::{node::miner::bsc_miner::MevWorkWorker, rpc::mev::submit_bid_request};
        let simulator =
            Arc::new(test_simulator_with_gas_target(Arc::new(AtomicU64::new(140_000_000))));
        simulator.client.add_header(
            B256::ZERO,
            alloy_consensus::Header { number: 10, gas_limit: 30_000_000, ..Default::default() },
        );
        let worker = MevWorkWorker::new(simulator.clone(), simulator.client.clone());
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let (_, ()) = tokio::join!(worker.run(receiver), async move {
            let mut bid = ordinary_bid(11, 100);
            bid.gas_used = 10_000_000;
            let hash = bid.bid_hash;
            assert_eq!(submit_bid_request(&sender, hash, || bid).await.unwrap(), hash);
        });
    }

    #[test]
    fn legacy_bid_admission_rejects_unfunded_reservations() {
        // The first parent reproduces the reported candidate limit exactly. The second funds
        // the system reserve, but not the additional payment reserve.
        for (parent_gas_limit, candidate_gas_limit) in
            [(15_368_983, 15_383_990), (20_000_000, 20_019_530)]
        {
            let simulator = test_simulator();
            simulator.client.add_header(
                B256::ZERO,
                alloy_consensus::Header {
                    number: 10,
                    gas_limit: parent_gas_limit,
                    ..Default::default()
                },
            );
            for declared_gas in [0, TX_GAS] {
                let mut bid = ordinary_bid(11, 100);
                bid.gas_used = declared_gas;
                let error = simulator.commit_new_bid(bid).err().unwrap();
                assert_eq!(
                    error,
                    format!(
                        "bid rejected: insufficient gas for bid and reserved transactions \
                     (gas_limit: {candidate_gas_limit}, system_txs_gas: 20000000, \
                     pay_bid_tx_gas: 25000, bid_gas_used: {declared_gas})"
                    )
                );
                assert!(simulator.best_bid_to_run.read().is_empty());
                assert!(simulator.simulating_bid.read().is_empty());
            }
        }
    }

    #[test]
    fn legacy_bid_admission_rejects_before_ranking_or_interrupting() {
        let simulator = test_simulator();
        simulator.client.add_header(
            B256::ZERO,
            alloy_consensus::Header { number: 10, gas_limit: 30_000_000, ..Default::default() },
        );
        let mut boundary_bid = ordinary_bid(11, 100);
        boundary_bid.gas_used = 30_000_000 - 20_000_000 - PAY_BID_TX_GAS_LIMIT;
        let mut running = simulator.commit_new_bid(boundary_bid).unwrap().unwrap();
        simulator.start_simulation(&mut running);

        // Both a lower-ranked bid (formerly acknowledged and discarded) and a higher-ranked
        // bid (formerly able to interrupt the valid simulation) must receive the budget error.
        for fee in [50, 200] {
            for declared_gas in [running.bid.gas_used + 1, 30_000_001, u64::MAX] {
                let mut bid = ordinary_bid(11, fee);
                bid.gas_used = declared_gas;
                let error = simulator.commit_new_bid(bid).err().unwrap();
                assert!(error.starts_with("bid rejected: insufficient gas"), "{error}");
                assert_eq!(
                    simulator.best_bid_to_run.read()[&B256::ZERO].bid_hash,
                    running.bid.bid_hash,
                );
                assert_eq!(
                    simulator.simulating_bid.read()[&B256::ZERO].bid_hash,
                    running.bid.bid_hash,
                );
                assert!(!running.bid.interrupt_flag.load(Ordering::Relaxed));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn legacy_bid_rpc_returns_budget_error_and_worker_accepts_next_bid() {
        use crate::{node::miner::bsc_miner::MevWorkWorker, rpc::mev::submit_bid_request};
        let simulator = Arc::new(test_simulator());
        simulator.client.add_header(
            B256::ZERO,
            alloy_consensus::Header { number: 10, gas_limit: 30_000_000, ..Default::default() },
        );
        let worker = MevWorkWorker::new(simulator.clone(), simulator.client.clone());
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let (_, ()) = tokio::join!(worker.run(receiver), async move {
            let mut oversized = ordinary_bid(11, 200);
            oversized.gas_used = 30_000_001; // QA's current-block GasLimit + 1 case.
            let error =
                submit_bid_request(&sender, oversized.bid_hash, || oversized).await.unwrap_err();
            assert_eq!(error.code(), -32000);
            assert_eq!(
                error.message(),
                "bid rejected: insufficient gas for bid and reserved transactions \
                 (gas_limit: 30000000, system_txs_gas: 20000000, \
                 pay_bid_tx_gas: 25000, bid_gas_used: 30000001)"
            );
            assert!(simulator.best_bid_to_run.read().is_empty());
            assert!(simulator.simulating_bid.read().is_empty());
            assert!(simulator.best_bid.read().is_empty());

            let valid = ordinary_bid(11, 100);
            let hash = valid.bid_hash;
            assert_eq!(submit_bid_request(&sender, hash, || valid).await.unwrap(), hash);
        });
    }

    #[test]
    fn legacy_bid_price_fallback_uses_mining_configuration() {
        let simulator = test_simulator();
        let expected = get_global_mining_config().map_or_else(
            || MiningConfig::default().get_min_gas_tip(),
            MiningConfig::get_min_gas_tip,
        );
        assert_eq!(simulator.min_gas_price, U256::from(expected));
    }

    #[test]
    fn legacy_bid_price_guard_observes_live_floor_updates() {
        let _guard = crate::node::pool::tests::TipGuard::new(50_000_000);
        let simulator = test_simulator();
        let gas_used = 21_000;
        for floor in [50_000_000, 75_000_000, 25_000_000] {
            crate::shared::set_miner_gas_tip(floor);
            for price in [floor - 1, floor, floor + 1] {
                let gas_fee = U256::from(price) * U256::from(gas_used);
                assert_eq!(
                    simulator.validate_bid_gas_price(gas_fee, gas_used).is_ok(),
                    price >= floor,
                    "average price {price} with live floor {floor}",
                );
            }
        }
        assert!(simulator.validate_bid_gas_price(U256::ZERO, 0).is_ok());
        crate::shared::set_miner_gas_tip(0);
        assert!(simulator.validate_bid_gas_price(U256::ZERO, gas_used).is_ok());
    }

    #[test]
    fn legacy_bid_gas_limit_rejects_system_reserve_underflow() {
        // Reported RPC reproduction: the system reserve alone exceeds the candidate block.
        assert_eq!(legacy_bid_gas_limit(15_383_990, 20_000_000, TX_GAS), None);
        assert_eq!(legacy_bid_gas_limit(15_383_990, 20_000_000, 0), None);
    }

    #[test]
    fn legacy_bid_gas_limit_rejects_payment_reserve_underflow() {
        let system_txs_gas = 20_000_000;
        for gas_limit in [system_txs_gas, system_txs_gas + PAY_BID_TX_GAS_LIMIT - 1] {
            assert_eq!(legacy_bid_gas_limit(gas_limit, system_txs_gas, 0), None);
        }
    }

    #[test]
    fn legacy_bid_gas_limit_checks_exact_boundaries() {
        let system_txs_gas = 20_000_000;
        let reserved = system_txs_gas + PAY_BID_TX_GAS_LIMIT;
        assert_eq!(legacy_bid_gas_limit(reserved, system_txs_gas, 0), Some(0));
        assert_eq!(legacy_bid_gas_limit(reserved, system_txs_gas, 1), None);
        assert_eq!(legacy_bid_gas_limit(reserved + TX_GAS, system_txs_gas, TX_GAS), Some(TX_GAS));
        assert_eq!(legacy_bid_gas_limit(reserved + TX_GAS, system_txs_gas, TX_GAS + 1), None);
    }

    #[test]
    fn legacy_bid_gas_limit_handles_maximum_values() {
        assert_eq!(legacy_bid_gas_limit(u64::MAX, u64::MAX, 0), None);
        assert_eq!(legacy_bid_gas_limit(u64::MAX, 0, u64::MAX), None);
        assert_eq!(legacy_bid_gas_limit(u64::MAX, 0, 0), Some(u64::MAX - PAY_BID_TX_GAS_LIMIT));
    }

    #[test]
    fn can_be_interrupted_requires_full_simulation_window() {
        // 240ms threshold (default): exactly at the boundary → interruptible.
        assert!(can_be_interrupted(10_000, 9_760, 240));
        // 1ms short of the window → the in-flight simulation keeps running.
        assert!(!can_be_interrupted(10_000, 9_761, 240));
        // Block target already passed → saturates to 0 left, never interrupt.
        assert!(!can_be_interrupted(10_000, 10_100, 240));
        // Unknown block target disables the check (go-bsc `targetTime == 0`).
        assert!(can_be_interrupted(0, 10_000, 240));
    }

    fn decoded_bid_at(number: u64, parent_hash: B256) -> DecodedBidBlock {
        let mut decoded = BidBlockArgs {
            bid_block: BidBlock {
                block_access_list: None,
                header: alloy_consensus::Header {
                    number,
                    parent_hash,
                    state_root: B256::random(),
                    ..Default::default()
                },
                transactions: Vec::new(),
                sidecars: Vec::new(),
            },
            signature: Bytes::default(),
        }
        .to_decoded_bid_block(Address::ZERO)
        .unwrap();
        decoded.gas_fee = U256::from(1);
        decoded
    }

    #[test]
    fn bid_block_store_replaces_only_with_a_higher_fee_for_the_same_parent() {
        let parent = B256::random();
        let mut best = HashMap::new();
        let first = decoded_bid_at(2, parent);
        let first_hash = first.hash();
        store_best_bid_block(&mut best, first).unwrap();
        assert_eq!(best[&parent].hash(), first_hash);

        let equal_fee = decoded_bid_at(2, parent);
        assert!(store_best_bid_block(&mut best, equal_fee).is_err());
        assert_eq!(best[&parent].hash(), first_hash);

        let mut second = decoded_bid_at(2, parent);
        second.gas_fee = U256::from(2);
        let second_hash = second.hash();
        store_best_bid_block(&mut best, second).unwrap();
        assert_eq!(best[&parent].hash(), second_hash);

        let lower_fee = decoded_bid_at(2, parent);
        assert!(store_best_bid_block(&mut best, lower_fee).is_err());
        assert_eq!(best[&parent].hash(), second_hash);

        let other_parent = B256::random();
        store_best_bid_block(&mut best, decoded_bid_at(2, other_parent)).unwrap();
        assert_eq!(best.len(), 2);
        assert_eq!(best[&parent].hash(), second_hash);
    }

    #[test]
    fn filter_bid_txs_preserves_pool_order() {
        let a = Address::repeat_byte(0xa);
        let b = Address::repeat_byte(0xb);

        let txs = vec![(a, 5, false), (b, 1, true), (a, 6, true), (b, 2, false), (a, 7, false)];
        assert_eq!(filter_bid_txs(txs, |tx| *tx), vec![(b, 2, false), (a, 7, false)]);

        let txs = vec![(a, 5, false), (b, 1, false)];
        assert_eq!(filter_bid_txs(txs.clone(), |tx| *tx), txs);
    }

    #[test]
    fn amsterdam_greedy_merge_fills_the_last_15000_gas() {
        use crate::hardforks::bsc::BscHardfork;
        use alloy_consensus::{Header, TxLegacy};
        use alloy_primitives::{Signature, TxKind};
        use reth_chainspec::ForkCondition;
        use reth_primitives_traits::Recovered;
        use reth_rpc_eth_api::helpers::pending_block::BuildPendingEnv;
        use revm::{database::InMemoryDB, state::AccountInfo};

        let _guard = crate::node::pool::tests::TipGuard::new(0);
        let mut simulator = test_simulator();
        let mut spec = crate::chainspec::bsc::bsc_mainnet();
        spec.hardforks.insert(BscHardfork::Amsterdam, ForkCondition::Timestamp(0));
        let spec = Arc::new(BscChainSpec::from(spec));
        simulator.chain_spec = spec.clone();
        simulator.parlia = Arc::new(crate::consensus::parlia::Parlia::new(spec, 200));
        simulator.client.add_header(
            B256::ZERO,
            Header {
                number: 100_000_000,
                timestamp: 1_796_700_000,
                gas_limit: 30_000_000,
                base_fee_per_gas: Some(0),
                excess_blob_gas: Some(0),
                blob_gas_used: Some(0),
                ..Default::default()
            },
        );
        let mut runtime = simulator.commit_new_bid(ordinary_bid(100_000_001, 100)).unwrap().unwrap();
        let sender = Address::repeat_byte(0xaa);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            sender,
            AccountInfo::default().with_balance(U256::from(1_000_000_000_000_000_000u64)),
        );
        let mut state = State::builder().with_database(db).with_bundle_update().build();
        let parent = runtime.parent_header.clone();
        let config = runtime.evm_config.clone();
        let mut attrs = BscNextBlockEnvAttributes::build_pending_env(&parent, None);
        attrs.mode = BscExecutionMode::BidSimulation;
        assert!(config.next_evm_env(&parent, &attrs).unwrap().cfg_env.enable_amsterdam_eip8037);
        let mut builder = config.builder_for_next_block(&mut state, &parent, attrs).unwrap();

        // An empty zero-value call costs 15k execution and no state gas. After the
        // first call the smaller ceiling equals gas used, yet both budgets have 15k left.
        let limits = ProducerGasLimits { execution: 30_000, state: 15_000 };
        let calls = (0..2)
            .map(|nonce| {
                let tx = TxLegacy {
                    nonce,
                    gas_limit: 15_000,
                    gas_price: 2_000_000_000,
                    to: TxKind::Call(Address::repeat_byte(0xcc)),
                    ..Default::default()
                };
                Recovered::new_unchecked(
                    TransactionSigned::new_unhashed(tx.into(), Signature::test_signature()),
                    sender,
                )
            })
            .collect();
        runtime.commit_transaction_recovered(calls, &mut builder, limits, true, 10_000).unwrap();
        assert_eq!(builder.executor().receipts().len(), 2);
        assert_eq!(runtime.gas_used, 30_000);
    }

    #[test]
    fn greedy_merge_skips_consumed_nonces_before_capacity_checks() {
        greedy_merge_case(0);
    }

    #[test]
    fn greedy_merge_enforces_pool_tip_floor_without_rejecting_builder_prefix() {
        greedy_merge_case(2_000_000_000);
    }

    fn greedy_merge_case(minimum_tip: u64) {
        use alloy_consensus::{Header, TxLegacy};
        use alloy_evm::block::{BlockExecutor, CommitChanges, GasOutput};
        use alloy_primitives::{Signature, TxKind};
        use reth::transaction_pool::noop::NoopTransactionPool;
        use reth_evm::execute::ExecutorTx;
        use reth_primitives_traits::Recovered;
        use reth_provider::StateProvider;
        use reth_rpc_eth_api::helpers::pending_block::BuildPendingEnv;
        use reth_trie_common::updates::TrieUpdates;
        use revm::{database::InMemoryDB, state::AccountInfo};

        // Count attempts, not just commits: a nonce-too-high execution leaves no receipt.
        struct CountingBuilder<B> {
            inner: B,
            attempts: usize,
        }
        impl<B: BlockBuilder> BlockBuilder for CountingBuilder<B> {
            type Primitives = B::Primitives;
            type Executor = B::Executor;

            fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
                self.inner.apply_pre_execution_changes()
            }

            fn execute_transaction_with_commit_condition(
                &mut self,
                tx: impl ExecutorTx<Self::Executor>,
                f: impl FnOnce(&<Self::Executor as BlockExecutor>::Result) -> CommitChanges,
            ) -> Result<Option<GasOutput>, BlockExecutionError> {
                self.attempts += 1;
                self.inner.execute_transaction_with_commit_condition(tx, f)
            }

            fn finish(
                self,
                state_provider: impl StateProvider,
                state_root_precomputed: Option<(B256, TrieUpdates)>,
            ) -> Result<BlockBuilderOutcome<Self::Primitives>, BlockExecutionError> {
                self.inner.finish(state_provider, state_root_precomputed)
            }

            fn executor_mut(&mut self) -> &mut Self::Executor {
                self.inner.executor_mut()
            }

            fn executor(&self) -> &Self::Executor {
                self.inner.executor()
            }

            fn into_executor(self) -> Self::Executor {
                self.inner.into_executor()
            }
        }

        let sender = Address::repeat_byte(0xaa);
        let other = Address::repeat_byte(0xbb);
        let recipient = Address::repeat_byte(0xcc);
        let tx_with_price = |signer, nonce, gas_limit, value, gas_price| {
            Recovered::new_unchecked(
                TransactionSigned::new_unhashed(
                    TxLegacy {
                        nonce,
                        gas_limit,
                        gas_price,
                        to: TxKind::Call(recipient),
                        value: U256::from(value),
                        ..Default::default()
                    }
                    .into(),
                    Signature::new(U256::ZERO, U256::ZERO, false),
                ),
                signer,
            )
        };
        let tx = |signer, nonce, gas_limit, value| {
            tx_with_price(
                signer,
                nonce,
                gas_limit,
                value,
                if signer == other { 2_000_000_000 } else { 1_000_000_000 },
            )
        };
        for stale_gas_limit in [200_000, TX_GAS] {
            let _guard = crate::node::pool::tests::TipGuard::new(minimum_tip);
            let spec = Arc::new(BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet()));
            let config = BscEvmConfig::new(spec.clone());
            let parent =
                SealedHeader::seal_slow(Header { gas_limit: 1_000_000, ..Default::default() });
            let mut attrs = BscNextBlockEnvAttributes::build_pending_env(&parent, None);
            attrs.mode = BscExecutionMode::BidSimulation;
            let mining_ctx = MiningContext {
                header: Some(Header {
                    number: 1,
                    timestamp: attrs.inner.timestamp,
                    ..Default::default()
                }),
                parent_header: parent.clone(),
                parent_snapshot: Arc::default(),
                is_inturn: true,
                cached_reads: None,
                block_timestamp_ms: attrs.inner.timestamp * 1000,
                end_mining_timestamp_ms: 0,
                startup_timing: None,
            };
            let bid = Bid {
                builder: other,
                block_number: 1,
                parent_hash: parent.hash(),
                txs: vec![],
                blob_sidecars: HashMap::new(),
                un_revertible: vec![],
                gas_used: 0,
                gas_fee: U256::ZERO,
                builder_fee: U256::ZERO,
                committed: false,
                bid_hash: B256::ZERO,
                interrupt_flag: Arc::new(AtomicBool::new(false)),
            };
            let mut runtime = BidRuntime::new(
                bid,
                NoopTransactionPool::default(),
                config.clone(),
                EthPayloadAttributes { timestamp: attrs.inner.timestamp, ..Default::default() },
                spec,
                mining_ctx,
                EthereumBuilderConfig::default(),
            );
            let mut db = InMemoryDB::default();
            for address in [sender, other] {
                db.insert_account_info(
                    address,
                    AccountInfo {
                        balance: U256::from(1_000_000_000_000_000_000u64),
                        ..Default::default()
                    },
                );
            }
            let mut state = State::builder().with_database(db).with_bundle_update().build();
            let mut builder = CountingBuilder {
                inner: config.builder_for_next_block(&mut state, &parent, attrs).unwrap(),
                attempts: 0,
            };

            let prefix = tx(sender, 0, TX_GAS, 1u64);
            runtime
                .commit_transaction_recovered(
                    vec![prefix.clone()],
                    &mut builder,
                    121_000.into(),
                    false,
                    0,
                )
                .unwrap();
            assert_eq!(builder.evm_mut().db_mut().basic(sender).unwrap().unwrap().nonce, 1);

            // A private bid replacement consumes nonce 0 without matching the pool's hash.
            let stale = tx(sender, 0, stale_gas_limit, 2u64);
            assert_ne!(stale.hash(), prefix.hash());
            let candidates = vec![
                stale,
                tx(sender, 1, TX_GAS, 1u64),
                tx(sender, 2, 200_000, 1u64),
                tx_with_price(sender, 3, TX_GAS, 1u64, 2_000_000_000),
                tx(other, 0, TX_GAS, 1u64),
            ];
            runtime
                .commit_transaction_recovered(
                    candidates,
                    &mut builder,
                    121_000.into(),
                    true,
                    10_000,
                )
                .unwrap();

            assert_eq!(
                builder.evm_mut().db_mut().basic(sender).unwrap().unwrap().nonce,
                if minimum_tip == 0 { 2 } else { 1 }
            );
            assert_eq!(builder.evm_mut().db_mut().basic(other).unwrap().unwrap().nonce, 1);
            let expected_attempts = if minimum_tip == 0 { 3 } else { 2 };
            assert_eq!(runtime.gas_used, expected_attempts * TX_GAS);
            assert_eq!(
                builder.attempts, expected_attempts as usize,
                "builder prefix bypasses the pool floor; low-tip pool transactions and their descendants must not execute",
            );
        }
    }

    #[test]
    fn retain_recent_bid_blocks_evicts_stale_entries_by_block_number() {
        let mut map = HashMap::new();
        let old_parent = B256::repeat_byte(0x11);
        let recent_parent = B256::repeat_byte(0x22);
        map.insert(old_parent, Arc::new(decoded_bid_at(100, old_parent)));
        map.insert(recent_parent, Arc::new(decoded_bid_at(110, recent_parent)));

        // min_block_number = 105: the block-100 entry is stale and must be evicted; the
        // block-110 entry is recent and must survive.
        retain_recent_bid_blocks(&mut map, 105);

        assert!(!map.contains_key(&old_parent), "stale BidBlock must be evicted");
        assert!(map.contains_key(&recent_parent), "recent BidBlock must be retained");
    }

    #[test]
    fn retain_recent_bid_blocks_keeps_entry_at_exact_threshold() {
        let mut map = HashMap::new();
        let parent = B256::repeat_byte(0x33);
        map.insert(parent, Arc::new(decoded_bid_at(105, parent)));

        retain_recent_bid_blocks(&mut map, 105);

        assert!(map.contains_key(&parent), "entry exactly at the threshold must be retained");
    }

    #[test]
    fn retain_recent_bid_blocks_is_a_noop_on_empty_map() {
        let mut map: HashMap<B256, Arc<DecodedBidBlock>> = HashMap::new();
        retain_recent_bid_blocks(&mut map, 1_000);
        assert!(map.is_empty());
    }

    #[test]
    fn interrupt_tally_accumulates_per_parent() {
        // The thrash ratio needs a per-block count, not a boolean: a block can have several bids
        // preempt each other in turn, and the seal path must still see a non-zero count.
        let mut map = HashMap::new();
        let parent_a = B256::repeat_byte(0x44);
        let parent_b = B256::repeat_byte(0x55);

        record_interrupt_tally(&mut map, parent_a, 200);
        record_interrupt_tally(&mut map, parent_a, 200);
        record_interrupt_tally(&mut map, parent_b, 201);

        assert_eq!(map[&parent_a], InterruptTally { block_number: 200, count: 2 });
        assert_eq!(
            map[&parent_b],
            InterruptTally { block_number: 201, count: 1 },
            "tallies must not bleed across parents"
        );
    }

    #[test]
    fn retain_recent_interrupt_tallies_evicts_stale_entries_by_block_number() {
        // Without pruning, every parent hash that ever saw an interrupt is kept for the process's
        // lifetime. Mirrors `retain_recent_bid_blocks`, including the inclusive threshold.
        let mut map = HashMap::new();
        let old_parent = B256::repeat_byte(0x66);
        let threshold_parent = B256::repeat_byte(0x77);
        let recent_parent = B256::repeat_byte(0x88);
        record_interrupt_tally(&mut map, old_parent, 100);
        record_interrupt_tally(&mut map, threshold_parent, 105);
        record_interrupt_tally(&mut map, recent_parent, 110);

        retain_recent_interrupt_tallies(&mut map, 105);

        assert!(!map.contains_key(&old_parent), "stale tally must be evicted");
        assert!(
            map.contains_key(&threshold_parent),
            "tally exactly at the threshold must be retained"
        );
        assert!(map.contains_key(&recent_parent), "recent tally must be retained");
    }

    #[test]
    fn interrupt_tally_lookup_of_unseen_parent_is_zero() {
        // The seal path reads this for every block, including the overwhelming majority that saw no
        // interrupt at all; an absent entry must read as 0, not as evidence of thrash.
        let map: HashMap<B256, InterruptTally> = HashMap::new();
        assert_eq!(map.get(&B256::repeat_byte(0x99)).map_or(0, |t| t.count), 0);
    }

    #[test]
    fn taking_an_interrupt_tally_is_exactly_once_per_parent() {
        // `take_interrupt_count` removes the entry so a retried build at the same height cannot
        // increment `bid_interrupt_wasted_total` twice for one block.
        let mut map = HashMap::new();
        let parent = B256::repeat_byte(0xaa);
        record_interrupt_tally(&mut map, parent, 300);
        record_interrupt_tally(&mut map, parent, 300);

        assert_eq!(map.remove(&parent).map_or(0, |t| t.count), 2, "first read sees the tally");
        assert_eq!(map.remove(&parent).map_or(0, |t| t.count), 0, "second read must see nothing");
    }
}
