//! Account-only view for latest RPC reads and the base nonce of pending pool transactions.
use crate::node::primitives::BscPrimitives;
use alloy_eips::{BlockId, BlockNumHash};
use alloy_primitives::{map::AddressMap, Address, U256};
use jsonrpsee::{core::RpcResult, proc_macros::rpc};
use parking_lot::{Mutex, RwLock};
use reth_chain_state::{BlockState, CanonicalInMemoryState};
use reth_provider::{
    AccountReader, BlockNumReader, DatabaseProviderFactory, StageCheckpointReader,
};
use reth_rpc_eth_api::{
    helpers::{EthState, SpawnBlocking},
    FullEthApiTypes,
};
use reth_stages_types::StageId;
use reth_storage_overlay::database_state_frontiers;
use reth_transaction_pool::TransactionPool;
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, watch};

type Chain = CanonicalInMemoryState<BscPrimitives>;
type Values = (u64, U256);

pub struct AccountDeltas<Eth, P> {
    eth: Eth,
    factory: P,
    chain: Chain,
    overlay: Arc<RwLock<Option<AccountOverlay>>>,
    worker: tokio::task::JoinHandle<()>,
}

impl<Eth, P> Drop for AccountDeltas<Eth, P> {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

#[rpc(server, namespace = "eth")]
pub trait AccountReads {
    #[method(name = "getTransactionCount")]
    async fn transaction_count(
        &self,
        address: Address,
        block_number: Option<BlockId>,
    ) -> RpcResult<U256>;

    #[method(name = "getBalance")]
    async fn balance(&self, address: Address, block_number: Option<BlockId>) -> RpcResult<U256>;
}

// Finish can be ahead of the durable state frontier. The intervening blocks mask writes
// to HashedAccounts, so the view must include them even when their headers are on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Frontiers {
    anchor: BlockNumHash,
    finish: BlockNumHash,
}

impl Frontiers {
    fn read(db: &(impl StageCheckpointReader + BlockNumReader)) -> Option<Self> {
        let (anchor, finish) = database_state_frontiers(db).ok()?;
        let execution = db.get_stage_checkpoint(StageId::Execution).ok()??;
        (execution.block_number == finish.number && anchor.number <= finish.number)
            .then_some(Self { anchor, finish })
    }
}

struct Delta {
    block: BlockNumHash,
    changes: Vec<(Address, Values)>,
}

// TODO: Bound accounts, touched and temporary rebuild memory under persistence lag.
// Disable the whole index on overflow. Evicting individual keys makes DB misses unsafe.
struct AccountOverlay {
    db: Frontiers,
    head: BlockNumHash,
    // A deletion is an explicit zero for both RPCs. Only a missing key can read through.
    accounts: AddressMap<(u64, Values)>,
    touched: VecDeque<(u64, Vec<Address>)>,
}

impl AccountOverlay {
    fn new(db: Frontiers) -> Self {
        Self { db, head: db.anchor, accounts: AddressMap::default(), touched: VecDeque::new() }
    }

    fn apply(&mut self, db: Frontiers, deltas: Vec<Delta>) {
        while self.touched.front().is_some_and(|(height, _)| *height <= db.anchor.number) {
            let (height, addresses) = self.touched.pop_front().expect("checked above");
            for address in addresses {
                // A newer block may have overwritten the same address, including a deletion.
                if self.accounts.get(&address).is_some_and(|(last, _)| *last == height) {
                    self.accounts.remove(&address);
                }
            }
        }
        self.db = db;
        for delta in deltas {
            let mut addresses = Vec::with_capacity(delta.changes.len());
            for (address, values) in delta.changes {
                self.accounts.insert(address, (delta.block.number, values));
                addresses.push(address);
            }
            self.touched.push_back((delta.block.number, addresses));
            self.head = delta.block;
        }
    }
}

// Notifications are wakeups only. Validate a single immutable parent chain down to the
// database anchor, including Finish, before trusting either positive or negative lookups.
fn prepare(
    head: &BlockState<BscPrimitives>,
    db: Frontiers,
    previous: Option<(BlockNumHash, Frontiers)>,
) -> Option<(bool, Vec<Delta>)> {
    let mut tip = BlockNumHash::new(head.number(), head.hash());
    let mut blocks = Vec::new();
    let mut finish_seen = false;
    let mut extend_from = None;
    for state in head.chain() {
        if tip.number <= db.anchor.number {
            break;
        }
        if state.number() != tip.number || state.hash() != tip.hash {
            return None;
        }
        finish_seen |= tip == db.finish;
        if let Some((old, frontiers)) = previous {
            if old == tip && frontiers.anchor.number <= db.anchor.number {
                extend_from = Some(blocks.len());
                // The rest of this immutable chain was already checked against this DB.
                if frontiers == db {
                    break;
                }
            }
        }
        let block = state.block_ref();
        blocks.push(block);
        tip = block.recovered_block().parent_num_hash();
    }
    let verified_prefix = previous == Some((tip, db)) && extend_from.is_some();
    if !verified_prefix && (tip != db.anchor || !(finish_seen || db.finish == db.anchor)) {
        return None;
    }
    if let Some(count) = extend_from {
        blocks.truncate(count);
    }
    let deltas = blocks
        .into_iter()
        .rev()
        .map(|block| {
            let changes = block
                .execution_outcome()
                .state
                .state()
                .iter()
                .map(|(address, account)| {
                    let values =
                        account.info.as_ref().map(|a| (a.nonce, a.balance)).unwrap_or_default();
                    (*address, values)
                })
                .collect();
            Delta { block: block.recovered_block().num_hash(), changes }
        })
        .collect();
    Some((extend_from.is_some(), deltas))
}

fn refresh<P>(chain: &Chain, factory: &P, cache: &RwLock<Option<AccountOverlay>>) -> Option<()>
where
    P: DatabaseProviderFactory,
    P::Provider: StageCheckpointReader + BlockNumReader,
{
    let head = chain.head_state()?;
    let db = Frontiers::read(&factory.database_provider_ro().ok()?)?;
    let previous = cache.read().as_ref().map(|view| (view.head, view.db));
    let (extend, deltas) = prepare(&head, db, previous)?;
    // One writer. Build replacements outside the lock on startup, reorg or missed history.
    if extend {
        let mut guard = cache.write();
        // parking_lot does not poison the lock. Leave None on unwind so a reader
        // can never see a partially applied block, even before the worker retries.
        let mut view = guard.take()?;
        view.apply(db, deltas);
        *guard = Some(view);
    } else {
        let mut view = AccountOverlay::new(db);
        view.apply(db, deltas);
        let old = cache.write().replace(view);
        drop(old);
    }
    metrics::gauge!("bsc.rpc.account_anchor").set(db.anchor.number as f64);
    metrics::gauge!("bsc.rpc.account_finish").set(db.finish.number as f64);
    metrics::gauge!("bsc.rpc.account_head").set(head.number() as f64);
    Some(())
}

struct WorkerStatus;

impl Drop for WorkerStatus {
    fn drop(&mut self) {
        metrics::gauge!("bsc.rpc.account_worker_alive").set(0.0);
        metrics::gauge!("bsc.rpc.account_overlay_ready").set(0.0);
    }
}

async fn run_worker<T: Clone>(
    mut canonical: broadcast::Receiver<T>,
    mut persisted: watch::Receiver<Option<BlockNumHash>>,
    cache: Arc<RwLock<Option<AccountOverlay>>>,
    refresh: impl FnOnce(&RwLock<Option<AccountOverlay>>) -> Option<()> + Clone + Send + 'static,
) {
    let _status = WorkerStatus;
    let mut retry = Duration::from_secs(1);
    metrics::gauge!("bsc.rpc.account_overlay_ready").set(0.0);
    loop {
        // The next refresh samples the whole current chain. Skip queued wakeups
        // before sampling, retaining any that arrive during the refresh.
        if !canonical.is_empty() {
            canonical = canonical.resubscribe();
        }
        persisted.borrow_and_update();
        metrics::gauge!("bsc.rpc.account_worker_alive").set(1.0);
        let (update, view) = (refresh.clone(), cache.clone());
        match tokio::task::spawn_blocking(move || update(&view)).await {
            Ok(result) => {
                if result.is_none() {
                    metrics::counter!("bsc.rpc.account_refresh_skipped").increment(1);
                }
                metrics::gauge!("bsc.rpc.account_overlay_ready").set(u8::from(result.is_some()));
                retry = Duration::from_secs(1);
            }
            Err(err) => {
                metrics::gauge!("bsc.rpc.account_worker_alive").set(0.0);
                metrics::gauge!("bsc.rpc.account_overlay_ready").set(0.0);
                let old = cache.write().take();
                drop(old);
                if err.is_cancelled() {
                    return;
                }
                tracing::warn!(%err, ?retry, "Account overlay refresh failed, rebuilding after backoff");
                tokio::time::sleep(retry).await;
                retry = (retry * 2).min(Duration::from_secs(30));
                continue;
            }
        }
        tokio::select! {
            event = canonical.recv() => {
                if matches!(event, Err(broadcast::error::RecvError::Closed)) { return }
            }
            result = persisted.changed() => if result.is_err() { return },
        }
    }
}

fn warn_fallback(query: &'static str) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let Some(mut last) = LAST.try_lock() else { return };
    if last.is_none_or(|time| time.elapsed() >= Duration::from_secs(60)) {
        *last = Some(Instant::now());
        drop(last);
        tracing::warn!(query, "Account overlay unavailable, falling back to RPC provider");
    }
}

impl<Eth, P> AccountDeltas<Eth, P>
where
    P: DatabaseProviderFactory + Clone + 'static,
    P::Provider: StageCheckpointReader + BlockNumReader + AccountReader,
{
    pub fn new(eth: Eth, factory: P, chain: Chain) -> Self {
        let overlay = Arc::new(RwLock::new(None));
        let state = chain.clone();
        let source = factory.clone();
        let worker = tokio::spawn(run_worker(
            chain.subscribe_canon_state(),
            chain.subscribe_persisted_block(),
            overlay.clone(),
            move |cache| refresh(&state, &source, cache),
        ));
        Self { eth, factory, chain, overlay, worker }
    }

    fn cached(&self, address: Address) -> Option<Values> {
        let head = self.chain.head_state()?;
        let guard = self.overlay.try_read()?;
        let view = guard.as_ref().filter(|view| view.head.hash == head.hash())?;
        let (_, values) = view.accounts.get(&address)?;
        (self.chain.chain_info().best_hash == head.hash()).then_some(*values)
    }

    async fn lookup(&self, address: Address, block: Option<BlockId>) -> Option<Values>
    where
        Eth: SpawnBlocking + 'static,
    {
        if !block.unwrap_or_default().is_latest() {
            return None;
        }
        // Keep hot hits off the blocking pool. A busy writer or a miss is retried on
        // the IO thread, which can wait for the lock without blocking the async runtime.
        if let Some(values) = self.cached(address) {
            metrics::counter!("bsc.rpc.account_deltas", "result" => "hit").increment(1);
            return Some(values);
        }
        let chain = self.chain.clone();
        let factory = self.factory.clone();
        let cache = self.overlay.clone();
        let result = self
            .eth
            .spawn_blocking_io(move |_| Ok(read_account(&chain, &factory, &cache, address)))
            .await
            .ok()
            .flatten();
        let label = match result {
            Some((_, true)) => "hit",
            Some((_, false)) => "db",
            None => {
                warn_fallback("latest");
                "fallback"
            }
        };
        metrics::counter!("bsc.rpc.account_deltas", "result" => label).increment(1);
        result.map(|(values, _)| values)
    }
}

fn read_account<P>(
    chain: &Chain,
    factory: &P,
    cache: &RwLock<Option<AccountOverlay>>,
    address: Address,
) -> Option<(Values, bool)>
where
    P: DatabaseProviderFactory,
    P::Provider: StageCheckpointReader + BlockNumReader + AccountReader,
{
    let target = chain.chain_info().best_hash;
    if chain.head_state()?.hash() != target {
        return None;
    }
    let expected = {
        let guard = cache.read();
        let view = guard.as_ref().filter(|view| view.head.hash == target)?;
        if let Some((_, values)) = view.accounts.get(&address) {
            return Some((*values, true));
        }
        view.db
    };
    // The miss belongs to this exact chain and pair of frontiers. Both the checkpoint
    // checks and account lookup use one read transaction, without holding the map lock.
    let db = factory.database_provider_ro().ok()?;
    if Frontiers::read(&db)? != expected {
        return None;
    }
    let values = db.basic_account(&address).ok()?.map(|a| (a.nonce, a.balance)).unwrap_or_default();
    (chain.chain_info().best_hash == target).then_some((values, false))
}

// A real pending block may contain changes absent from both the canonical chain and
// the pool. In that case let EthState resolve the provider's pending state.
fn read_pending_nonce<P>(
    chain: &Chain,
    factory: &P,
    cache: &RwLock<Option<AccountOverlay>>,
    pool: &impl TransactionPool,
    address: Address,
) -> Option<(u64, bool)>
where
    P: DatabaseProviderFactory,
    P::Provider: StageCheckpointReader + BlockNumReader + AccountReader,
{
    let head = chain.chain_info().best_hash;
    if chain.pending_block_num_hash().is_some() {
        return None;
    }
    let Some(((base, _), hit)) = read_account(chain, factory, cache, address) else {
        warn_fallback("pending_nonce");
        return None;
    };
    // Use the same gap handling as Reth. Delegate overflow to its standard RPC error path.
    let nonce = match pool.get_highest_consecutive_transaction_by_sender(address, base) {
        Some(last) => base.max(last.nonce().checked_add(1)?),
        None => base,
    };
    (chain.chain_info().best_hash == head && chain.pending_block_num_hash().is_none())
        .then_some((nonce, hit))
}

#[async_trait::async_trait]
impl<Eth, P> AccountReadsServer for AccountDeltas<Eth, P>
where
    Eth: EthState + FullEthApiTypes + 'static,
    P: DatabaseProviderFactory + Clone + 'static,
    P::Provider: StageCheckpointReader + BlockNumReader + AccountReader,
{
    async fn transaction_count(
        &self,
        address: Address,
        block_number: Option<BlockId>,
    ) -> RpcResult<U256> {
        if block_number.is_some_and(|block| block.is_pending()) {
            let chain = self.chain.clone();
            let factory = self.factory.clone();
            let cache = self.overlay.clone();
            let result = self
                .eth
                .spawn_blocking_io(move |eth| {
                    Ok(read_pending_nonce(&chain, &factory, &cache, eth.pool(), address))
                })
                .await
                .map_err(Into::into)?;
            let label = match result {
                Some((_, true)) => "hit",
                Some((_, false)) => "db",
                None => "provider",
            };
            metrics::counter!("bsc.rpc.pending_nonce", "result" => label).increment(1);
            if let Some((nonce, _)) = result {
                return Ok(U256::from(nonce));
            }
        } else if let Some((nonce, _)) = self.lookup(address, block_number).await {
            return Ok(U256::from(nonce));
        }
        let start = Instant::now();
        let result = EthState::transaction_count(&self.eth, address, block_number).await;
        metrics::histogram!("bsc.rpc.account_fallback_seconds", "method" => "nonce")
            .record(start.elapsed());
        result.map_err(Into::into)
    }

    async fn balance(&self, address: Address, block_number: Option<BlockId>) -> RpcResult<U256> {
        if let Some((_, balance)) = self.lookup(address, block_number).await {
            return Ok(balance);
        }
        let start = Instant::now();
        let result = EthState::balance(&self.eth, address, block_number).await;
        metrics::histogram!("bsc.rpc.account_fallback_seconds", "method" => "balance")
            .record(start.elapsed());
        result.map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BscBlock;
    use alloy_consensus::Header;
    use alloy_primitives::{keccak256, B256};
    use reth_chain_state::{ExecutedBlock, NewCanonicalChain};
    use reth_db::{tables, transaction::DbTxMut};
    use reth_primitives_traits::{Account, RecoveredBlock, SealedHeader};
    use reth_provider::{
        test_utils::{create_test_provider_factory, insert_headers},
        StageCheckpointWriter, StorageSettings, StorageSettingsCache,
    };
    use reth_stages_types::{FinishCheckpoint, StageCheckpoint};
    use reth_transaction_pool::{
        test_utils::{testing_pool, MockTransaction},
        TransactionOrigin,
    };
    use revm::{database::BundleState, state::AccountInfo};

    const A: Address = Address::repeat_byte(1);
    const B: Address = Address::repeat_byte(2);

    #[tokio::test]
    async fn worker_discards_failed_view_and_rebuilds_without_a_new_block() {
        let (_blocks, canonical) = broadcast::channel::<()>(1);
        let (disk, persisted) = watch::channel(None);
        let anchor = BlockNumHash::new(0, B256::ZERO);
        let db = Frontiers { anchor, finish: anchor };
        let cache = Arc::new(RwLock::new(Some(AccountOverlay::new(db))));
        let (events, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(run_worker(canonical, persisted, cache.clone(), move |view| {
            if view.read().is_some() {
                events.send(false).unwrap();
                panic!("injected refresh failure");
            }
            *view.write() = Some(AccountOverlay::new(db));
            events.send(true).unwrap();
            Some(())
        }));
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(attempts.recv().await, Some(false));
            assert_eq!(attempts.recv().await, Some(true));
        })
        .await
        .unwrap();
        assert_eq!(cache.read().as_ref().unwrap().db, db);
        drop(disk);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn worker_coalesces_lagged_wakeups_and_keeps_events_during_refresh() {
        let (blocks, canonical) = broadcast::channel(2);
        let (disk, persisted) = watch::channel(None);
        let (events, mut refreshes) = tokio::sync::mpsc::unbounded_channel();
        let burst = Arc::new(Mutex::new(Some((blocks, disk.clone()))));
        let worker =
            tokio::spawn(run_worker(canonical, persisted, Default::default(), move |_| {
                if let Some((blocks, updates)) = burst.lock().take() {
                    for n in 1..=10 {
                        blocks.send(n).unwrap();
                    }
                    updates.send(Some(BlockNumHash::new(5, B256::ZERO))).unwrap();
                }
                events.send(()).unwrap();
                Some(())
            }));
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(refreshes.recv().await, Some(()));
            assert_eq!(refreshes.recv().await, Some(()));
        })
        .await
        .unwrap();
        // The broadcast sender was dropped after the burst. Closing that channel
        // terminates the worker once all queued notifications have been handled.
        tokio::time::timeout(Duration::from_secs(5), worker).await.unwrap().unwrap();
        assert_eq!(refreshes.recv().await, None);
    }

    fn block(number: u64, parent_hash: B256, state: BundleState) -> ExecutedBlock<BscPrimitives> {
        let mut block = ExecutedBlock::<BscPrimitives> {
            recovered_block: Arc::new(RecoveredBlock::new_unhashed(
                BscBlock {
                    header: Header { number, parent_hash, ..Default::default() },
                    ..Default::default()
                },
                vec![],
            )),
            ..Default::default()
        };
        Arc::make_mut(&mut block.execution_output).state = state;
        block
    }

    fn update(address: Address, nonce: u64) -> BundleState {
        BundleState::builder(1..=1)
            .state_present_account_info(
                address,
                AccountInfo { nonce, balance: U256::from(100 - nonce), ..Default::default() },
            )
            .build()
    }

    #[test]
    fn trim_by_state_frontier_preserves_later_writes_and_deletions() {
        let id = |n| BlockNumHash::new(n, B256::with_last_byte(n as u8));
        let db = Frontiers { anchor: id(0), finish: id(2) };
        let mut view = AccountOverlay::new(db);
        let value = (7, U256::from(93));
        view.apply(
            db,
            vec![
                Delta { block: id(1), changes: vec![(A, value), (B, value)] },
                Delta { block: id(2), changes: vec![(A, (8, U256::from(92)))] },
            ],
        );
        assert_eq!(view.accounts[&B].1, value);
        view.apply(Frontiers { anchor: id(1), finish: id(2) }, vec![]);
        assert_eq!(view.accounts[&A].1, (8, U256::from(92)));
        assert!(!view.accounts.contains_key(&B));
        view.apply(
            Frontiers { anchor: id(2), finish: id(3) },
            vec![Delta { block: id(3), changes: vec![(A, Values::default())] }],
        );
        assert_eq!(view.accounts[&A].1, Values::default());
        assert_eq!(view.touched.len(), 1);
    }

    #[test]
    fn holes_and_competing_finish_are_rejected_and_reorg_rebuilds() {
        let zero = BlockNumHash::new(0, B256::ZERO);
        let db = Frontiers { anchor: zero, finish: zero };
        let base = Arc::new(BlockState::new(block(1, zero.hash, update(A, 1))));
        let child =
            BlockState::with_parent(block(2, base.hash(), update(B, 2)), Some(base.clone()));
        let previous = Some((BlockNumHash::new(1, base.hash()), db));
        let (extend, deltas) = prepare(&child, db, previous).unwrap();
        assert!(extend);
        assert_eq!(deltas.len(), 1);
        let old_head = BlockNumHash::new(2, B256::repeat_byte(33));
        let (extend, deltas) = prepare(&child, db, Some((old_head, db))).unwrap();
        assert!(!extend);
        assert_eq!(deltas.len(), 2);
        assert!(prepare(&child, Frontiers { finish: old_head, ..db }, None).is_none());
        let detached = BlockState::new(block(2, base.hash(), Default::default()));
        assert!(prepare(&detached, db, None).is_none());
        let broken = BlockState::with_parent(block(2, B256::ZERO, Default::default()), Some(base));
        assert!(prepare(&broken, db, None).is_none());
    }

    #[tokio::test]
    async fn pending_nonce_stops_at_gaps_and_yields_to_provider_pending_state() {
        use crate::{
            chainspec::{bsc::bsc_mainnet, BscChainSpec},
            node::evm::config::BscEvmConfig,
            rpc::transaction::BscTxEnvConverter,
        };
        use reth_network_api::noop::NoopNetwork;
        use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};

        let factory = create_test_provider_factory();
        let chain = Chain::empty();
        let head = block(1, B256::ZERO, update(A, 7));
        let header = head.recovered_block().clone_sealed_header();
        chain.update_chain(NewCanonicalChain::Commit { new: vec![head] });
        chain.set_canonical_head(header.clone());
        let genesis = BlockNumHash::new(0, B256::ZERO);
        let db = Frontiers { anchor: genesis, finish: genesis };
        let mut view = AccountOverlay::new(db);
        let (_, deltas) = prepare(&chain.head_state().unwrap(), db, None).unwrap();
        view.apply(db, deltas);
        let pool = testing_pool();
        // Give the provider a distinct nonce so an accidental fallback is observable.
        let spec = Arc::new(BscChainSpec::from(bsc_mainnet()));
        let provider = MockEthProvider::<BscPrimitives, _>::new().with_chain_spec((*spec).clone());
        provider.add_account(A, ExtendedAccount::new(15, U256::ZERO));
        let evm = BscEvmConfig::new(spec);
        let eth = reth::rpc::eth::core::EthApi::builder(
            provider,
            pool.clone(),
            NoopNetwork::default(),
            evm.clone(),
        )
        .map_converter(|r| r.with_tx_env_converter(BscTxEnvConverter(evm)))
        .build();
        let api = AccountDeltas::new(eth, factory, chain.clone());
        *api.overlay.write() = Some(view);
        let pending = || api.transaction_count(A, Some(BlockId::pending()));
        assert_eq!(pending().await.unwrap(), U256::from(7));
        for (nonce, expected) in [(10, 7), (7, 8), (8, 9), (9, 11)] {
            let tx = MockTransaction::eip1559().with_sender(A).with_nonce(nonce);
            pool.add_transaction(TransactionOrigin::External, tx).await.unwrap();
            assert_eq!(pending().await.unwrap(), U256::from(expected));
        }
        chain.set_pending_block(block(2, header.hash(), update(A, 15)));
        assert_eq!(pending().await.unwrap(), U256::from(15));
        assert_eq!(api.transaction_count(A, None).await.unwrap(), U256::from(7));
    }

    #[tokio::test]
    async fn snapshot_miss_and_masked_updates_survive_database_advancement() {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v2());
        let genesis = SealedHeader::seal_slow(Header::default());
        let chain = Chain::empty();
        let cache = RwLock::new(None);
        let mut headers = vec![genesis];
        for n in 1..=8 {
            let state = match n {
                1 => update(A, 7),
                2 => BundleState::builder(1..=1)
                    .state_original_account_info(B, AccountInfo { nonce: 9, ..Default::default() })
                    .build(),
                _ => Default::default(),
            };
            let next = block(n, headers.last().unwrap().hash(), state);
            headers.push(next.recovered_block().clone_sealed_header());
            chain.update_chain(NewCanonicalChain::Commit { new: vec![next] });
        }
        chain.set_canonical_head(headers[8].clone());
        insert_headers(&factory, &headers);
        let persist = |anchor, finish, execution| {
            let writer = factory.provider_rw().unwrap();
            writer
                .save_stage_checkpoint(
                    StageId::Finish,
                    StageCheckpoint::new(finish).with_finish_stage_checkpoint(FinishCheckpoint {
                        partial_state_trie: Some(anchor),
                    }),
                )
                .unwrap();
            writer
                .save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(execution))
                .unwrap();
            for (address, nonce) in
                [(A, if anchor == 0 { 6 } else { 7 }), (B, 9), (Address::ZERO, 11)]
            {
                writer
                    .tx_ref()
                    .put::<tables::HashedAccounts>(
                        keccak256(address),
                        Account { nonce, balance: U256::from(100 - nonce), ..Default::default() },
                    )
                    .unwrap();
            }
            writer.commit().unwrap();
        };
        let read = |address| read_account(&chain, &factory, &cache, address);
        let pool = testing_pool();
        let tx = MockTransaction::eip1559().with_sender(A).with_nonce(7);
        pool.add_transaction(TransactionOrigin::External, tx).await.unwrap();
        let pending = || read_pending_nonce(&chain, &factory, &cache, &pool, A);
        persist(0, 2, 2);
        refresh(&chain, &factory, &cache).unwrap();
        assert_eq!(pending(), Some((8, true)));
        assert_eq!(read(A), Some(((7, U256::from(93)), true)));
        assert_eq!(read(B), Some((Values::default(), true)));
        assert_eq!(read(Address::ZERO), Some(((11, U256::from(89)), false)));
        persist(1, 3, 3);
        assert_eq!(read(Address::ZERO), None);
        refresh(&chain, &factory, &cache).unwrap();
        assert_eq!(read(A), Some(((7, U256::from(93)), false)));
        assert_eq!(pending(), Some((8, false)));
        assert_eq!(read(B), Some((Values::default(), true)));
        persist(1, 3, 4);
        assert_eq!(read(A), None);
        assert_eq!(pending(), None);
        assert!(refresh(&chain, &factory, &cache).is_none());
        chain.set_canonical_head(headers[7].clone());
        assert_eq!(read(B), None);
    }
}
