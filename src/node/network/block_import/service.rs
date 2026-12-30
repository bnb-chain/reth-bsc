use super::{
    config::BlockSyncConfig,
    future_payload,
    handle::ImportHandle,
    header_validation::{validate_for_relay, RelayValidation},
    metrics::Queue,
    propagation::{self, PropagationSender},
    publication::Publication,
    IMPORT_QUEUE_CAPACITY,
};
use crate::{
    chainspec::BscChainSpec,
    consensus::{parlia::vote_pool, ParliaConsensusErr},
    hardforks::BscHardforks,
    node::{
        consensus::{BscConsensus, BscForkChoiceEngine, MAX_FORKCHOICE_ATTEMPTS},
        engine::BscBuiltPayload,
        engine_api::{payload::BscPayloadTypes, validator::validate_bal_attachment},
        evm::util::insert_header_to_cache_with_hash,
        miner::{bid_block::DecodedBidBlock, startup_diagnostics},
        network::{bsc_protocol::registry, evn, BscNetworkPrimitives, BscNewBlock},
    },
    BscBlock, BscBlockBody, BscPrimitives,
};
use alloy_consensus::{BlockBody, Header};
use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{map::B256Map, Address, B256, U128, U256};
use alloy_rpc_types_engine::{ForkchoiceState, PayloadStatusEnum};
use futures::{future::Either, stream::FuturesUnordered, FutureExt, StreamExt};
use parking_lot::RwLock;
use reth::{consensus::HeaderValidator, network::cache::LruCache};
use reth_engine_primitives::{ConsensusEngineHandle, EngineTypes};
use reth_engine_tree::engine::{EngineApiRequest, LocalBlockOutcome};
use reth_eth_wire::{BlockHashNumber, GetBlockHeaders, NewBlock};
use reth_eth_wire_types::broadcast::NewBlockHashes;
use reth_network::{
    import::{BlockImportError, BlockImportEvent, BlockImportOutcome, BlockValidation},
    message::{BlockRequest, NewBlockMessage, PeerMessage, PeerResponse},
    BlockAnnouncementGuard, FetchClient, NetworkHandle,
};
use reth_network_api::{PeerId, Peers, ReputationChangeKind};
use reth_node_ethereum::EthEngineTypes;
use reth_payload_builder_primitives::Events;
use reth_payload_primitives::{BuiltPayload, BuiltPayloadExecutedBlock, PayloadTypes};
use reth_primitives_traits::{AlloyBlockHeader, Block, NodePrimitives, SealedBlock, SealedHeader};
use reth_provider::{
    BlockHashReader, BlockNumReader, BlockReaderIdExt, CanonStateNotification,
    CanonStateNotifications, HeaderProvider, ReceiptProvider,
};
use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::{
    mpsc::{self, OwnedPermit, Receiver},
    oneshot,
};
use tokio_stream::wrappers::{errors::BroadcastStreamRecvError, BroadcastStream};
use tracing::Instrument;

/// Network message containing a new block
pub(crate) type BlockMsg = NewBlockMessage<BscNewBlock>;

/// Import outcome for a block
pub(crate) type Outcome = BlockImportOutcome<BscNewBlock>;

/// Import event for a block
pub(crate) type ImportEvent = BlockImportEvent<BscNewBlock>;

/// Future that processes a block import and returns its outcome
type ImportFut = Pin<Box<dyn Future<Output = Option<Outcome>> + Send>>;
type RemoteImportFut = Pin<Box<dyn Future<Output = RemoteImportResult> + Send>>;

/// Completion metadata stays with its future so only its own dedup entry is released.
struct RemoteImportResult {
    hash: B256,
    outcome: Option<Outcome>,
}

/// Waiting for the clock or a deferred parent consumes retry capacity only.
struct DeferredImport {
    block: BlockMsg,
    peer: PeerId,
    fetched: bool,
    deadline: tokio::time::Instant,
    reservation: future_payload::Reservation,
}

/// Channel message type for incoming blocks
pub(crate) type IncomingBlock = (BlockMsg, PeerId);

/// Channel message type for incoming mined blocks
pub(crate) type IncomingMinedBlock = (BscBuiltPayload, BlockMsg);

/// A selected, sealed BEP-675 bid. Broadcast needs the attachment before local execution.
#[derive(Debug)]
pub(crate) struct IncomingBidBlock {
    sealed: SealedBlock<BscBlock>,
    builder: Address,
    bid_hash: B256,
    gas_fee: U256,
    system_tx_start: usize,
    block_access_list: Option<alloy_primitives::Bytes>,
}

/// Locally produced blocks share a bounded ingress, isolated from remote announcements.
/// The variants retain separate handlers: sharing capacity does not make a BidBlock an
/// executed payload. BidBlocks broadcast before validation; fallback blocks validate first.
#[derive(Debug)]
pub(crate) enum IncomingLocalBlock {
    Mined(Box<IncomingMinedBlock>),
    Bid(Box<IncomingBidBlock>),
    /// The submit_built_payload=false fallback: ask Engine to validate before propagation.
    Unexecuted(BlockMsg),
}

impl IncomingLocalBlock {
    pub(crate) fn bid(sealed: SealedBlock<BscBlock>, bid: &DecodedBidBlock) -> Self {
        Self::Bid(Box::new(IncomingBidBlock {
            sealed,
            builder: bid.builder,
            bid_hash: bid.hash(),
            gas_fee: bid.gas_fee,
            system_tx_start: bid.system_tx_start,
            block_access_list: bid.block_access_list.clone(),
        }))
    }
}

/// Channel message type for incoming block hashes
pub(crate) type IncomingHashes = (NewBlockHashes, PeerId);

/// Size of the LRU cache for processed blocks.
const LRU_PROCESSED_BLOCKS_SIZE: u32 = 100;
/// Remote new-payload/fork-choice futures retained while waiting on the Engine.
/// For example, with 32 unfinished remote imports, the next near-head block is rejected
/// (and counted/logged) until a slot frees. Excludes local imports and staged-sync downloads.
const MAX_PENDING_IMPORTS: usize = 32;
/// Maximum items processed per source in one poll before yielding to other work.
/// For example, 100 queued network messages get at most 32 turns before local/hash work.
/// This is per source, not a total concurrency cap; one hashes message may contain many hashes.
const POLL_BATCH: usize = 32;
/// Bound the entire local handoff, including stale-head re-evaluation; not a fixed delay.
const LOCAL_IMPORT_TIMEOUT: Duration = Duration::from_secs(5);
/// Geth's default backward window, retained for default-policy regression assertions.
#[cfg(test)]
const MAX_UNCLE_DISTANCE: u64 = 11;
/// Default boundary used by existing pipeline regression tests. Runtime uses max-depth.
#[cfg(test)]
const PIPELINE_TRIGGER_DELTA: u64 =
    crate::node::network::block_import::fork_recover::MAX_FORK_DEPTH;

/// Blocks further than this behind the canonical head are dropped on arrival. Without this
/// guard, proof workers open read transactions against cold historical trie pages, blocking
/// until db.read-transaction-timeout (5 min default) is hit.
const MAX_STALE_BLOCK_DISTANCE: u64 = 64;

/// Only used when an ordinary peer wins the race for a full NewBlock. The import
/// actor and the validation worker can finish in either order. Whichever arrives
/// second relays the checked block, without waiting for the other on the import path.
struct PendingRelay {
    packet: Arc<BscNewBlock>,
    first: OnceLock<RelayEvent>,
}

enum RelayEvent {
    Trusted(PeerId),
    BodyChecked,
}

impl PendingRelay {
    // Compare the normalized data covered by the first packet's checks. A missing
    // sidecar list and an empty list are equivalent. Peers may report different TD.
    fn matches(&self, packet: &BscNewBlock) -> bool {
        let original = &self.packet.0.block;
        let incoming = &packet.0.block;
        original.header == incoming.header
            && original.body.inner == incoming.body.inner
            && original.body.sidecars.as_deref().unwrap_or_default()
                == incoming.body.sidecars.as_deref().unwrap_or_default()
    }

    fn body_checked(&self) -> Option<PeerId> {
        match self.first.get_or_init(|| RelayEvent::BodyChecked) {
            RelayEvent::Trusted(peer) => Some(*peer),
            RelayEvent::BodyChecked => None,
        }
    }

    fn trusted_copy(&self, peer: PeerId) -> bool {
        matches!(self.first.get_or_init(|| RelayEvent::Trusted(peer)), RelayEvent::BodyChecked)
    }
}

/// A service that handles bidirectional block import communication with the network.
/// It receives new blocks from the network via `from_network` channel and sends back
/// import outcomes via `to_network` channel.
pub struct ImportService<Provider>
where
    Provider: BlockNumReader + HeaderProvider + Clone,
{
    /// The handle to communicate with the engine service
    engine: ConsensusEngineHandle<BscPayloadTypes>,
    /// The fork choice engine for BSC
    forkchoice_engine: BscForkChoiceEngine<Provider>,
    /// Cheap header/parent checks before diffusion, without waiting for child execution.
    propagation_consensus: BscConsensus<BscChainSpec>,
    /// Receive the new block from the network
    from_network: Receiver<IncomingBlock>,
    /// Local blocks, isolated from remote ingress and backpressured by propagation.
    from_local: Receiver<IncomingLocalBlock>,
    /// Receive block hashes from the network for downloading
    from_hashes: Receiver<IncomingHashes>,
    /// Send the event of the import to the network
    to_network: PropagationSender,
    /// Snapshot context for authenticating peer headers before propagation.
    relay_snapshots: Option<Arc<dyn crate::consensus::parlia::SnapshotProvider + Send + Sync>>,
    /// Bound concurrent blocking header/snapshot verification jobs.
    relay_validation_slots: Arc<tokio::sync::Semaphore>,
    /// Pending block imports.
    pending_imports: FuturesUnordered<RemoteImportFut>,
    deferred_imports: VecDeque<DeferredImport>,
    deferred_tick: tokio::time::Interval,
    /// Each local fallback holds a propagation permit until validation finishes, bounding
    /// these futures by the local output capacity independently of remote imports.
    pending_local_imports: FuturesUnordered<ImportFut>,
    sync_config: Arc<BlockSyncConfig>,
    /// Near-head single-block downloads do not occupy ancestor recovery slots.
    head_fetches: super::head_fetch::HeadFetches,
    /// Cache of processed block hashes to avoid reprocessing the same block.
    processed_blocks: LruCache<B256>,
    /// One entry per remote import, bounded by MAX_PENDING_IMPORTS and removed on completion.
    queued_blocks: B256Map<Option<Arc<PendingRelay>>>,
    /// Heads currently being fork-recovered. Prevents duplicate spawned tasks
    /// when the same head is announced repeatedly.
    recovering_heads: crate::node::network::block_import::fork_recover::RecoveringHeads,
    /// Heads whose most recent recovery attempt failed. Suppresses
    /// re-spawning recovery until the cooldown elapses. Prevents storm
    /// behaviour when the 3s head-announce tick re-announces the same
    /// unreachable head.
    failed_heads: crate::node::network::block_import::fork_recover::FailedHeadsCooler,
    /// Admits one ancestor recovery at a time. Concurrent recoveries walk
    /// near-identical ranges, so the extra ones are pure duplicated work — see
    /// [`fork_recover::RecoveryGate`] and bnb-chain/reth-bsc#456.
    ///
    /// [`fork_recover::RecoveryGate`]: crate::node::network::block_import::fork_recover::RecoveryGate
    recovery_gate: crate::node::network::block_import::fork_recover::RecoveryGate,
    /// Payload-validated branch cursors, independent of canonical selection.
    recovery_checkpoints: crate::node::network::block_import::fork_recover::RecoveryCheckpoints,
    /// Periodic timer for head announcement.
    announce_interval: tokio::time::Interval,
    /// Installed by the BSC node builder together with the actual ETH hash source.
    publication: Option<Publication>,
    canonical_notifications: Option<BroadcastStream<CanonStateNotification<BscPrimitives>>>,
    pending_canonical: Option<PendingCanonical>,
}

/// One existing notification, consumed incrementally without cloning its execution data. The
/// retained network cache receives only hash/header/body/TD, never this chain or its state.
struct PendingCanonical {
    notification: CanonStateNotification<BscPrimitives>,
    after: Option<u64>,
    reverting: bool,
}

impl PendingCanonical {
    fn next_hash(&mut self) -> Option<(B256, u64, bool)> {
        loop {
            let chain = if self.reverting {
                self.notification.reverted()
            } else {
                Some(self.notification.committed())
            };
            let next = chain.as_ref().and_then(|chain| {
                use std::ops::Bound::{Excluded, Unbounded};
                chain
                    .blocks()
                    .range((self.after.map_or(Unbounded, Excluded), Unbounded))
                    .next()
                    .map(|(number, block)| (*number, block.hash()))
            });
            if let Some((number, hash)) = next {
                self.after = Some(number);
                return Some((hash, number, self.reverting));
            }
            if !self.reverting {
                return None;
            }
            self.reverting = false;
            self.after = None;
        }
    }
}

/// Log a `recover_ancestors` error at a level matching its severity.
///
/// `ImportHalted` with committed progress is the expected outcome whenever the
/// engine wants ancestors deeper than this walk reached: the attempt still
/// advanced the canonical tip, so the next one starts closer. Logging it at
/// `warn` alongside genuine failures is what made bnb-chain/reth-bsc#456 look
/// like thousands of failed recoveries rather than incremental progress.
fn log_recovery_error(
    err: &crate::node::network::block_import::fork_recover::ForkRecoverError,
    head_hash: B256,
    head_num: u64,
    source: &'static str,
) {
    use crate::node::network::block_import::fork_recover::ForkRecoverError;
    match err {
        ForkRecoverError::BelowFinalized { base, finalized } => {
            tracing::debug!(
                target: "bsc::block_import",
                %head_hash,
                head_num,
                base,
                finalized,
                source,
                "Skipping recovery below local finality"
            );
        }
        ForkRecoverError::ImportHalted { num, committed: Some(committed) } => {
            tracing::info!(
                target: "bsc::block_import",
                %head_hash,
                head_num,
                halted_at = num,
                committed,
                source,
                "Fork recovery committed partial progress"
            );
        }
        _ => {
            tracing::warn!(
                target: "bsc::block_import",
                %head_hash,
                head_num,
                error = %err,
                source,
                "Fork recovery failed"
            );
        }
    }
}

/// Pick a peer to route `GetBlocksByRange` to. Only bsc/2 peers qualify —
/// bsc/1 peers don't speak `GetBlocksByRange` and would kick us with
/// `SubprotocolSpecific`.
///
/// Only the announcing peer is eligible: it is the one peer known to have
/// the block. Routing the request to an arbitrary bsc/2 peer asks a node
/// that may have never seen the hash; geth answers `GetBlocksByRange` for
/// an unknown start block with an error and disconnects the requester
/// (`DiscSubprotocolError`), so every misrouted request costs us a peer.
/// If the announcer does not speak bsc/2, wait for another eligible announcement.
fn resolve_bsc_peer_static(announcer: PeerId) -> Option<PeerId> {
    crate::node::network::bsc_protocol::registry::is_v2_peer(announcer).then_some(announcer)
}

/// Recheck the complete target while independent ancestor requests are pending.
/// Header availability is only a prompt to ask Engine, never execution evidence.
async fn validate_target_during_recovery<P: HeaderProvider<Header = Header>>(
    block: BscBlock,
    provider: &P,
    engine: ConsensusEngineHandle<BscPayloadTypes>,
    recovery: impl Future<Output = Result<(), super::fork_recover::ForkRecoverError>>,
) -> Result<(), super::fork_recover::ForkRecoverError> {
    let header = &block.header;
    let block_hash = header.hash_slow();
    let block_number = header.number;
    tokio::pin!(recovery);
    let mut recovery_result = None;
    let mut probes = FuturesUnordered::new();
    let mut ticks = tokio::time::interval_at(
        tokio::time::Instant::now() + std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(50),
    );
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        // Keep at most one target request in flight, including when
        // recovery finishes while Engine is still processing a probe.
        if recovery_result.is_some() && probes.is_empty() {
            let engine = engine.clone();
            let payload =
                BscPayloadTypes::block_to_payload(block.clone().seal_unchecked(block_hash), None);
            probes.push(async move { engine.new_payload(payload).await }.boxed());
        }
        tokio::select! {
            result = &mut recovery, if recovery_result.is_none() => {
                recovery_result = Some(result);
            }
            status = probes.next(), if !probes.is_empty() => {
                match status.expect("one target probe") {
                    Ok(status) if matches!(status.status, PayloadStatusEnum::Valid) => {
                        if recovery_result.is_none() {
                            tracing::info!(target: "bsc::fork_recover", %block_hash, block_number,
                                "Target became Valid; canceling pending ancestor recovery");
                        }
                        break Ok(());
                    },
                    Ok(status) if matches!(status.status, PayloadStatusEnum::Invalid { .. }) => {
                        break Err(super::fork_recover::ForkRecoverError::ImportInvalid {
                            num: block_number, reason: format!("{:?}", status.status),
                        });
                    }
                    _ => {
                        if let Some(result) = recovery_result.take() {
                            break result.and_then(|_| Err(super::fork_recover::ForkRecoverError::ImportHalted {
                                num: block_number, committed: None,
                            }));
                        }
                    }
                }
            }
            _ = ticks.tick(), if probes.is_empty() && recovery_result.is_none() => {
                if provider.header(header.parent_hash).ok().flatten().is_some() {
                    let engine = engine.clone();
                    let payload = BscPayloadTypes::block_to_payload(
                        block.clone().seal_unchecked(block_hash), None,
                    );
                    probes.push(async move { engine.new_payload(payload).await }.boxed());
                }
            }
        }
    }
}

impl<Provider> ImportService<Provider>
where
    Provider: BlockNumReader
        + BlockHashReader
        + HeaderProvider<Header = Header>
        + ReceiptProvider
        + Clone
        + Send
        + Sync
        + 'static,
{
    /// Create a new block import service
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        provider: Provider,
        chain_spec: Arc<BscChainSpec>,
        engine: ConsensusEngineHandle<BscPayloadTypes>,
        from_network: Receiver<IncomingBlock>,
        from_local: Receiver<IncomingLocalBlock>,
        from_hashes: Receiver<IncomingHashes>,
        to_network: PropagationSender,
    ) -> Self {
        let propagation_consensus = BscConsensus::new(chain_spec.clone());
        let forkchoice_engine = BscForkChoiceEngine::new(provider, engine.clone(), chain_spec);

        if let Err(e) = crate::shared::set_fork_choice_engine(forkchoice_engine.clone()) {
            tracing::warn!(target: "bsc::block_import", error = %e, "Fork choice engine already initialized; skipping global set");
        }

        let sync_config = Arc::new(BlockSyncConfig::default());
        Self {
            engine: engine.clone(),
            forkchoice_engine,
            propagation_consensus,
            from_network,
            from_local,
            from_hashes,
            to_network,
            relay_snapshots: crate::shared::get_snapshot_provider().cloned(),
            relay_validation_slots: Arc::new(tokio::sync::Semaphore::new(
                std::thread::available_parallelism().map_or(1, |n| n.get()),
            )),
            pending_imports: FuturesUnordered::new(),
            deferred_imports: VecDeque::new(),
            deferred_tick: {
                let mut tick = tokio::time::interval(future_payload::RETRY_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                tick
            },
            pending_local_imports: FuturesUnordered::new(),
            head_fetches: super::head_fetch::HeadFetches::new(sync_config.clone()),
            sync_config: sync_config.clone(),
            processed_blocks: LruCache::new(LRU_PROCESSED_BLOCKS_SIZE),
            queued_blocks: B256Map::default(),
            recovering_heads:
                crate::node::network::block_import::fork_recover::new_recovering_heads(
                    LRU_PROCESSED_BLOCKS_SIZE,
                ),
            failed_heads: crate::node::network::block_import::fork_recover::new_failed_heads_cooler(
                LRU_PROCESSED_BLOCKS_SIZE,
            ),
            recovery_gate: sync_config.recovery_gate.clone(),
            publication: None,
            canonical_notifications: None,
            pending_canonical: None,
            recovery_checkpoints:
                crate::node::network::block_import::fork_recover::RecoveryCheckpoints::new(
                    LRU_PROCESSED_BLOCKS_SIZE,
                ),
            announce_interval: {
                // 3s ≈ 6-7 BSC slots (450ms each). Fast enough to break fork
                // livelocks, slow enough to be negligible overhead.
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(3));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval
            },
        }
    }

    pub(crate) fn with_sync_config(mut self, config: Arc<BlockSyncConfig>) -> Self {
        self.recovery_gate = config.recovery_gate.clone();
        self.head_fetches = super::head_fetch::HeadFetches::new(config.clone());
        self.sync_config = config;
        self
    }

    fn send_remote_event(&self, mut event: ImportEvent) {
        if self
            .publication
            .as_ref()
            .is_some_and(|publication| !publication.prepare_event(&mut event))
        {
            return;
        }
        self.to_network.send_remote(event);
    }

    pub(crate) fn with_publication(
        mut self,
        publication: Publication,
        notifications: CanonStateNotifications<BscPrimitives>,
    ) -> Self {
        self.publication = Some(publication);
        self.canonical_notifications = Some(BroadcastStream::new(notifications));
        self
    }

    /// Process a new payload and return the outcome
    fn new_payload(&self, block: BlockMsg, peer_id: PeerId) -> ImportFut {
        // Local fallback already owns its propagation permit. It still goes through
        // full Engine validation, but must not enter the remote relay queue.
        self.new_payload_inner(block, peer_id, false, None)
    }

    fn new_payload_inner(
        &self,
        mut block: BlockMsg,
        peer_id: PeerId,
        fetched: bool,
        early_announced: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> ImportFut {
        let early_eligible =
            early_announced.is_some() && !fetched && self.can_propagate_before_import(&block);
        let engine = self.engine.clone();
        let forkchoice_engine = self.forkchoice_engine.clone();
        let recovering_heads = self.recovering_heads.clone();
        let failed_heads = self.failed_heads.clone();
        let recovery_gate = self.recovery_gate.clone();
        let sync_config = self.sync_config.clone();
        let publication = self.publication.clone();
        let provider = self.forkchoice_engine.provider.clone();
        let chain_spec = self.forkchoice_engine.chain_spec().clone();
        // Networking is built before consensus initializes the global provider.
        let snapshots = self
            .relay_snapshots
            .clone()
            .or_else(|| crate::shared::get_snapshot_provider().cloned());
        let pending_relay = self.queued_blocks.get(&block.hash).and_then(Clone::clone);
        let validation_slots = self.relay_validation_slots.clone();
        let to_network = self.to_network.remote_sender();
        let recovery_checkpoints = self.recovery_checkpoints.clone();

        let announced_hash = block.hash;
        let block_hash = block.block.0.block.header.hash_slow();
        tracing::debug!(target: "bsc::block_import", "New payload: block = ({:?}, {:?}), peer_id = {:?}", block.block.0.block.header.number, block_hash, peer_id);
        let admitted_at = std::time::Instant::now();
        Box::pin(async move {
            startup_diagnostics::import_started(block_hash);
            if announced_hash != block_hash {
                tracing::warn!(
                    target: "bsc::block_import",
                    number = block.block.0.block.header.number,
                    announced_hash = %announced_hash,
                    computed_hash = %block_hash,
                    peer_id = %peer_id,
                    "Rejecting new payload with mismatched announced hash"
                );
                return Outcome {
                    peer: peer_id,
                    result: Err(BlockImportError::Other(
                        std::io::Error::other(format!(
                            "announced block hash {announced_hash} does not match computed header hash {block_hash}"
                        ))
                        .into(),
                    )),
                }
                .into();
            }

            let sealed_block = block.block.0.block.clone().seal_unchecked(block_hash);
            let sealed_block = if let Some(early_announced) = early_announced {
                let permit = validation_slots.acquire_owned().await.ok()?;
                let early = publication
                    .as_ref()
                    .filter(|_| !fetched)
                    .and_then(|p| Some((p.retained.early.clone()?, p.clone(), block.clone())));
                let validation = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let result = validate_for_relay(
                        &sealed_block,
                        &provider,
                        chain_spec,
                        snapshots.as_deref(),
                        || {
                            if let Some((relay, publication, block)) = early {
                                let source = pending_relay
                                    .and_then(|pending| pending.body_checked())
                                    .unwrap_or(peer_id);
                                relay.relay(
                                    source,
                                    block,
                                    || provider.chain_info().ok(),
                                    |hash| publication.anchor_td(hash),
                                );
                            }
                        },
                    );
                    (sealed_block, result)
                })
                .await;
                let (sealed_block, validation) = match validation {
                    Ok((sealed_block, Ok(validation))) => (sealed_block, validation),
                    Ok((_, Err(error))) => {
                        return Some(Outcome { peer: peer_id, result: Err(error) });
                    }
                    Err(error) => {
                        tracing::warn!(target: "bsc::block_import", %error, "Header validation task failed");
                        return None;
                    }
                };
                if !fetched && validation == RelayValidation::Valid {
                    startup_diagnostics::RelayStage::HeaderValid.observe(block_hash);
                }
                let header_announced = early_eligible &&
                    validation == RelayValidation::Valid &&
                    publication.as_ref().is_none_or(|p| {
                        p.prepare_full(&mut block) && p.full_ready(block.clone()).is_some()
                    });
                if header_announced {
                    if let Err(error) = Self::transfer_to_evn_peers_with_publication(
                        block.clone(),
                        publication.clone(),
                    ) {
                        tracing::debug!(target: "bsc::block_import", %error, "EVN relay unavailable");
                    }
                    let sent = to_network.send_remote(BlockImportEvent::Announcement(
                        BlockValidation::ValidHeader { block: block.clone() },
                    ));
                    early_announced.store(sent, std::sync::atomic::Ordering::Relaxed);
                }

                sealed_block
            } else {
                sealed_block
            };

            let header = sealed_block.header().clone();
            let payload = BscPayloadTypes::block_to_payload(sealed_block, block.block.1.clone());
            let new_payload_started = std::time::Instant::now();
            let result =
                future_payload::submit(&engine, payload, &forkchoice_engine.future_payloads).await;
            startup_diagnostics::new_payload_finished(block_hash, new_payload_started.elapsed());
            if admitted_at.elapsed() >= std::time::Duration::from_millis(500) {
                tracing::info!(target: "bsc::block_import", %block_hash, block_number = header.number,
                    %peer_id, fetched, queue_ms = new_payload_started.duration_since(admitted_at).as_millis() as u64,
                    engine_ms = new_payload_started.elapsed().as_millis() as u64, result = ?result,
                    "Slow remote payload validation");
            }
            match result {
                Ok(payload_status) => {
                    match payload_status.status {
                        PayloadStatusEnum::Valid => {
                            tracing::debug!(target: "bsc::block_import", "New payload is valid, block_hash = {:?}, block_number = {}, peer_id = {:?}", block.hash, header.number, peer_id);
                            if !fetched {
                                startup_diagnostics::RelayStage::PayloadValid.observe(block_hash);
                            }
                            // handle fork choice update with valid payload
                            if let Err(e) = forkchoice_engine.update_forkchoice(&header).await {
                                tracing::warn!(target: "bsc::block_import", "Failed to update fork choice: {}", e);
                                if fetched {
                                    return None;
                                }
                            } else {
                                if !fetched {
                                    startup_diagnostics::RelayStage::ForkchoiceReturned
                                        .observe(block_hash);
                                }
                                tracing::debug!(target: "bsc::block_import", "Succeed to update fork choice for new payload: number = {:?}, hash = {:?}", header.number, block_hash);
                            }
                            if fetched && publication.is_none() {
                                match fetched_block_td(&forkchoice_engine, &header).await {
                                    Ok(Some(td)) => Arc::make_mut(&mut block.block).0.td = td,
                                    Ok(None) => {
                                        tracing::debug!(target: "bsc::block_import", %block_hash, "Imported fetched block without local parent TD; suppressing propagation");
                                        return None;
                                    }
                                    Err(error) => {
                                        tracing::warn!(target: "bsc::block_import", %block_hash, %error, "Cannot derive fetched block TD; suppressing propagation");
                                        return None;
                                    }
                                }
                            }
                            let validation = if fetched {
                                // The fetched header is only eligible for full diffusion after
                                // Engine has checked the seal and execution, and TD is known.
                                BlockValidation::ValidHeader { block }
                            } else {
                                BlockValidation::ValidBlock { block }
                            };
                            Outcome { peer: peer_id, result: Ok(validation) }.into()
                        }
                        PayloadStatusEnum::Invalid { validation_error } => {
                            // Do NOT penalize the peer for Invalid blocks.
                            //
                            // In BSC's PoSA with devp2p block propagation, Invalid
                            // frequently results from timing issues during concurrent
                            // reorgs — the block itself is legitimate but was executed
                            // against the wrong state. Penalizing the peer with BadBlock
                            // (-16384 reputation) for this drains peers rapidly,
                            // especially under BSC's fast block time (0.45s), where
                            // concurrent forks are routine.
                            //
                            // This aligns with geth's behavior: geth's fetcher only
                            // drops a peer when header verification fails
                            // (verifyHeader), never when block execution fails
                            // (insertChain). Truly malicious peers are still caught by
                            // the network layer's BadMessage / BadProtocol penalties.
                            tracing::debug!(
                                target: "bsc::block_import",
                                block_hash = %header.hash_slow(),
                                block_number = header.number,
                                %validation_error,
                                peer = %peer_id,
                                "New payload returned Invalid - not penalizing peer"
                            );
                            None
                        }
                        PayloadStatusEnum::Syncing => {
                            // Parent block is missing. Launch fork-aware ancestor
                            // recovery rather than a naive range fetch + premature
                            // FCU. The recovery task also owns the final FCU.
                            let block_number = header.number;
                            tracing::info!(
                                target: "bsc::block_import",
                                %block_hash,
                                block_number,
                                parent_hash = %header.parent_hash,
                                peer = %peer_id,
                                "New payload returned Syncing - recovering missing ancestors"
                            );

                            if failed_heads.is_cooling(&block_hash) {
                                tracing::debug!(
                                    target: "bsc::block_import",
                                    %block_hash,
                                    block_number,
                                    "Skipping fork recovery: head is in cooldown after recent failure"
                                );
                                return None;
                            }

                            // Single-flight: an in-flight recovery already walks back
                            // to the same common ancestor, so a second one for a head
                            // a few blocks higher is duplicated work, not progress.
                            let permit = match recovery_gate.try_acquire(block_number) {
                                Ok(permit) => permit,
                                Err(in_flight_head) => {
                                    tracing::debug!(
                                        target: "bsc::block_import",
                                        %block_hash,
                                        block_number,
                                        in_flight_head,
                                        "Skipping fork recovery: all recovery slots in flight"
                                    );
                                    return None;
                                }
                            };

                            // Recovery remains owned by the bounded import future,
                            // so dropping the service also releases its slot.
                            {
                                let mut guard = recovering_heads.lock();
                                if guard.contains(&block_hash) {
                                    return None;
                                }
                                guard.insert(block_hash);
                            }
                            let _guard = crate::node::network::block_import::fork_recover::RecoveringHeadGuard::new(
                            block_hash, recovering_heads.clone(),
                        );
                            let local_tip =
                                forkchoice_engine.provider.best_block_number().unwrap_or(0);
                            let near_head = block_number.saturating_sub(local_tip) <=
                                sync_config.args.near_head_distance;
                            let peer = if fetched {
                                let peers = crate::node::network::bsc_protocol::registry::list_live_v2_announcers_for(block_hash);
                                peers
                                    .iter()
                                    .find(|peer| **peer == peer_id)
                                    .copied()
                                    .or_else(|| peers.first().copied())
                            } else {
                                resolve_bsc_peer_static(peer_id)
                            };
                            let Some(peer) = peer.or_else(|| near_head.then_some(peer_id)) else {
                                tracing::debug!(target: "bsc::block_import", %block_hash, fetched,
                                "No announcing bsc/2 peer for parent recovery; awaiting another announcement");
                                return None;
                            };
                            let fetcher = crate::node::network::block_import::fork_recover::ParentRangeFetcher {
                                range: crate::node::network::block_import::fork_recover::BscRangeFetcher(
                                    forkchoice_engine.chain_spec().clone(), sync_config.clone(),
                                ),
                                eth_peer: peer_id,
                                single_block_floor: near_head.then_some(local_tip.saturating_sub(sync_config.args.near_head_distance)),
                            };
                            // Recover only the parent. A known parent header is a reason to
                            // recheck execution, never proof that this target is Valid.
                            let recover_target = crate::node::network::block_import::fork_recover::RecoverTarget::single_pair(
                            header.parent_hash, block_number.saturating_sub(1),
                        );
                            let headers = super::fork_recover::EthHeaderFetcher(
                                forkchoice_engine.chain_spec().clone(),
                            );
                            let recovery = recovery_checkpoints.recover(
                                peer,
                                recover_target,
                                forkchoice_engine.clone(),
                                &headers,
                                &fetcher,
                                &permit,
                            );
                            let validation = validate_target_during_recovery(
                                block.block.0.block.clone(),
                                &forkchoice_engine.provider,
                                engine.clone(),
                                recovery,
                            )
                            .await;
                            // Release stale range waiters before advancing fork choice. Late
                            // responses cannot restart imports or retain recovery admission.
                            if let Err(err) = validation {
                                log_recovery_error(&err, block_hash, block_number, "Syncing path");
                                failed_heads.mark_failed(block_hash);
                                return None;
                            }
                            if let Err(error) = forkchoice_engine.update_forkchoice(&header).await {
                                tracing::warn!(target: "bsc::block_import", %block_hash, %error, "Target fork choice failed after parent recovery");
                                failed_heads.mark_failed(block_hash);
                                return None;
                            }
                            if fetched && publication.is_none() {
                                match fetched_block_td(&forkchoice_engine, &header).await {
                                    Ok(Some(td)) => Arc::make_mut(&mut block.block).0.td = td,
                                    result => {
                                        tracing::debug!(target: "bsc::block_import", %block_hash, ?result, "Fetched target TD unavailable after recovery; suppressing propagation");
                                        return None;
                                    }
                                }
                                return Some(Outcome {
                                    peer: peer_id,
                                    result: Ok(BlockValidation::ValidHeader { block }),
                                });
                            }
                            Some(Outcome {
                                peer: peer_id,
                                result: Ok(BlockValidation::ValidBlock { block }),
                            })
                        }
                        _ => None,
                    }
                }
                Err(err) => {
                    tracing::debug!(
                        target: "bsc::block_import",
                        block_number = header.number,
                        block_hash = %block_hash,
                        peer = %peer_id,
                        error = %err,
                        "engine.new_payload returned error"
                    );
                    None
                }
            }
        })
    }

    /// Add a new block import task to the pending imports
    fn on_new_mined_block(
        &mut self,
        payload: BscBuiltPayload,
        mut block_msg: NewBlockMessage<BscNewBlock>,
        propagation: OwnedPermit<BlockMsg>,
    ) {
        startup_diagnostics::import_started(block_msg.hash);
        if let Some(publication) = &self.publication {
            publication.prepare_full(&mut block_msg);
        }
        let block = &block_msg.block.0.block;
        // insert header to cache
        {
            let _stage = startup_diagnostics::HandoffStage::new("header_cache", "local");
            insert_header_to_cache_with_hash(block.header.clone(), Some(block_msg.hash));
        }
        // Cache the full block body for later range responses.
        {
            let _stage = startup_diagnostics::HandoffStage::new("body_clone_cache", "local");
            crate::shared::cache_full_block(block.clone());
        }
        let block_hash = block_msg.hash;
        // Clone header for FCU update
        let header_for_fcu = block.header.clone();

        // Register block stats so vote-delay metrics can still be computed when votes arrive for
        // this self-mined block. We deliberately do NOT call `on_block_received` here — that
        // records `chain.delay.block_recv`, which is meant to measure pure network propagation
        // delay; for a block we just produced locally the sample would actually reflect local
        // mining/finalize latency and would pollute cross-region diagnosis. Mirrors geth-bsc,
        // which only sets `RecvNewBlockTime` inside `handleBlockBroadcast` (the network path).
        {
            let _stage = startup_diagnostics::HandoffStage::new("stats_register", "local");
            crate::consensus::parlia::block_stats::register_self_mined_block(
                block_hash,
                &block.header,
            );
        }

        // This scope measures enqueue work, not delivery to the remote peer.
        {
            let _stage = startup_diagnostics::HandoffStage::new("evn_enqueue", "local");
            // send to EVN peers first
            if let Err(e) = self.transfer_to_evn_peers(block_msg.clone()) {
                tracing::warn!(target: "bsc::block_import", "Failed to transfer block to EVN peers: number = {:?}, hash = {:?}, error = {}", block.header.number, block_hash, e);
            }
        }
        // One reserved slot owns both full-block and hash propagation notifications.
        {
            let _stage = startup_diagnostics::HandoffStage::new("propagation_enqueue", "local");
            propagation.send(block_msg);
        }

        // One request orders indexing and FCU on the Engine thread. Parlia selection stays
        // in BSC; a stale expected head is re-evaluated rather than applied unconditionally.
        let engine_tx = crate::shared::get_engine_api_tx();
        let executed_block = payload.executed_block.clone();
        let forkchoice_engine = self.forkchoice_engine.clone();
        let submitted = std::time::Instant::now();
        tokio::spawn(async move {
            metrics::histogram!("bsc.block_handoff.stage_seconds", "phase" => "submit_task_schedule", "source" => "local").record(submitted.elapsed().as_secs_f64());
            let Some(engine_tx) = engine_tx else {
                tracing::error!(target: "bsc::block_import", %block_hash, "Engine local-import queue not initialized");
                return;
            };
            match submit_mined_block(&forkchoice_engine, &engine_tx, executed_block, &header_for_fcu).await {
                Ok(status) => tracing::debug!(target: "bsc::block_import", %block_hash, ?status, "Local combined import completed"),
                Err(error) => tracing::error!(target: "bsc::block_import", %block_hash, %error, "Local combined import not confirmed; a timed-out request may still execute"),
            }
        }.in_current_span());
        // Cache the block hash to avoid re-processing the same block.
        self.processed_blocks.insert(block_hash);
        self.head_fetches.cancel(&block_hash);
    }

    /// Broadcast a selected BEP-675 BidBlock, then validate it through `new_payload`.
    /// `Valid` advances fork choice; `Invalid` revokes the builder unless validation failed
    /// locally.
    fn on_new_bid_block(&mut self, block: IncomingBidBlock, propagation: OwnedPermit<BlockMsg>) {
        let IncomingBidBlock {
            sealed,
            builder,
            bid_hash,
            gas_fee,
            system_tx_start,
            block_access_list,
        } = block;
        let block_hash = sealed.hash();
        let header = sealed.header().clone();
        let block_number = header.number;

        // Total difficulty for the wire message: parent TD + this block's difficulty.
        let parent_td = self
            .forkchoice_engine
            .provider
            .header_td_by_number(block_number.saturating_sub(1))
            .ok()
            .flatten()
            .unwrap_or_default();
        let new_td = parent_td + header.difficulty;

        let new_block = BscNewBlock(
            NewBlock { block: sealed.clone_block(), td: U128::from(new_td.to::<u128>()) },
            block_access_list.clone(),
        );
        let mut block_msg = NewBlockMessage { hash: block_hash, block: Arc::new(new_block) };

        // Cache + register stats like a self-mined block so range responses and vote-delay metrics
        // work for it (mirrors `on_new_mined_block`).
        insert_header_to_cache_with_hash(header.clone(), Some(block_hash));
        crate::shared::cache_full_block(block_msg.block.0.block.clone());
        crate::consensus::parlia::block_stats::register_self_mined_block(block_hash, &header);

        // 1. Broadcast first — before verification. go-bsc posts the sealed block, then runs
        //    InsertChain. Announce header + full block so peers diffuse it immediately.
        if let Some(publication) = &self.publication {
            publication.prepare_full(&mut block_msg);
        }
        if let Err(e) = self.transfer_to_evn_peers(block_msg.clone()) {
            tracing::warn!(target: "bsc::block_import", number = block_number, hash = %block_hash, error = %e, "BidBlock: failed to transfer to EVN peers");
        }
        propagation.send(block_msg);

        // 2. Verify after broadcast.
        let engine = self.engine.clone();
        let forkchoice_engine = self.forkchoice_engine.clone();
        let mut payload = BscPayloadTypes::block_to_payload(sealed, block_access_list);
        let local_fault = Arc::new(AtomicBool::new(false));
        payload.local_fault = Some(local_fault.clone());
        tokio::spawn(async move {
            match future_payload::submit(&engine, payload, &forkchoice_engine.future_payloads).await
            {
                Ok(status) => match status.status {
                    PayloadStatusEnum::Valid => {
                        tracing::info!(target: "bsc::block_import", number = block_number, hash = %block_hash, %bid_hash, "[BID BLOCK VERIFIED] advancing fork choice");

                        if let Err(e) = forkchoice_engine.update_forkchoice(&header).await {
                            tracing::warn!(target: "bsc::block_import", number = block_number, hash = %block_hash, error = %e, "BidBlock: failed to update fork choice");
                        }

                        // Post-import average-gas-price floor check (go-bsc
                        // `validateBidBlockAverageGasPrice`), run now that the block is confirmed
                        // valid. This does not reject the (already-canonical) block — it only
                        // affects the builder's future SendBidBlock permission, since the
                        // deposit-derived `gas_fee` is the sole source of the fee ranking and a
                        // builder could otherwise pad it while underpaying for user-tx gas.
                        //
                        // Must run AFTER the fork-choice update (go-bsc runs it after
                        // `InsertChain`): the receipts of a just-inserted payload only become
                        // visible through the provider once the block is canonical in the
                        // in-memory tree. Retry briefly to absorb canonicalization lag.
                        let mut receipts_lookup =
                            forkchoice_engine.provider.receipts_by_block(block_hash.into());
                        for _ in 0..10 {
                            if matches!(receipts_lookup, Ok(Some(_))) {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            receipts_lookup =
                                forkchoice_engine.provider.receipts_by_block(block_hash.into());
                        }
                        match receipts_lookup {
                            Ok(Some(receipts)) => {
                                // Mirrors the fallback `MevApiImpl::new` uses when the CLI/env
                                // hasn't published a global config yet: fall through to env vars
                                // (and ultimately `DEFAULT_MIN_GAS_TIP`) rather than treating
                                // "unset" as "no floor at all".
                                let min_gas_price = U256::from(
                                    crate::node::miner::config::get_global_mining_config()
                                        .map(|cfg| cfg.get_min_gas_tip())
                                        .unwrap_or_else(|| {
                                            crate::node::miner::config::MiningConfig::from_env()
                                                .get_min_gas_tip()
                                        }),
                                );
                                if let Err(avg_gas_price) =
                                    crate::node::miner::bid_block::validate_bid_block_average_gas_price(
                                        gas_fee,
                                        &receipts,
                                        system_tx_start,
                                        min_gas_price,
                                    )
                                {
                                    let revoke_duration_secs = crate::node::miner::bid_block_permission::BID_BLOCK_GAS_PRICE_LOW_REVOKE_DURATION_SECS;
                                    tracing::error!(target: "bsc::block_import", number = block_number, hash = %block_hash, %bid_hash, %avg_gas_price, %min_gas_price, revoke_duration_secs, "[BID BLOCK GASPRICE LOW] revoking builder");
                                    crate::shared::get_bid_block_permission_manager().revoke_for(
                                        builder,
                                        format!(
                                            "BidBlock average gas price too low: avg={avg_gas_price}, min={min_gas_price}"
                                        ),
                                        block_hash,
                                        block_number,
                                        revoke_duration_secs,
                                    );
                                }
                            }
                            Ok(None) => {
                                tracing::warn!(target: "bsc::block_import", number = block_number, hash = %block_hash, "BidBlock: receipts not found post-import; skipping gas-price check");
                            }
                            Err(e) => {
                                tracing::warn!(target: "bsc::block_import", number = block_number, hash = %block_hash, error = %e, "BidBlock: failed to fetch receipts for gas-price check");
                            }
                        }
                    }
                    // The engine also returns Invalid when local validation could not complete.
                    PayloadStatusEnum::Invalid { validation_error }
                        if local_fault.load(Ordering::Acquire) =>
                    {
                        tracing::error!(target: "bsc::block_import", number = block_number, hash = %block_hash, %bid_hash, %validation_error, "[BID BLOCK VERIFY FAILED] local fault, not revoking builder");
                    }
                    PayloadStatusEnum::Invalid { validation_error } => {
                        let violation_count = crate::shared::get_bid_block_permission_manager()
                            .revoke_for_violation(
                                builder,
                                format!("BidBlock invalid on import: {validation_error}"),
                                block_hash,
                                block_number,
                            );
                        tracing::error!(target: "bsc::block_import", number = block_number, hash = %block_hash, %bid_hash, %validation_error, violation_count, "[BID BLOCK VERIFY FAILED] revoking builder");
                    }
                    other => {
                        // Parent is canonical (we just built on top of it), so Syncing/Accepted is
                        // unexpected; log without revoking — not provable dishonesty.
                        tracing::warn!(target: "bsc::block_import", number = block_number, hash = %block_hash, ?other, "BidBlock: unexpected non-terminal payload status");
                    }
                },
                Err(err) => {
                    tracing::error!(target: "bsc::block_import", number = block_number, hash = %block_hash, %bid_hash, error = %err, "BidBlock: engine.new_payload errored");
                }
            }
        });

        self.processed_blocks.insert(block_hash);
        self.head_fetches.cancel(&block_hash);
    }

    /// Geth treats a NewBlock sender as having at least its parent. Only diffuse
    /// early when that exact parent is available through the same provider used
    /// by ETH header requests. Seeing the child bytes is not sufficient.
    fn can_propagate_before_import(&self, block: &BlockMsg) -> bool {
        let header = SealedHeader::seal_slow(block.block.0.block.header.clone());
        if header.hash() != block.hash {
            return false;
        }
        let parent = if let Some(publication) = &self.publication {
            if !publication.prepare_parent(block) {
                return false;
            }
            let Some((parent, _)) = publication.retained.get(header.parent_hash) else {
                return false;
            };
            SealedHeader::seal_slow(parent.header.clone())
        } else {
            match self.forkchoice_engine.provider.header(header.parent_hash) {
                Ok(Some(parent)) => SealedHeader::seal_slow(parent),
                Ok(None) => return false,
                Err(error) => {
                    tracing::debug!(target: "bsc::block_import", block_hash = %block.hash,
                    parent_hash = %header.parent_hash, %error,
                    "Deferring block propagation: parent header lookup failed");
                    return false;
                }
            }
        };
        if let Err(error) = self.propagation_consensus.validate_header(&header).and_then(|()| {
            self.propagation_consensus.validate_header_against_parent(&header, &parent)
        }) {
            tracing::debug!(target: "bsc::block_import", block_hash = %block.hash, %error,
                "Deferring block propagation until Engine validation");
            return false;
        }
        true
    }

    fn defer_import(&mut self, mut block: BlockMsg, peer: PeerId, fetched: bool) {
        let pending = &self.forkchoice_engine.future_payloads;
        let reservation = match pending.reserve_block(block.hash, &block.block.0.block) {
            Ok(reservation) => reservation,
            Err(error) => {
                tracing::debug!(target: "bsc::block_import", %error, "Skipping deferred import");
                return;
            }
        };
        // A header hash alone does not identify a usable delivery. Check the body
        // before suppressing a replacement or cancelling an outstanding fetch.
        if !fetched {
            if let Err(error) = super::head_fetch::normalize_and_validate_fetched_body(
                &mut Arc::make_mut(&mut block.block).0.block,
                self.forkchoice_engine.chain_spec(),
            ) {
                tracing::debug!(target: "bsc::block_import", %error, "Invalid deferred body");
                return;
            }
        }
        self.head_fetches.cancel(&block.hash);
        self.deferred_imports.push_back(DeferredImport {
            block,
            peer,
            fetched,
            deadline: tokio::time::Instant::now() + future_payload::MAX_WAIT,
            reservation,
        });
    }

    fn poll_deferred_imports(&mut self, cx: &mut Context<'_>) {
        // Poll only while there is work. Re-poll the interval to register the next wakeup.
        while !self.deferred_imports.is_empty() && self.deferred_tick.poll_tick(cx).is_ready() {
            let now = future_payload::wall_time().as_secs();
            let tick = tokio::time::Instant::now();
            let mut remaining = POLL_BATCH;
            // Scan the bounded queue once so a later timestamp cannot block a ready sibling.
            for _ in 0..self.deferred_imports.len() {
                let item = self.deferred_imports.pop_front().expect("nonempty deferred queue");
                let header = &item.block.block.0.block.header;
                if tick >= item.deadline ||
                    header.timestamp.saturating_sub(now) > future_payload::MAX_WAIT.as_secs()
                {
                    continue;
                }
                if header.timestamp > now ||
                    remaining == 0 ||
                    self.pending_imports.len() >= MAX_PENDING_IMPORTS ||
                    self.forkchoice_engine.future_payloads.contains(header.parent_hash)
                {
                    self.deferred_imports.push_back(item);
                    continue;
                }
                // Release dedup and byte accounting before re-entering full admission.
                drop(item.reservation);
                remaining -= 1;
                self.on_new_block_inner(item.block, item.peer, item.fetched);
            }
        }
    }

    /// Add a new block import task to the pending imports
    fn on_new_block(&mut self, block: BlockMsg, peer_id: PeerId) {
        self.on_new_block_inner(block, peer_id, false);
    }

    /// Fetched blocks already passed body and blob validation before winning the race.
    fn on_new_block_inner(&mut self, mut block: BlockMsg, peer_id: PeerId, fetched: bool) {
        // Some internal senders bypass ImportHandle; preserve an earlier local/remote ingress.
        startup_diagnostics::ingress(
            block.hash,
            crate::consensus::parlia::util::calculate_millisecond_timestamp(
                &block.block.0.block.header,
            ),
            "network",
        );
        tracing::debug!(target: "bsc::block_import", "Receiving new block from network: number = {:?}, hash = {:?}, peer = {:?}", block.block.0.block.header.number, block.hash, peer_id);

        // Basic consensus validity must precede all propagation and admission markers.
        let header = &block.block.0.block.header;
        let computed_hash = header.hash_slow();
        let validation = if block.hash != computed_hash {
            Err(BlockImportError::Other(
                std::io::Error::other(format!(
                    "announced block hash {} does not match computed header hash {computed_hash}",
                    block.hash,
                ))
                .into(),
            ))
        } else {
            let pending = &self.forkchoice_engine.future_payloads;
            match self
                .propagation_consensus
                .validate_header(&SealedHeader::new(header.clone(), computed_hash))
            {
                Err(reth::consensus::ConsensusError::TimestampIsInFuture {
                    timestamp,
                    present_timestamp,
                }) => {
                    if timestamp.saturating_sub(present_timestamp) >
                        future_payload::MAX_WAIT.as_secs()
                    {
                        return;
                    }
                    Ok(true)
                }
                Ok(()) => Ok(pending.contains(header.parent_hash)),
                Err(error) => Err(BlockImportError::from(error)),
            }
        };
        let defer = match validation {
            Ok(defer) => defer,
            Err(error) => {
                let _ = self.to_network.send_remote(BlockImportEvent::Outcome(Outcome {
                    peer: peer_id,
                    result: Err(error),
                }));
                return;
            }
        };

        // A live Amsterdam NewBlock must carry its BAL. Leave incomplete announcements
        // retryable before recording the sender, satisfying downloads or queuing early relay.
        // Body downloads may omit the list and reconstruct it during execution.
        let spec = self.forkchoice_engine.chain_spec();
        if let Some(raw) = &block.block.1 {
            if let Err(error) = validate_bal_attachment(spec.as_ref(), &block.block.0.block, raw) {
                tracing::debug!(target: "bsc::block_import", peer = %peer_id, hash = %block.hash,
                    %error, "Dropping NewBlock with invalid BAL");
                // Only a live sender supplied this packet. Report the sender through Reth's
                // BadBlock path without marking the hash as processed or consuming its retry.
                if !fetched {
                    let _ = self.to_network.send_remote(BlockImportEvent::Outcome(Outcome {
                        peer: peer_id,
                        result: Err(BlockImportError::Other(Box::new(error))),
                    }));
                }
                return;
            }
        } else if !fetched && spec.is_bsc_amsterdam_active(header.number, header.timestamp) {
            return;
        }

        // Record before stale-block / dedup checks: announcer remains a
        // valid `GetBlocksByRange` target even if we skip processing here.
        crate::node::network::bsc_protocol::registry::record_announcer(block.hash, peer_id);

        // Complete bytes can satisfy an existing parent/hash download even if
        // this entrance's Engine import is already queued or processed.
        self.sync_config.downloader.supply(
            block.hash,
            &block.block.0.block,
            peer_id,
            self.forkchoice_engine.chain_spec(),
        );

        // Drop blocks that are far behind the canonical head early to avoid wasting
        // resources on stale blocks from misbehaving or out-of-sync peers; see
        // `MAX_STALE_BLOCK_DISTANCE`.
        if let Ok(info) = self.forkchoice_engine.provider.chain_info() {
            let block_number = block.block.0.block.header.number;
            if !fetched && evn::NetworkRole::current() == evn::NetworkRole::Sentry {
                metrics::histogram!("bsc.network.sentry.received_ahead_blocks")
                    .record(block_number.saturating_sub(info.best_number) as f64);
            }
            if block_number.saturating_add(MAX_STALE_BLOCK_DISTANCE) < info.best_number {
                let gap = info.best_number - block_number;
                tracing::debug!(
                    target: "bsc::block_import",
                    block_number,
                    block_hash = %block.hash,
                    canonical_head = info.best_number,
                    gap,
                    peer_id = %peer_id,
                    "Dropping stale block far behind canonical head"
                );
                // Apply a lightweight reputation penalty so peers that repeatedly send
                // stale blocks are gradually deprioritized (BadAnnouncement = -1024,
                // needs ~50 hits to reach ban threshold).
                //
                // Surface this at INFO under `bsc::peers` so #312-style peer-loss
                // investigations can attribute drift to this guard without DEBUG logs.
                if let Some(net) = crate::shared::get_network_handle() {
                    tracing::debug!(
                        target: "bsc::peers",
                        peer = %peer_id, gap, threshold = MAX_STALE_BLOCK_DISTANCE,
                        "applying BadAnnouncement: stale-block guard"
                    );
                    net.reputation_change(peer_id, ReputationChangeKind::BadAnnouncement);
                }
                return;
            }
        }

        if self.processed_blocks.contains(&block.hash) {
            tracing::trace!(target: "bsc::block_import", "Block already processed when receiving new block: number = {:?}, hash = {:?}", block.block.0.block.header.number, block.hash);
            return;
        }
        if let Some(slot) = self.queued_blocks.get_mut(&block.hash) {
            // Import deduplication must not discard the first trusted copy. Hash-only
            // fetches are not evidence of a full packet from a configured source.
            if fetched || slot.is_none() {
                return;
            }
            let Some(publication) = &self.publication else { return };
            let Some(relay) = publication.retained.early.as_ref() else { return };
            if !relay.is_source(peer_id) {
                return;
            }
            normalize_empty_withdrawals(&mut Arc::make_mut(&mut block.block).0.block);
            // Only the first matching trusted copy can trigger a send. If the body
            // is still being checked the worker picks up this peer instead.
            if let Some(pending) = slot.take_if(|p| p.matches(&block.block)) {
                if pending.trusted_copy(peer_id) {
                    relay.relay(
                        peer_id,
                        block,
                        || self.forkchoice_engine.provider.chain_info().ok(),
                        |hash| publication.anchor_td(hash),
                    );
                }
            }
            return;
        }
        if self.forkchoice_engine.future_payloads.contains(block.hash) {
            tracing::trace!(target: "bsc::block_import", "Block already queued when receiving new block: number = {:?}, hash = {:?}", block.block.0.block.header.number, block.hash);
            return;
        }

        normalize_empty_withdrawals(&mut Arc::make_mut(&mut block.block).0.block);
        let local_tip = self.forkchoice_engine.provider.best_block_number().unwrap_or(0);
        let block_number = block.block.0.block.header.number;
        if fetched {
            let finalized = match self.finalized_number(local_tip) {
                Ok(number) => number,
                Err(error) => {
                    tracing::warn!(target: "bsc::block_import", %error, "Failed to recheck fetched head finality");
                    return;
                }
            };
            if obsolete_announcement(
                block_number,
                local_tip,
                finalized,
                self.sync_config.args.stale_distance,
            ) {
                return;
            }
            match self.forkchoice_engine.provider.header(block.hash) {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(target: "bsc::block_import", %error, "Failed to recheck fetched head");
                    return;
                }
            }
        }
        if defer {
            self.defer_import(block, peer_id, fetched);
            return;
        }
        // Every remote block, including a far-ahead block, uses the same bounded
        // admission before header/body work. Rejected messages remain retryable.
        if self.pending_imports.len() >= MAX_PENDING_IMPORTS {
            Queue::RemoteImports.full(MAX_PENDING_IMPORTS, "drop");
            return;
        }

        if !fetched {
            if let Err(error) = super::super::data_availability::validate_data_availability(
                &mut Arc::make_mut(&mut block.block).0.block,
                self.forkchoice_engine.chain_spec(),
            ) {
                tracing::warn!(
                    target: "bsc::block_import",
                    peer = %peer_id,
                    block_number = block.block.0.block.header.number,
                    block_hash = %block.hash,
                    error = %format_args!("{error:#}"),
                    "Rejecting NewBlock with unavailable blob data"
                );
                return;
            }
        }

        let pending_relay = self
            .publication
            .as_ref()
            .and_then(|p| p.retained.early.as_ref())
            .filter(|relay| !fetched && !relay.is_source(peer_id))
            .map(|_| {
                Arc::new(PendingRelay { packet: block.block.clone(), first: OnceLock::new() })
            });
        self.queued_blocks.insert(block.hash, pending_relay);
        self.head_fetches.cancel(&block.hash);

        // Record chain delay metrics: time from block creation to first network reception
        crate::consensus::parlia::block_stats::on_block_received(
            block.hash,
            &block.block.0.block.header,
        );

        // Normal publication still requires header authentication. The optional early path
        // can only enqueue full blocks to explicit targets after checking body commitments.
        tracing::debug!(target: "bsc::block_import", "Sending new block to import service: number = {:?}, hash = {:?}", block.block.0.block.header.number, block.hash);
        let hash = block.hash;
        let early_announced = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let payload_fut =
            self.new_payload_inner(block, peer_id, fetched, Some(early_announced.clone()));
        let provider = self.forkchoice_engine.provider.clone();
        let publication = self.publication.clone();
        // Keep the slot until the actual Engine response. Dropping a timed-out
        // waiter would not cancel the payload already in the Engine queue.
        self.pending_imports.push(Box::pin(async move {
            let mut outcome = payload_fut.await;
            if !early_announced.load(std::sync::atomic::Ordering::Relaxed) {
                if let Some(Outcome {
                    result:
                        Ok(
                            BlockValidation::ValidBlock { block } |
                            BlockValidation::ValidHeader { block },
                        ),
                    ..
                }) = &mut outcome
                {
                    // Recovery/validation can finish while the parent is still only in the
                    // Engine's non-canonical tree. Do not advertise it as ETH-queryable yet.
                    let parent_hash = block.block.0.block.header.parent_hash;
                    if let Some(publication) = &publication {
                        if !publication.prepare_full(block) {
                            return RemoteImportResult { hash, outcome: None };
                        }
                    } else { match provider.header(parent_hash) {
                        // Genesis has no parent to serve.
                        _ if block.block.0.block.header.number == 0 => {}
                        Ok(Some(parent)) if parent.hash_slow() == parent_hash => {}
                        result => {
                            tracing::debug!(target: "bsc::block_import", %hash, %parent_hash,
                                ?result, "Suppressing deferred block propagation: parent is not queryable");
                            return RemoteImportResult { hash, outcome: None };
                        }
                    }
                    }
                    // Share the post-validation full-block path with fetched blocks.
                    // A ValidBlock outcome alone would announce only the child's hash.
                    let block = block.clone();
                    outcome.as_mut().expect("outcome was matched").result =
                        Ok(BlockValidation::ValidHeader { block });
                }
            }
            RemoteImportResult { hash, outcome }
        }));
    }

    /// Whether an announced head is more than `MAX_STALE_BLOCK_DISTANCE` behind the canonical head.
    fn is_stale_announcement(&self, number: u64) -> bool {
        self.forkchoice_engine
            .provider
            .chain_info()
            .is_ok_and(|info| number.saturating_add(MAX_STALE_BLOCK_DISTANCE) < info.best_number)
    }

    /// Recover announced heads through full payload validation and Parlia fork choice.
    /// Far heads first resolve a bounded intermediate target from the local tip.
    fn on_new_block_hashes(&mut self, hashes: NewBlockHashes, peer_id: PeerId) {
        let local_tip = match self.forkchoice_engine.provider.best_block_number() {
            Ok(tip) => tip,
            Err(err) => {
                tracing::warn!(
                    target: "bsc::block_import",
                    error = %err,
                    "Failed to read local best_block_number; skipping hash announcements"
                );
                return;
            }
        };

        let finalized = match self.finalized_number(local_tip) {
            Ok(number) => number,
            Err(error) => {
                tracing::warn!(target: "bsc::block_import", %error, "Failed to read local head for hash admission");
                return;
            }
        };

        for hash_number in hashes.0 {
            // Record before dedup checks (see `on_new_block` above).
            crate::node::network::bsc_protocol::registry::record_announcer(
                hash_number.hash,
                peer_id,
            );

            if self.processed_blocks.contains(&hash_number.hash) {
                continue;
            }
            if self.queued_blocks.contains_key(&hash_number.hash) ||
                self.forkchoice_engine.future_payloads.contains(hash_number.hash)
            {
                continue;
            }
            // Match geth's near-head admission. This also prevents an old hash
            // outside the small processed LRU from triggering cold execution.
            if obsolete_announcement(
                hash_number.number,
                local_tip,
                finalized,
                self.sync_config.args.stale_distance,
            ) {
                continue;
            }
            match self.forkchoice_engine.provider.header(hash_number.hash) {
                Ok(Some(_)) => continue,
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(target: "bsc::block_import", %error, "Failed to check announced hash");
                    continue;
                }
            }
            if self.failed_heads.is_cooling(&hash_number.hash) {
                tracing::debug!(
                    target: "bsc::block_import",
                    block_hash = %hash_number.hash,
                    block_number = hash_number.number,
                    "Skipping fork recovery: head is in cooldown after recent failure"
                );
                continue;
            }

            let delta = hash_number.number.saturating_sub(local_tip);
            if delta <= self.sync_config.args.near_head_distance {
                self.head_fetches.start(
                    hash_number,
                    peer_id,
                    self.forkchoice_engine.chain_spec().clone(),
                );
                continue;
            }

            // Single-flight across all heads: see the `Syncing` path in
            // `new_payload`. Skipped heads are deliberately not marked
            // processed/queued, so the next announcement retries them once the
            // in-flight recovery ends.
            let permit = match self.recovery_gate.try_acquire(hash_number.number) {
                Ok(permit) => permit,
                Err(in_flight_head) => {
                    tracing::trace!(
                        target: "bsc::block_import",
                        block_hash = %hash_number.hash,
                        block_number = hash_number.number,
                        in_flight_head,
                        "Skipping fork recovery: all recovery slots in flight"
                    );
                    continue;
                }
            };

            // Concurrent-dedup: one recovery per head at a time.
            {
                let mut guard = self.recovering_heads.lock();
                if guard.contains(&hash_number.hash) {
                    continue;
                }
                guard.insert(hash_number.hash);
            }

            tracing::debug!(
                target: "bsc::block_import",
                %peer_id,
                block_hash = %hash_number.hash,
                block_number = hash_number.number,
                "Spawning fork recovery for announced head"
            );

            let peer = self.resolve_bsc_peer(peer_id);
            let forkchoice_engine = self.forkchoice_engine.clone();
            let recovering = self.recovering_heads.clone();
            let failed_heads = self.failed_heads.clone();
            let sync_config = self.sync_config.clone();
            let recovery_checkpoints = self.recovery_checkpoints.clone();
            let head_hash = hash_number.hash;
            let head_num = hash_number.number;

            tokio::spawn(async move {
                // Slot holder and progress sink; see the `Syncing` path above.
                let permit = permit;
                let _guard =
                    crate::node::network::block_import::fork_recover::RecoveringHeadGuard::new(
                        head_hash, recovering,
                    );
                let fetcher = crate::node::network::block_import::fork_recover::BscRangeFetcher(
                    forkchoice_engine.chain_spec().clone(),
                    sync_config,
                );
                let Some(target) = peer else {
                    tracing::debug!(
                        target: "bsc::block_import",
                        %head_hash,
                        "No BSC protocol peer available for fork recovery"
                    );
                    return;
                };
                // Header-only path: no parent_hash, so fetch and FCU collapse
                // to the same hash. See `RecoverTarget::single_pair`.
                let recover_target =
                    crate::node::network::block_import::fork_recover::RecoverTarget::single_pair(
                        head_hash, head_num,
                    );
                if let Err(err) = async {
                    let headers =
                        crate::node::network::block_import::fork_recover::EthHeaderFetcher(
                            forkchoice_engine.chain_spec().clone(),
                        );
                    recovery_checkpoints
                        .recover(
                            target,
                            recover_target,
                            forkchoice_engine,
                            &headers,
                            &fetcher,
                            &permit,
                        )
                        .await
                }
                .await
                {
                    log_recovery_error(&err, head_hash, head_num, "announced head");
                    failed_heads.mark_failed(head_hash);
                }
            });
        }
    }

    fn finalized_number(&self, local_tip: u64) -> Result<u64, reth_provider::ProviderError> {
        Ok(self.forkchoice_engine.finalized_number_at_head(local_tip)?.unwrap_or(0))
    }

    /// One checked head/finality observation per publication batch. A missing snapshot after
    /// fast finality activation is unknown, not finalized zero; ordinary head gossip can retry.
    fn publication_bounds(&self) -> Option<(u64, u64)> {
        let provider = &self.forkchoice_engine.provider;
        let head = provider.chain_info().ok()?;
        let header = provider.header(head.best_hash).ok()??;
        if header.number != head.best_number || header.hash_slow() != head.best_hash {
            return None;
        }
        let finalized =
            if self.forkchoice_engine.chain_spec().is_plato_active_at_block(header.number) {
                self.forkchoice_engine.get_finalized_number_and_hash(&header)?.0
            } else {
                0
            };
        Some((head.best_number, finalized))
    }

    /// See [`resolve_bsc_peer_static`].
    fn resolve_bsc_peer(&self, announcer: PeerId) -> Option<PeerId> {
        resolve_bsc_peer_static(announcer)
    }

    /// Forward full blocks to local proxies and, for eligible producers, EVN peers.
    fn transfer_to_evn_peers(&self, block: BlockMsg) -> Result<(), Box<dyn std::error::Error>> {
        Self::transfer_to_evn_peers_with_publication(block, self.publication.clone())
    }

    fn transfer_to_evn_peers_with_publication(
        mut block: BlockMsg,
        publication: Option<Publication>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let block = if let Some(publication) = &publication {
            if !publication.prepare_full(&mut block) {
                return Ok(());
            }
            let Some(block) = publication.full_ready(block) else { return Ok(()) };
            block
        } else {
            block
        };
        // Direct EVN sends bypass the ordinary BlockImport event filter.
        if !block.block.can_broadcast_full() {
            return Ok(());
        }
        let mining_config = crate::node::miner::config::get_global_mining_config()
            .ok_or("Mining config is not set")?;
        let cfg = evn::get_global_evn_config().ok_or("EVN config is not set")?;
        let local = if mining_config.enabled { mining_config.validator_address } else { None };
        let include_evn = cfg.broadcast_to_evn(block.block.0.block.header.beneficiary, local);
        // A Sentry serves its own validators even for blocks produced outside its EVN.
        if !include_evn && evn::NetworkRole::current() != evn::NetworkRole::Sentry {
            return Ok(());
        }
        if let Some(net) = crate::shared::get_network_handle() {
            let peers = registry::priority_block_peers(include_evn);
            let guard = block_announcement_guard(publication.clone());
            for peer_id in peers {
                // TODO: plan ordinary and EVN targets as a per-block union, then assess
                // excluding EVN-covered peers from ordinary full-block fanout. Preserve
                // fallback for non-local/non-proxied blocks and keep connections intact.
                // Send full NewBlock to EVN/proxyed peers to avoid re-fetching.
                match net.try_send_block_announcement_once(
                    peer_id,
                    PeerMessage::NewBlock(block.clone()),
                    guard.clone(),
                ) {
                    Ok(()) => {
                        if registry::is_proxyed_peer(&peer_id) {
                            startup_diagnostics::RelayStage::ProxyManager.observe(block.hash);
                        }
                        tracing::debug!(target: "bsc::block_import", number = block.block.0.block.header.number, hash = %block.hash, %peer_id, "Queued full NewBlock to EVN/proxyed peer")
                    }
                    Err(error) => {
                        tracing::debug!(target: "bsc::block_import", %error, hash = %block.hash, %peer_id, "Rejected full NewBlock manager admission")
                    }
                }
            }
        }
        Ok(())
    }

    /// Read local head and spawn a detached task that announces it to every
    /// connected peer that is not more than 64 blocks ahead of us.
    ///
    /// Runs on every `announce_interval` tick. This is the livelock-breaking
    /// mechanism for the case where two validators are forked and both are
    /// blocked from producing new blocks: without this, neither learns of the
    /// other's head after the initial handshake.
    fn spawn_head_announcement(&self) {
        let provider = self.forkchoice_engine.provider.clone();
        let publication = self.publication.clone();

        tokio::spawn(async move {
            // Resolve local head.
            let (num, hash) = match provider.chain_info() {
                Ok(info) if info.best_number > 0 => (info.best_number, info.best_hash),
                Ok(_) => {
                    tracing::debug!(target: "bsc::block_import", "Skip head announce: local best_block_number is 0");
                    return;
                }
                Err(e) => {
                    tracing::debug!(target: "bsc::block_import", error = %e, "Skip head announce: failed to read best_block_number");
                    return;
                }
            };

            // Resolve network handle.
            let net = match crate::shared::get_network_handle() {
                Some(n) => n,
                None => {
                    tracing::debug!(target: "bsc::block_import", "Skip head announce: network handle not yet initialized");
                    return;
                }
            };

            // Query peers.
            let peers = match net.get_all_peers().await {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!(target: "bsc::block_import", error = %e, "Skip head announce: get_all_peers failed");
                    return;
                }
            };
            if peers.is_empty() {
                return;
            }

            let peer_tuples: Vec<(PeerId, Option<u64>)> =
                peers.iter().map(|p| (p.remote_id, p.best_number)).collect();
            let targets = plan_head_announcements(num, &peer_tuples);

            if targets.is_empty() {
                return;
            }

            if let Some(publication) = &publication {
                if !publication.prepare_hash(hash) {
                    return;
                }
                let Some((block, _)) = publication.retained.republish(hash) else { return };
                if block.header.number != num {
                    return;
                }
            }

            let hashes = NewBlockHashes(vec![BlockHashNumber { hash, number: num }]);
            let guard = block_announcement_guard(publication);
            let target_count = targets.len();
            let mut queued = 0;
            for peer_id in targets {
                match net.try_send_block_announcement(
                    peer_id,
                    PeerMessage::NewBlockHashes(hashes.clone()),
                    guard.clone(),
                ) {
                    Ok(()) => queued += 1,
                    Err(error) => {
                        tracing::debug!(target: "bsc::block_import", %error, %peer_id, %hash, "Rejected head announcement manager admission")
                    }
                }
            }
            tracing::debug!(
                target: "bsc::block_import",
                local_num = num,
                queued,
                attempted = target_count,
                total_peers = peers.len(),
                "Queued head announcements to peers"
            );
        });
    }
}

/// Recheck public data after waiting in the manager queue. This runs in NetworkManager's poll,
/// so it must remain cache-only. Session/transport waiting can still outlive cache retention.
fn block_announcement_guard(
    publication: Option<Publication>,
) -> Option<BlockAnnouncementGuard<BscNetworkPrimitives>> {
    publication.map(|publication| {
        Arc::new(move |message: &PeerMessage<BscNetworkPrimitives>| match message {
            PeerMessage::NewBlock(block) => publication.full_ready(block.clone()).is_some(),
            PeerMessage::NewBlockHashes(hashes) => hashes.0.iter().all(|entry| {
                publication
                    .retained
                    .republish(entry.hash)
                    .is_some_and(|(block, _)| block.header.number == entry.number)
            }),
            _ => false,
        }) as BlockAnnouncementGuard<BscNetworkPrimitives>
    })
}

/// Decide which peers to send `NewBlockHashes(local_head)` to.
///
/// A peer is skipped when its known `best_number` is more than
/// `MAX_STALE_BLOCK_DISTANCE` (64) blocks ahead of the local head: announcing a
/// stale hash to such a peer would be dropped and trigger a `BadAnnouncement`
/// reputation penalty on us.
///
/// A peer with `best_number = None` (head not yet observed) is announced to:
/// there's no evidence it is ahead, and the worst case is the peer ignores the
/// hint.
fn plan_head_announcements(local_head: u64, peers: &[(PeerId, Option<u64>)]) -> Vec<PeerId> {
    peers
        .iter()
        .filter_map(|(peer_id, peer_best)| match peer_best {
            Some(peer_best) if local_head + MAX_STALE_BLOCK_DISTANCE < *peer_best => None,
            _ => Some(*peer_id),
        })
        .collect()
}

impl<Provider> Future for ImportService<Provider>
where
    Provider: BlockNumReader
        + BlockHashReader
        + HeaderProvider<Header = Header>
        + ReceiptProvider
        + Clone
        + Send
        + Sync
        + 'static
        + Unpin,
{
    type Output = Result<(), Box<dyn std::error::Error>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        let mut publication_bounds = None;
        // At most one block or stream event per budget item. Large commits/reorgs continue
        // on the next poll, so ordinary import/peer work gets a turn between batches.
        for n in 0..POLL_BATCH {
            let Some(publication) = &this.publication else { break };
            if let Some(pending) = &mut this.pending_canonical {
                if let Some((hash, number, reverted)) = pending.next_hash() {
                    if reverted {
                        publication.retained.canonical_change([hash], []);
                    } else {
                        publication.retained.canonical_change([], [hash]);
                        let bounds =
                            *publication_bounds.get_or_insert_with(|| this.publication_bounds());
                        let ready_to_announce = match bounds {
                            Some((tip, finalized))
                                if !obsolete_announcement(
                                    number,
                                    tip,
                                    finalized,
                                    this.sync_config.args.stale_distance,
                                ) =>
                            {
                                true
                            }
                            Some(_) => {
                                metrics::counter!("bsc.network.retention.publication_skipped_total", "reason" => "obsolete").increment(1);
                                false
                            }
                            None => {
                                metrics::counter!("bsc.network.retention.publication_skipped_total", "reason" => "head_unavailable").increment(1);
                                false
                            }
                        };
                        if ready_to_announce && publication.prepare_hash(hash) {
                            if let Some(block) = publication.hash_message(hash) {
                                this.send_remote_event(BlockImportEvent::Announcement(
                                    BlockValidation::ValidBlock { block },
                                ));
                            }
                        }
                    }
                } else {
                    this.pending_canonical = None;
                }
            } else {
                let Some(notifications) = &mut this.canonical_notifications else { break };
                let Poll::Ready(notification) = notifications.poll_next_unpin(cx) else { break };
                match notification {
                    Some(Ok(notification)) => {
                        this.pending_canonical =
                            Some(PendingCanonical { notification, after: None, reverting: true });
                    }
                    Some(Err(BroadcastStreamRecvError::Lagged(missed))) => {
                        publication.retained.notifications_lagged(missed);
                    }
                    None => {
                        publication.retained.notifications_lagged(0);
                        metrics::counter!(
                            "bsc.network.retention.canonical_notifications_closed_total"
                        )
                        .increment(1);
                        this.canonical_notifications = None;
                        break;
                    }
                }
            }
            if n + 1 == POLL_BATCH {
                cx.waker().wake_by_ref();
            }
        }

        // Receive new blocks from network
        for n in 0..POLL_BATCH {
            if n + 1 == POLL_BATCH {
                cx.waker().wake_by_ref();
            }
            let Poll::Ready(Some((block, peer_id))) = this.from_network.poll_recv(cx) else {
                break;
            };
            this.on_new_block(block, peer_id);
        }

        // Complete local fallback imports before admitting more local work. Local slots are
        // independent of the remote import cap. Each future owns a propagation reservation.
        for _ in 0..POLL_BATCH {
            match this.pending_local_imports.poll_next_unpin(cx) {
                Poll::Ready(Some(Some(outcome))) => {
                    if let Ok(BlockValidation::ValidBlock { block }) = outcome.result {
                        this.processed_blocks.insert(block.hash);
                        if let Err(error) = this.transfer_to_evn_peers(block) {
                            tracing::warn!(target: "bsc::block_import", %error, "Failed to transfer local fallback block to EVN peers");
                        }
                    }
                }
                Poll::Ready(Some(None)) => {}
                _ => break,
            }
        }
        for n in 0..POLL_BATCH {
            // Do not dequeue a local block until its propagation slot is reserved. A single
            // retained reservation future registers the wakeup; no detached send tasks.
            let permit = match this.to_network.poll_local_permit(cx) {
                Poll::Ready(Ok(permit)) => permit,
                Poll::Ready(Err(error)) => {
                    tracing::error!(target: "bsc::block_import", %error, "Local propagation channel closed");
                    return Poll::Ready(Err(Box::new(error)));
                }
                Poll::Pending => break,
            };
            let Poll::Ready(Some(local)) = this.from_local.poll_recv(cx) else {
                // Dropping the unused permit returns capacity to the local queue.
                break;
            };
            match local {
                IncomingLocalBlock::Mined(block) => {
                    let (payload, message) = *block;
                    this.on_new_mined_block(payload, message, permit);
                }
                IncomingLocalBlock::Bid(block) => {
                    this.on_new_bid_block(*block, permit);
                }
                IncomingLocalBlock::Unexecuted(block) => {
                    this.head_fetches.cancel(&block.hash);
                    let future =
                        this.new_payload(block, crate::shared::get_local_peer_id_or_default());
                    let publication = this.publication.clone();
                    this.pending_local_imports.push(Box::pin(async move {
                        let outcome = future.await;
                        // The fallback requests Engine validation. Only propagate the pair once
                        // validation succeeds; the reserved slot cannot be stolen meanwhile.
                        if let Some(Outcome {
                            result: Ok(BlockValidation::ValidBlock { block }),
                            ..
                        }) = &outcome
                        {
                            insert_header_to_cache_with_hash(
                                block.block.0.block.header.clone(),
                                Some(block.hash),
                            );
                            crate::shared::cache_full_block(block.block.0.block.clone());
                            let mut prepared = block.clone();
                            if let Some(publication) = &publication {
                                publication.prepare_full(&mut prepared);
                                publication.prepare_hash(prepared.hash);
                            }
                            permit.send(prepared);
                        }
                        outcome
                    }));
                    // Newly inserted futures must be polled even without another input event.
                    cx.waker().wake_by_ref();
                }
            }
            if n + 1 == POLL_BATCH {
                cx.waker().wake_by_ref();
            }
        }

        // Receive new block hashes from network
        for n in 0..POLL_BATCH {
            if n + 1 == POLL_BATCH {
                cx.waker().wake_by_ref();
            }
            let Poll::Ready(Some((hashes, peer_id))) = this.from_hashes.poll_recv(cx) else {
                break;
            };
            this.on_new_block_hashes(hashes, peer_id);
        }

        // Process completed imports and send events to network
        for n in 0..POLL_BATCH {
            if n + 1 == POLL_BATCH {
                cx.waker().wake_by_ref();
            }
            let Poll::Ready(Some((hash, result))) = this.head_fetches.poll(cx) else { break };
            match result {
                Ok((block, peer)) => this.on_new_block_inner(
                    NewBlockMessage {
                        hash,
                        block: Arc::new(BscNewBlock(NewBlock { block, td: U128::ZERO }, None)),
                    },
                    peer,
                    true,
                ),
                Err(error) => {
                    tracing::debug!(target: "bsc::block_import", %hash, %error, "Announced head fetch failed")
                }
            }
        }

        this.poll_deferred_imports(cx);

        for n in 0..POLL_BATCH {
            if n + 1 == POLL_BATCH {
                cx.waker().wake_by_ref();
            }
            let Poll::Ready(Some(RemoteImportResult { hash, outcome })) =
                this.pending_imports.poll_next_unpin(cx)
            else {
                break;
            };
            // Every completion releases only its own queue entry. Failed full
            // NewBlock imports must remain retryable after recovery cooldown.
            this.queued_blocks.remove(&hash);
            if let Some(mut outcome) = outcome {
                if let Ok(BlockValidation::ValidHeader { block }) = &outcome.result {
                    // Fetched and deferred blocks reach full diffusion after Engine validation.
                    this.send_remote_event(BlockImportEvent::Announcement(
                        BlockValidation::ValidHeader { block: block.clone() },
                    ));
                    outcome.result = Ok(BlockValidation::ValidBlock { block: block.clone() });
                }
                if let Ok(BlockValidation::ValidBlock { block }) = &outcome.result {
                    this.processed_blocks.insert(block.hash);
                    // Cache the full block body for later range responses.
                    crate::shared::cache_full_block(block.block.0.block.clone());
                    if let Err(e) = Self::transfer_to_evn_peers_with_publication(
                        block.clone(),
                        this.publication.clone(),
                    ) {
                        tracing::warn!(target: "bsc::block_import", "Failed to transfer block to EVN peers: number = {:?}, hash = {:?}, error = {}", block.block.0.block.header.number, block.hash, e);
                    }
                }

                // The network may be busy. Do not move bounded imports into an
                // unbounded outcome queue or stop driving the service on overload.
                this.send_remote_event(BlockImportEvent::Outcome(outcome));
            }
        }

        Queue::RemoteBlocks.observe(
            this.from_network.max_capacity() - this.from_network.capacity(),
            IMPORT_QUEUE_CAPACITY,
        );
        Queue::RemoteHashes.observe(
            this.from_hashes.max_capacity() - this.from_hashes.capacity(),
            IMPORT_QUEUE_CAPACITY,
        );
        Queue::LocalIngress.observe(
            this.from_local.max_capacity() - this.from_local.capacity(),
            propagation::LOCAL_BLOCK_CAPACITY,
        );
        Queue::RemoteImports.observe(this.pending_imports.len(), MAX_PENDING_IMPORTS);
        this.to_network.observe();

        // Drive periodic head announcement to break forked-validator livelocks.
        // Each tick spawns a detached task so we never block the poll loop on
        // the async `get_all_peers()` query.
        while this.announce_interval.poll_tick(cx).is_ready() {
            if let Some(publication) = &this.publication {
                publication.retained.maintain();
                for probe in publication.retained.classification_batch(POLL_BATCH) {
                    match this.forkchoice_engine.provider.block_hash(probe.number) {
                        Ok(canonical) => {
                            publication.retained.apply_classification(probe, canonical)
                        }
                        Err(error) => {
                            metrics::counter!("bsc.network.retention.classification_errors_total")
                                .increment(1);
                            tracing::debug!(target: "bsc::block_import", %error, "Retained block classification deferred");
                        }
                    }
                }
            }
            this.spawn_head_announcement();
        }

        Poll::Pending
    }
}

fn obsolete_announcement(number: u64, local_tip: u64, finalized: u64, stale_distance: u64) -> bool {
    number <= finalized || local_tip.saturating_sub(number) > stale_distance
}

/// Wire TD is derived from the exact parent, including competing branches.
async fn fetched_block_td<P>(
    forkchoice: &BscForkChoiceEngine<P>,
    header: &Header,
) -> eyre::Result<Option<U128>>
where
    P: BlockNumReader + HeaderProvider<Header = Header> + Clone + Send + Sync,
{
    let Some(parent_td) = forkchoice.header_td_by_hash(header.parent_hash).await? else {
        return Ok(None);
    };
    let total = parent_td
        .checked_add(header.difficulty)
        .ok_or_else(|| eyre::eyre!("fetched block total difficulty overflow"))?;
    eyre::ensure!(
        total <= U256::from(u128::MAX),
        "fetched block total difficulty exceeds wire u128"
    );
    Ok(Some(U128::from(total.to::<u128>())))
}

/// Completion is about the local block, not merely a VALID response for some other head.
#[derive(Debug, PartialEq, Eq)]
enum LocalImportStatus {
    Canonical,
    SideBranch,
    Deferred,
}

#[derive(Debug, thiserror::Error)]
enum LocalImportError {
    #[error("Engine local-import queue closed")]
    QueueClosed,
    #[error("forkchoice preparation failed: {0}")]
    Preparation(#[from] ParliaConsensusErr),
    #[error("Engine insertion failed: {0}")]
    Provider(#[from] reth_provider::ProviderError),
    #[error("Engine local-import reply dropped; outcome unknown")]
    ReplyDropped(#[from] oneshot::error::RecvError),
    #[error("Engine local-import timed out; outcome unknown")]
    Timeout(#[from] tokio::time::error::Elapsed),
    #[error("Engine skipped insertion and does not know the local block")]
    NotRetained,
    #[error("local forkchoice conflicts with confirmed finality")]
    FinalityConflict,
    #[error("canonical head kept changing during local forkchoice preparation")]
    StaleHead,
    #[error("forkchoice failed: {0}")]
    Forkchoice(#[from] reth_engine_primitives::BeaconForkChoiceUpdateError),
    #[error("local forkchoice rejected: {0}")]
    Invalid(String),
}

async fn submit_mined_block<P>(
    forkchoice: &BscForkChoiceEngine<P>,
    engine_tx: &crate::shared::BscEngineApiTx,
    payload: BuiltPayloadExecutedBlock<BscPrimitives>,
    header: &Header,
) -> Result<LocalImportStatus, LocalImportError>
where
    P: BlockNumReader + HeaderProvider<Header = Header> + Clone + Send + Sync,
{
    tokio::time::timeout(LOCAL_IMPORT_TIMEOUT, async {
        let mut current_hash = match forkchoice.provider.chain_info() {
            Ok(info) => Some(info.best_hash),
            Err(error) => {
                engine_tx
                    .send(EngineApiRequest::InsertExecutedBlock(payload.clone()))
                    .map_err(|_| LocalImportError::QueueClosed)?;
                return Err(error.into());
            }
        };
        for _ in 0..MAX_FORKCHOICE_ATTEMPTS {
            let prepared = match forkchoice.prepare_forkchoice(header, current_hash).await {
                Ok(prepared) => prepared,
                Err(error) => {
                    // Retain valid execution data even when Parlia preparation cannot finish.
                    engine_tx
                        .send(EngineApiRequest::InsertExecutedBlock(payload.clone()))
                        .map_err(|_| LocalImportError::QueueClosed)?;
                    return Err(error.into());
                }
            };
            let (tx, rx) = oneshot::channel();
            engine_tx
                .send(EngineApiRequest::InsertExecutedBlockAndForkchoice {
                    payload: payload.clone(),
                    state: prepared.state,
                    expected_head: prepared.expected_head,
                    cause: tracing::Span::current(),
                    tx,
                })
                .map_err(|_| LocalImportError::QueueClosed)?;
            let stage = startup_diagnostics::HandoffStage::new("local_combined_roundtrip", "local");
            let result = rx.await??;
            drop(stage);
            match result {
                LocalBlockOutcome::NotRetained => return Err(LocalImportError::NotRetained),
                LocalBlockOutcome::FinalityConflict => {
                    return Err(LocalImportError::FinalityConflict)
                }
                LocalBlockOutcome::StaleHead { actual_head } => {
                    metrics::counter!("bsc.block_handoff.local_stale_retries_total").increment(1);
                    current_hash = Some(actual_head.hash);
                }
                LocalBlockOutcome::Forkchoice { outcome, state, canonical_head, .. } => {
                    let response = outcome.await?;
                    return match response.payload_status.status {
                        PayloadStatusEnum::Valid
                            if canonical_head.hash == state.head_block_hash &&
                                state.head_block_hash == prepared.state.head_block_hash =>
                        {
                            vote_pool::promote_future_votes(canonical_head.number);
                            Ok(if canonical_head.hash == header.hash_slow() {
                                LocalImportStatus::Canonical
                            } else {
                                LocalImportStatus::SideBranch
                            })
                        }
                        PayloadStatusEnum::Valid => Ok(LocalImportStatus::SideBranch),
                        PayloadStatusEnum::Syncing | PayloadStatusEnum::Accepted => {
                            Ok(LocalImportStatus::Deferred)
                        }
                        PayloadStatusEnum::Invalid { validation_error } => {
                            Err(LocalImportError::Invalid(validation_error))
                        }
                    };
                }
            }
        }
        Err(LocalImportError::StaleHead)
    })
    .await?
}

/// go-bsc's block fetcher fills in an empty withdrawals list when a propagated block's header
/// commits to the empty withdrawals root but its body omits the list
/// (`eth/fetcher/block_fetcher.go`, `EmptyWithdrawalsHash`). Apply the same normalisation to
/// `NewBlock` messages before validation, so that representation is not treated as a bad body;
/// the body-commitment check itself stays strict. The block hash covers only the header.
fn normalize_empty_withdrawals(block: &mut crate::BscBlock) {
    if block.header.withdrawals_root == Some(crate::consensus::parlia::EMPTY_WITHDRAWALS_HASH) &&
        block.body.inner.withdrawals.is_none()
    {
        block.body.inner.withdrawals = Some(Default::default());
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        chainspec::bsc::bsc_mainnet,
        node::network::announced_blocks::{AnnouncedBlocks, Classification},
    };

    use super::*;
    use alloy_primitives::{BlockHash, BlockNumber, B256, U128, U256};
    use alloy_rpc_types::engine::PayloadStatus;
    use alloy_rpc_types_engine::ForkchoiceState;
    use reth_chainspec::ChainInfo;
    use reth_engine_primitives::{BeaconEngineMessage, OnForkChoiceUpdated};
    use reth_eth_wire::NewBlock;
    use reth_ethereum_primitives::{Block, Receipt};
    use reth_node_ethereum::EthEngineTypes;
    use reth_primitives_traits::{RecoveredBlock, SealedHeader};
    use reth_provider::ProviderError;
    use schnellru::{ByLength, LruMap};
    use std::{
        collections::HashMap,
        sync::Arc,
        task::{Context, Poll},
        time::Duration,
    };

    async fn local_combined_fixture(
    ) -> (BscForkChoiceEngine<MockProvider>, BuiltPayloadExecutedBlock<BscPrimitives>, Header) {
        let mut provider = MockProvider::new();
        provider.insert(Header { number: 9, ..Default::default() }, U256::from(98));
        let parent = propagation_test_parent();
        provider.insert(parent.clone(), U256::from(100));
        let header = propagation_test_child(&parent).block.0.block.header.clone();
        let block = BscBlock { header: header.clone(), ..Default::default() };
        let payload = BuiltPayloadExecutedBlock {
            recovered_block: Arc::new(RecoveredBlock::new_unhashed(block, vec![])),
            execution_output: Arc::default(),
            hashed_state: Arc::default(),
            trie_updates: Arc::default(),
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let engine_provider = provider.clone();
        tokio::spawn(async move {
            while let Some(BeaconEngineMessage::QueryTd { hash, tx, .. }) = rx.recv().await {
                tx.send(Ok(engine_provider.engine_td(hash))).unwrap();
            }
        });
        let forkchoice = BscForkChoiceEngine::new(
            provider,
            ConsensusEngineHandle::new(tx),
            Arc::new(BscChainSpec::from(bsc_mainnet())),
        );
        // Warm exact Engine answers so these tests can single-step the combined mutation channel.
        for header in forkchoice.provider.headers_by_number.values() {
            forkchoice.header_td_by_hash(header.hash_slow()).await.unwrap().unwrap();
        }
        (forkchoice, payload, header)
    }

    fn local_combined_reply(
        state: ForkchoiceState,
        status: PayloadStatusEnum,
        head_hash: B256,
        head_number: u64,
    ) -> LocalBlockOutcome {
        LocalBlockOutcome::Forkchoice {
            outcome: OnForkChoiceUpdated::valid(PayloadStatus::new(status, None)),
            state,
            canonical_head: alloy_eips::BlockNumHash::new(head_number, head_hash),
            safe: None,
            finalized: None,
        }
    }

    #[tokio::test]
    async fn local_combined_uses_one_request_and_confirms_actual_head() {
        let (forkchoice, payload, header) = local_combined_fixture().await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut pending = Box::pin(submit_mined_block(&forkchoice, &tx, payload, &header));
        assert!(futures::poll!(&mut pending).is_pending());
        let EngineApiRequest::InsertExecutedBlockAndForkchoice {
            payload,
            state,
            expected_head,
            tx,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("one combined request expected")
        };
        assert_eq!(payload.recovered_block.hash(), header.hash_slow());
        assert_eq!(expected_head, header.parent_hash);
        assert_eq!(state.head_block_hash, header.hash_slow());
        assert!(futures::poll!(&mut pending).is_pending());
        tx.send(Ok(local_combined_reply(
            state,
            PayloadStatusEnum::Valid,
            header.hash_slow(),
            header.number,
        )))
        .unwrap();
        assert_eq!(pending.await.unwrap(), LocalImportStatus::Canonical);
        assert!(rx.try_recv().is_err(), "no insertion query or second FCU should be sent");
    }

    #[tokio::test]
    async fn local_combined_stale_reprepares_against_engine_hash_and_is_bounded() {
        for exhaust in [false, true] {
            let (forkchoice, payload, header) = local_combined_fixture().await;
            let older = forkchoice.provider.headers_by_number[&9].hash_slow();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut pending = Box::pin(submit_mined_block(&forkchoice, &tx, payload, &header));
            for attempt in 0..if exhaust { MAX_FORKCHOICE_ATTEMPTS } else { 2 } {
                assert!(futures::poll!(&mut pending).is_pending());
                let EngineApiRequest::InsertExecutedBlockAndForkchoice {
                    state,
                    expected_head,
                    tx,
                    ..
                } = rx.try_recv().unwrap()
                else {
                    panic!("combined request expected")
                };
                assert_eq!(
                    expected_head,
                    if attempt % 2 == 0 { header.parent_hash } else { older }
                );
                if !exhaust && attempt == 1 {
                    tx.send(Ok(local_combined_reply(
                        state,
                        PayloadStatusEnum::Valid,
                        header.hash_slow(),
                        header.number,
                    )))
                    .unwrap();
                } else {
                    tx.send(Ok(LocalBlockOutcome::StaleHead {
                        actual_head: alloy_eips::BlockNumHash::new(
                            if attempt % 2 == 0 { 9 } else { 10 },
                            if attempt % 2 == 0 { older } else { header.parent_hash },
                        ),
                    }))
                    .unwrap();
                }
            }
            if exhaust {
                assert!(matches!(pending.await, Err(LocalImportError::StaleHead)));
            } else {
                assert_eq!(pending.await.unwrap(), LocalImportStatus::Canonical);
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn local_combined_nonvalid_and_nonselected_results_are_not_commits() {
        for case in 0..7 {
            let (forkchoice, payload, header) = local_combined_fixture().await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut pending = Box::pin(submit_mined_block(&forkchoice, &tx, payload, &header));
            assert!(futures::poll!(&mut pending).is_pending());
            let EngineApiRequest::InsertExecutedBlockAndForkchoice { state, tx, .. } =
                rx.try_recv().unwrap()
            else {
                panic!("combined request expected")
            };
            let result = match case {
                0 => LocalBlockOutcome::NotRetained,
                1 => LocalBlockOutcome::FinalityConflict,
                2 => local_combined_reply(
                    state,
                    PayloadStatusEnum::Syncing,
                    header.parent_hash,
                    header.number - 1,
                ),
                3 => local_combined_reply(
                    state,
                    PayloadStatusEnum::Invalid { validation_error: "invalid test block".into() },
                    header.parent_hash,
                    header.number - 1,
                ),
                4 => local_combined_reply(
                    state,
                    PayloadStatusEnum::Valid,
                    header.parent_hash,
                    header.number - 1,
                ),
                _ => LocalBlockOutcome::Forkchoice {
                    outcome: OnForkChoiceUpdated::invalid_state(),
                    state,
                    canonical_head: alloy_eips::BlockNumHash::new(
                        header.number - 1,
                        header.parent_hash,
                    ),
                    finalized: None,
                    safe: None,
                },
            };
            if case == 6 {
                tx.send(Err(reth_provider::ProviderError::HeaderNotFound(
                    header.hash_slow().into(),
                )))
                .unwrap();
            } else {
                tx.send(Ok(result)).unwrap();
            }
            let result = pending.await;
            match case {
                0 => assert!(matches!(result, Err(LocalImportError::NotRetained))),
                1 => assert!(matches!(result, Err(LocalImportError::FinalityConflict))),
                2 => assert_eq!(result.unwrap(), LocalImportStatus::Deferred),
                3 => assert!(
                    matches!(result, Err(LocalImportError::Invalid(error)) if error == "invalid test block")
                ),
                4 => assert_eq!(result.unwrap(), LocalImportStatus::SideBranch),
                5 => assert!(matches!(result, Err(LocalImportError::Forkchoice(_)))),
                _ => assert!(matches!(
                    result,
                    Err(LocalImportError::Provider(reth_provider::ProviderError::HeaderNotFound(
                        _
                    )))
                )),
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn local_combined_preparation_failure_retains_execution_without_fcu() {
        let (mut forkchoice, payload, header) = local_combined_fixture().await;
        forkchoice.provider.headers_by_hash.clear();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(matches!(
            submit_mined_block(&forkchoice, &tx, payload, &header).await,
            Err(LocalImportError::Preparation(ParliaConsensusErr::HeadHashNotFound))
        ));
        assert_matches_local_insert(rx.try_recv().unwrap(), header.hash_slow());
        assert!(rx.try_recv().is_err());
    }

    fn assert_matches_local_insert(
        request: EngineApiRequest<BscPayloadTypes, BscPrimitives>,
        hash: B256,
    ) {
        let EngineApiRequest::InsertExecutedBlock(payload) = request else {
            panic!("insertion-only fallback expected")
        };
        assert_eq!(payload.recovered_block.hash(), hash);
    }

    #[tokio::test(start_paused = true)]
    async fn local_combined_timeout_and_transport_errors_do_not_mean_no_mutation() {
        for timeout in [false, true] {
            let (forkchoice, payload, header) = local_combined_fixture().await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut pending = Box::pin(submit_mined_block(&forkchoice, &tx, payload, &header));
            assert!(futures::poll!(&mut pending).is_pending());
            let request = rx.try_recv().unwrap();
            if timeout {
                tokio::time::advance(LOCAL_IMPORT_TIMEOUT).await;
                assert!(matches!(pending.await, Err(LocalImportError::Timeout(_))));
                drop(request);
            } else {
                drop(request);
                assert!(matches!(pending.await, Err(LocalImportError::ReplyDropped(_))));
            }
        }
        let (forkchoice, payload, header) = local_combined_fixture().await;
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        assert!(matches!(
            submit_mined_block(&forkchoice, &tx, payload, &header).await,
            Err(LocalImportError::QueueClosed)
        ));
    }

    #[tokio::test]
    async fn can_handle_valid_block() {
        let mut fixture = TestFixture::new(EngineResponses::both_valid()).await;
        fixture
            .assert_block_import(|outcome| {
                matches!(
                    outcome,
                    BlockImportEvent::Outcome(BlockImportOutcome {
                        peer: _,
                        result: Ok(BlockValidation::ValidBlock { .. })
                    })
                )
            })
            .await;
    }

    // Valid structural header for import-path tests. These tests mock execution and
    // deliberately have no snapshot authorizing early relay.
    fn import_test_header(number: u64) -> Header {
        Header {
            number,
            timestamp: number.saturating_mul(3).saturating_add(1),
            gas_limit: 30_000_000,
            difficulty: U256::from(2),
            extra_data: vec![0; 97].into(),
            ..Default::default()
        }
    }

    fn propagation_snapshot(parent: &Header) -> TestSnapshots {
        let mut snapshot = test_snapshot();
        snapshot.0.block_hash = parent.hash_slow();
        snapshot.0.block_number = parent.number;
        snapshot
    }

    fn propagation_test_parent() -> Header {
        Header { number: 10, timestamp: 1, gas_limit: 200_000_000, ..Default::default() }
    }

    fn propagation_test_child(parent: &Header) -> BlockMsg {
        let mut block = BscBlock {
            header: Header {
                number: parent.number + 1,
                timestamp: parent.timestamp + 3,
                parent_hash: parent.hash_slow(),
                gas_limit: parent.gas_limit,
                beneficiary: create_test_block().block.0.block.header.beneficiary,
                difficulty: U256::from(2),
                extra_data: vec![0; 97].into(),
                ..Default::default()
            },
            ..Default::default()
        };
        sign_test_header(&mut block.header);
        NewBlockMessage {
            hash: block.header.hash_slow(),
            block: Arc::new(BscNewBlock(NewBlock { block, td: U128::from(102) }, None)),
        }
    }

    #[test]
    fn manager_guard_rechecks_real_retained_parent_and_child_without_provider_io() {
        let parent = propagation_test_parent();
        let child = propagation_test_child(&parent);
        let cache = Arc::new(AnnouncedBlocks::new(Duration::from_secs(1800), 1, u64::MAX));
        let publication =
            Publication::new(cache.clone(), |_| panic!("manager guard must not read provider"));
        let guard = block_announcement_guard(Some(publication)).unwrap();
        let full = PeerMessage::NewBlock(child.clone());
        let hashes = PeerMessage::NewBlockHashes(NewBlockHashes(vec![BlockHashNumber {
            hash: child.hash,
            number: child.block.0.block.header.number,
        }]));
        assert!(cache.retain(
            Arc::new(BscBlock { header: parent, ..Default::default() }),
            U256::from(100),
            Classification::Canonical,
            cache.view_version()
        ));
        assert!(guard(&full), "public exact parent allows early full propagation");
        assert!(!guard(&hashes), "child is not yet publicly retained");
        assert!(cache.retain(
            Arc::new(child.block.0.block.clone()),
            U256::from(102),
            Classification::Canonical,
            cache.view_version()
        ));
        assert!(!guard(&full), "child admission evicted the parent while manager work waited");
        assert!(guard(&hashes));
        assert!(cache.retain(
            Arc::new(BscBlock::default()),
            U256::ZERO,
            Classification::Sidechain,
            cache.view_version()
        ));
        assert!(!guard(&hashes), "capacity eviction invalidates a queued hash announcement");

        let expired = Arc::new(AnnouncedBlocks::new(Duration::ZERO, 1, u64::MAX));
        assert!(expired.retain(
            Arc::new(child.block.0.block.clone()),
            U256::from(102),
            Classification::Canonical,
            expired.view_version()
        ));
        let guard =
            block_announcement_guard(Some(Publication::new(expired, |_| panic!("no IO")))).unwrap();
        assert!(!guard(&hashes), "expiry is also checked after queue waiting");
        assert!(
            block_announcement_guard(None).is_none(),
            "legacy test configurations stay supported"
        );
    }

    fn assert_bad_bal_outcome(events: &mut propagation::PropagationReceiver, expected: PeerId) {
        let BlockImportEvent::Outcome(BlockImportOutcome {
            peer,
            result: Err(BlockImportError::Other(error)),
        }) = events.try_recv().unwrap()
        else {
            panic!("expected an invalid BAL outcome for the sender");
        };
        assert_eq!(peer, expected);
        assert!(error.is::<crate::node::engine_api::validator::BalAttachmentError>());
        assert!(events.try_recv().is_err(), "unexpected relay after invalid BAL");
    }

    #[tokio::test]
    async fn premature_bal_cannot_relay_an_otherwise_authenticated_block() {
        let parent = propagation_test_parent();
        let mut provider = MockProvider::new();
        provider.insert(parent.clone(), U256::from(100));
        let (mut service, mut engine, mut events) =
            relay_test_service(provider, propagation_snapshot(&parent));
        let mut message = propagation_test_child(&parent);
        let peer = PeerId::random();
        Arc::make_mut(&mut message.block).1 = Some(alloy_primitives::Bytes::from_static(&[0xc0]));
        assert!(service.can_propagate_before_import(&message));
        service.on_new_block(message.clone(), peer);
        assert!(!service.queued_blocks.contains_key(&message.hash));
        assert!(service.pending_imports.is_empty());
        assert_bad_bal_outcome(&mut events, peer);
        assert!(engine.try_recv().is_err());

        // The same authenticated legacy block is still relayable without the attachment.
        Arc::make_mut(&mut message.block).1 = None;
        service.on_new_block(message, peer);
        let _request = poll_until_engine_request(&mut service, &mut engine).await;
        assert!(matches!(
            events.try_recv().unwrap(),
            BlockImportEvent::Announcement(BlockValidation::ValidHeader { .. })
        ));
    }

    fn amsterdam_announcement() -> (Arc<BscChainSpec>, BlockMsg) {
        use crate::hardforks::bsc::BscHardfork;
        use reth_chainspec::{ChainSpecBuilder, EthereumHardfork, ForkCondition};

        let spec = Arc::new(BscChainSpec::from(
            ChainSpecBuilder::mainnet()
                .with_fork(EthereumHardfork::London, ForkCondition::Block(0))
                .with_fork(BscHardfork::Amsterdam, ForkCondition::Timestamp(4))
                .build(),
        ));
        let mut message = propagation_test_child(&propagation_test_parent());
        let header = &mut Arc::make_mut(&mut message.block).0.block.header;
        header.base_fee_per_gas = Some(0);
        header.block_access_list_hash = Some(alloy_primitives::keccak256([0xc0]));
        header.slot_number = spec.bsc_slot_number(header.number, header.timestamp);
        message.hash = header.hash_slow();
        (spec, message)
    }

    #[tokio::test]
    async fn live_bal_requires_complete_announcement_and_allows_same_hash_retry() {
        use alloy_primitives::Bytes;

        let (spec, mut message) = amsterdam_announcement();
        let (mut service, mut engine, mut events) =
            fetched_fixture_with_spec(MockProvider::new(), spec);
        let peer = PeerId::random();
        // Neither absence nor a different list may consume the block's queue slot.
        for attachment in [None, Some(Bytes::from_static(&[0xc1, 0x80]))] {
            Arc::make_mut(&mut message.block).1 = attachment;
            service.on_new_block(message.clone(), peer);
            assert!(!service.queued_blocks.contains_key(&message.hash));
            assert!(!service.processed_blocks.contains(&message.hash));
            assert!(service.pending_imports.is_empty());
            if message.block.1.is_none() {
                // Absence is retryable without blaming the sender.
                assert!(events.try_recv().is_err());
            } else {
                assert_bad_bal_outcome(&mut events, peer);
            }
        }
        let empty = Bytes::from_static(&[0xc0]);
        Arc::make_mut(&mut message.block).1 = Some(empty.clone());
        service.on_new_block(message.clone(), peer);
        assert!(service.queued_blocks.contains_key(&message.hash));
        let BeaconEngineMessage::NewPayload { payload, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("expected complete announcement");
        };
        assert_eq!(payload.block_access_list, Some(empty));
    }

    #[tokio::test]
    async fn committed_but_invalid_bal_is_rejected_before_relay() {
        use alloy_eips::eip7928::AccountChanges;
        use alloy_primitives::{keccak256, Bytes};

        let (spec, mut message) = amsterdam_announcement();
        let (mut service, mut engine, mut events) =
            fetched_fixture_with_spec(MockProvider::new(), spec.clone());
        let account = AccountChanges::default();
        let duplicate = alloy_rlp::encode(vec![account.clone(), account]);
        for raw in [Bytes::from_static(&[0x80]), Bytes::from(duplicate)] {
            let packet = Arc::make_mut(&mut message.block);
            let header = &mut packet.0.block.header;
            header.block_access_list_hash = Some(keccak256(&raw));
            message.hash = header.hash_slow();
            BscConsensus::new(spec.clone())
                .validate_header(&SealedHeader::new(header.clone(), message.hash))
                .unwrap();
            packet.1 = Some(raw);
            let peer = PeerId::random();
            service.on_new_block(message.clone(), peer);
            assert!(!service.queued_blocks.contains_key(&message.hash));
            assert!(service.pending_imports.is_empty());
            assert_bad_bal_outcome(&mut events, peer);
            assert!(engine.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn invalid_bal_on_a_fetch_does_not_penalize_a_live_announcer() {
        let (spec, mut message) = amsterdam_announcement();
        let (mut service, mut engine, mut events) =
            fetched_fixture_with_spec(MockProvider::new(), spec);
        Arc::make_mut(&mut message.block).1 = Some(alloy_primitives::Bytes::from_static(&[0x80]));
        service.on_new_block_inner(message.clone(), PeerId::random(), true);
        assert!(!service.queued_blocks.contains_key(&message.hash));
        assert!(service.pending_imports.is_empty());
        assert!(events.try_recv().is_err());
        assert!(engine.try_recv().is_err());
    }

    #[tokio::test]
    async fn fetched_body_without_bal_still_reaches_engine_for_reconstruction() {
        let (spec, message) = amsterdam_announcement();
        let (mut service, mut engine, _events) =
            fetched_fixture_with_spec(MockProvider::new(), spec);
        service.on_new_block_inner(message.clone(), PeerId::random(), true);
        assert!(service.queued_blocks.contains_key(&message.hash));
        let BeaconEngineMessage::NewPayload { payload, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("expected fetched body");
        };
        assert_eq!(
            payload.block.header.block_access_list_hash,
            Some(alloy_primitives::keccak256([0xc0]))
        );
        assert!(payload.block_access_list.is_none());
    }

    #[tokio::test]
    async fn full_block_with_queryable_parent_propagates_before_engine_execution() {
        let parent = propagation_test_parent();
        let mut provider = MockProvider::new();
        provider.insert(parent.clone(), U256::from(100));
        let (mut service, mut engine, mut events) = fetched_fixture(provider);
        service.relay_snapshots = Some(Arc::new(propagation_snapshot(&parent)));
        let message = propagation_test_child(&parent);
        assert!(service.can_propagate_before_import(&message));
        service.on_new_block(message.clone(), PeerId::random());
        let request = poll_until_engine_request(&mut service, &mut engine).await;
        assert!(matches!(request, BeaconEngineMessage::NewPayload { .. }));
        let BlockImportEvent::Announcement(BlockValidation::ValidHeader { block }) =
            events.try_recv().expect("full block must not wait for child execution")
        else {
            panic!("expected full-block propagation")
        };
        assert_eq!(block.hash, message.hash);
        assert!(engine.try_recv().is_err(), "Engine request remains unanswered");
        assert_eq!(service.pending_imports.len(), 1);
    }

    #[tokio::test]
    async fn full_block_does_not_propagate_with_missing_or_invalid_parent_header() {
        let parent = propagation_test_parent();
        for has_parent in [false, true] {
            let mut provider = MockProvider::new();
            if has_parent {
                provider.insert(parent.clone(), U256::from(100));
            }
            let (mut service, mut engine, mut events) = fetched_fixture(provider);
            let mut message = propagation_test_child(&parent);
            if has_parent {
                // Parent exists, but this child does not follow its height.
                Arc::make_mut(&mut message.block).0.block.header.number += 1;
                message.hash = message.block.0.block.header.hash_slow();
            }
            service.on_new_block(message, PeerId::random());
            assert!(events.try_recv().is_err(), "unsafe NewBlock must not escape");
            assert_eq!(service.pending_imports.len(), 1, "import/recovery must still run");
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            if has_parent {
                poll_until_imports_complete(&mut service).await;
                assert!(engine.try_recv().is_err());
                assert!(matches!(
                    events.try_recv(),
                    Ok(BlockImportEvent::Outcome(Outcome { result: Err(_), .. }))
                ));
                assert!(events.try_recv().is_err());
                continue;
            }
            let BeaconEngineMessage::NewPayload { tx, .. } =
                poll_until_engine_request(&mut service, &mut engine).await
            else {
                panic!("Engine import must still be admitted")
            };
            tx.send(Ok(PayloadStatus::new(
                PayloadStatusEnum::Invalid { validation_error: "invalid child".into() },
                None,
            )))
            .unwrap();
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            assert!(events.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn deferred_full_block_propagates_after_parent_becomes_queryable_and_import_is_valid() {
        let parent = propagation_test_parent();
        let mut provider = MockProvider::new();
        provider.insert(Header { number: 9, ..Default::default() }, U256::from(98));
        provider.engine_tds.insert(parent.hash_slow(), U256::from(100));
        let shared_headers = provider.concurrent_headers.clone();
        let (mut service, mut engine, mut events) = fetched_fixture(provider);
        let message = propagation_test_child(&parent);
        service.on_new_block(message.clone(), PeerId::random());
        assert!(events.try_recv().is_err());
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::NewPayload { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("new payload expected")
        };
        // Simulate the parent being imported by the concurrent shared recovery path.
        shared_headers.write().insert(parent.hash_slow(), parent);
        assert!(events.try_recv().is_err(), "parent alone does not validate the child");
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None))).unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(events.try_recv().is_err(), "forkchoice must complete before deferred diffusion");
        let BeaconEngineMessage::ForkchoiceUpdated { tx, preserve_finalized: true, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("expected an import forkchoice preserving finality")
        };
        tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(PayloadStatusEnum::Valid, None))))
            .unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BlockImportEvent::Announcement(BlockValidation::ValidHeader { block }) =
            events.try_recv().expect("deferred full block must eventually be forwarded")
        else {
            panic!("expected deferred full-block diffusion")
        };
        assert_eq!(block.hash, message.hash);
        assert!(matches!(events.try_recv().unwrap(), BlockImportEvent::Outcome(_)));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn deferred_full_block_stays_retryable_if_engine_valid_parent_is_not_queryable() {
        let parent = propagation_test_parent();
        let mut provider = MockProvider::new();
        provider.insert(Header { number: 9, ..Default::default() }, U256::from(98));
        provider.engine_tds.insert(parent.hash_slow(), U256::from(100));
        let shared_headers = provider.concurrent_headers.clone();
        let (mut service, mut engine, mut events) = fetched_fixture(provider);
        let message = propagation_test_child(&parent);
        let peer = PeerId::random();
        service.on_new_block(message.clone(), peer);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::NewPayload { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("new payload expected")
        };
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None))).unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::ForkchoiceUpdated { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("forkchoice expected")
        };
        tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(PayloadStatusEnum::Valid, None))))
            .unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(events.try_recv().is_err(), "Engine validation alone must not authorize diffusion");
        assert!(!service.processed_blocks.contains(&message.hash));
        assert!(!service.queued_blocks.contains_key(&message.hash));
        assert!(service.pending_imports.is_empty());

        service.relay_snapshots = Some(Arc::new(propagation_snapshot(&parent)));
        shared_headers.write().insert(parent.hash_slow(), parent);
        service.on_new_block(message.clone(), peer);
        let _request = poll_until_engine_request(&mut service, &mut engine).await;
        let BlockImportEvent::Announcement(BlockValidation::ValidHeader { block }) =
            events.try_recv().expect("a safe retry must not be lost to deduplication")
        else {
            panic!("full-block propagation expected")
        };
        assert_eq!(block.hash, message.hash);
        assert_eq!(service.pending_imports.len(), 1);
    }

    fn direct_service() -> (
        ImportService<MockProvider>,
        propagation::PropagationReceiver,
        mpsc::UnboundedReceiver<BeaconEngineMessage<BscPayloadTypes>>,
    ) {
        let (service, engine, events) = fetched_fixture(MockProvider::new());
        (service, events, engine)
    }

    /// Poll the service until the engine receives a request. Relay validation runs on the
    /// blocking pool before `new_payload`, so a single poll is not enough.
    async fn poll_until_engine_request(
        service: &mut ImportService<MockProvider>,
        engine: &mut mpsc::UnboundedReceiver<BeaconEngineMessage<BscPayloadTypes>>,
    ) -> BeaconEngineMessage<BscPayloadTypes> {
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            assert!(Pin::new(&mut *service).poll(&mut cx).is_pending());
            if let Ok(message) = engine.try_recv() {
                if let BeaconEngineMessage::NewPayload { payload, .. } = &message {
                    service
                        .forkchoice_engine
                        .provider
                        .engine_headers
                        .write()
                        .insert(payload.block_hash_cached(), payload.block.header.clone());
                }
                if let BeaconEngineMessage::QueryTd { hash, tx, .. } = message {
                    let _ = tx.send(Ok(service.forkchoice_engine.provider.engine_td(hash)));
                    continue;
                }
                return message;
            }
            assert!(std::time::Instant::now() < deadline, "no engine request");
            tokio::task::yield_now().await;
        }
    }

    /// Poll the service until every pending import has completed and been processed.
    async fn poll_until_imports_complete(service: &mut ImportService<MockProvider>) {
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !service.pending_imports.is_empty() {
            assert!(Pin::new(&mut *service).poll(&mut cx).is_pending());
            assert!(std::time::Instant::now() < deadline, "imports did not complete");
            tokio::task::yield_now().await;
        }
    }

    async fn assert_rejected_before_propagation(mut block: BlockMsg, mismatch: bool) {
        block.hash = if mismatch { B256::random() } else { block.block.0.block.header.hash_slow() };
        let hash = block.hash;
        let peer = PeerId::random();
        let (mut service, mut events, mut engine) = direct_service();
        service.on_new_block(block, peer);
        assert!(!service.queued_blocks.contains_key(&hash), "invalid header was queued");
        assert!(!service.processed_blocks.contains(&hash));
        assert!(service.pending_imports.is_empty());
        assert!(matches!(events.try_recv().unwrap(), BlockImportEvent::Outcome(
            BlockImportOutcome { peer: actual, result: Err(_) }) if actual == peer));
        assert!(events.try_recv().is_err(), "invalid header was announced");
        let waker = futures::task::noop_waker();
        assert!(Pin::new(&mut service).poll(&mut Context::from_waker(&waker)).is_pending());
        assert!(engine.try_recv().is_err(), "invalid header reached engine");
    }

    #[tokio::test]
    async fn rejects_gas_over_limit_before_propagation() {
        let mut block = create_test_block();
        let header = &mut Arc::make_mut(&mut block.block).0.block.header;
        header.gas_used = header.gas_limit + 1;
        assert_rejected_before_propagation(block, false).await;
    }

    #[tokio::test]
    async fn rejects_short_extra_data_before_propagation() {
        let mut block = create_test_block();
        Arc::make_mut(&mut block.block).0.block.header.extra_data = vec![0; 96].into();
        assert_rejected_before_propagation(block, false).await;
    }

    #[tokio::test]
    async fn rejects_hash_mismatch_before_propagation() {
        assert_rejected_before_propagation(create_test_block(), true).await;
    }

    #[tokio::test]
    async fn extreme_block_number_does_not_overflow_stale_guard() {
        let mut block = create_test_block();
        let header = &mut Arc::make_mut(&mut block.block).0.block.header;
        header.number = u64::MAX;
        header.base_fee_per_gas = Some(0);
        block.hash = header.hash_slow();
        let hash = block.hash;
        let (mut service, _events, _engine) = direct_service();
        service.on_new_block(block, PeerId::random());
        // Even extreme heights must enter payload validation and remain retryable.
        assert!(!service.processed_blocks.contains(&hash));
        assert!(service.queued_blocks.contains_key(&hash));
    }

    /// A header that passes the admission check is queued and submitted for execution. It is
    /// not relayed on admission: relay waits for full relay validation (deferred here, as the
    /// parent is unknown) or for the engine's verdict.
    #[tokio::test]
    async fn valid_header_is_queued_and_submitted_without_early_relay() {
        let (mut service, mut events, mut engine) = direct_service();
        let block = create_test_block();
        let hash = block.hash;
        service.on_new_block(block, PeerId::random());
        assert!(service.queued_blocks.contains_key(&hash));
        assert!(events.try_recv().is_err(), "relayed on admission");
        assert!(matches!(
            poll_until_engine_request(&mut service, &mut engine).await,
            BeaconEngineMessage::NewPayload { .. }
        ));
        assert!(events.try_recv().is_err(), "relayed before validation or engine VALID");
    }

    #[tokio::test]
    async fn completed_imports_clear_queue_without_penalizing_execution_failures() {
        for status in [
            Some(PayloadStatusEnum::Invalid { validation_error: "execution failed".into() }),
            Some(PayloadStatusEnum::Syncing),
            None,
        ] {
            let (mut service, mut events, mut engine) = direct_service();
            let block = create_test_block();
            let hash = block.hash;
            // Recovery lifetime is tested separately; isolate terminal import cleanup.
            service.failed_heads.mark_failed(hash);
            service.on_new_block(block, PeerId::random());
            let BeaconEngineMessage::NewPayload { tx, .. } =
                poll_until_engine_request(&mut service, &mut engine).await
            else {
                panic!("expected new payload");
            };
            if let Some(status) = status {
                tx.send(Ok(PayloadStatus::new(status, None))).unwrap();
            } else {
                drop(tx);
            }
            poll_until_imports_complete(&mut service).await;
            assert!(!service.queued_blocks.contains_key(&hash), "completed import remained queued");
            assert!(!service.processed_blocks.contains(&hash));
            // The header's relay was deferred (unknown parent) and execution did not succeed, so
            // nothing is announced, and the peer is not penalized.
            assert!(events.try_recv().is_err(), "deferred header relayed or peer penalized");
        }
    }

    #[tokio::test]
    async fn missing_blob_does_not_queue_or_forward_and_can_be_retried() {
        use crate::node::network::data_availability::tests::blob_block;
        let spec = Arc::new(BscChainSpec::from(
            reth_chainspec::ChainSpecBuilder::mainnet()
                .cancun_activated()
                .without_fork(reth_chainspec::EthereumHardfork::Prague)
                .with_fork(
                    crate::hardforks::bsc::BscHardfork::Cancun,
                    reth_chainspec::ForkCondition::Timestamp(0),
                )
                .build(),
        ));
        let (to_engine, mut from_engine) = mpsc::unbounded_channel();
        let (_, from_network) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (_, from_local) = mpsc::channel(propagation::LOCAL_BLOCK_CAPACITY);
        let (_, from_hashes) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (to_network, mut events) = propagation::channel();
        let mut service = ImportService::new(
            MockProvider::new(),
            spec.clone(),
            ConsensusEngineHandle::new(to_engine),
            from_network,
            from_local,
            from_hashes,
            to_network,
        );
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let mut block = blob_block(now);
        block.header.extra_data = vec![0; 97].into();
        block.header.base_fee_per_gas = Some(0);
        block.header.withdrawals_root = Some(crate::consensus::parlia::EMPTY_WITHDRAWALS_HASH);
        block.header.blob_gas_used = Some(2 * alloy_eips::eip4844::DATA_GAS_PER_BLOB);
        block.header.excess_blob_gas = Some(0);
        let hash = block.header.hash_slow();
        for sidecar in block.body.sidecars.as_mut().unwrap() {
            sidecar.block_hash = hash;
        }
        BscConsensus::new(spec.clone())
            .validate_header(&SealedHeader::new(block.header.clone(), hash))
            .expect("blob test header must pass basic consensus validation");
        let good = NewBlockMessage {
            hash,
            block: Arc::new(BscNewBlock(NewBlock { block, td: U128::ZERO }, None)),
        };
        // The same retry rule applies while waiting for the clock. An incomplete
        // delivery must not reserve the hash or suppress a complete replacement.
        let mut early = good.clone();
        let body = &mut Arc::make_mut(&mut early.block).0.block;
        body.header.timestamp = future_payload::wall_time().as_secs() + 15;
        body.header.transactions_root =
            alloy_consensus::proofs::calculate_transaction_root(&body.body.inner.transactions);
        early.hash = body.header.hash_slow();
        for sidecar in body.body.sidecars.as_mut().unwrap() {
            sidecar.block_hash = early.hash;
        }
        let mut incomplete = early.clone();
        Arc::make_mut(&mut incomplete.block).0.block.body.sidecars = None;
        service.on_new_block(incomplete, PeerId::random());
        assert!(!service.forkchoice_engine.future_payloads.contains(early.hash));
        service.on_new_block(early.clone(), PeerId::random());
        assert!(service.forkchoice_engine.future_payloads.contains(early.hash));
        assert!(service.pending_imports.is_empty());

        let mut missing = good.clone();
        Arc::make_mut(&mut missing.block).0.block.body.sidecars = None;
        service.on_new_block(missing, PeerId::random());
        assert!(!service.queued_blocks.contains_key(&hash));
        assert!(!service.processed_blocks.contains(&hash));
        assert!(service.pending_imports.is_empty());
        assert!(events.try_recv().is_err());
        assert!(from_engine.try_recv().is_err());

        service.on_new_block(good, PeerId::random());
        assert!(service.queued_blocks.contains_key(&hash));
        assert_eq!(service.pending_imports.len(), 1);
        // Body availability permits import, but its unknown parent still forbids early diffusion.
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn local_backpressure_reaches_producer_without_blocking_remote_imports() {
        let (engine_tx, mut engine_rx) = mpsc::unbounded_channel();
        let (network_tx, network_rx) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (local_tx, local_rx) = mpsc::channel(propagation::LOCAL_BLOCK_CAPACITY);
        let (_, hashes_rx) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (mut events_tx, mut events_rx) = propagation::channel();
        let block = create_test_block();
        for _ in 0..propagation::LOCAL_BLOCK_CAPACITY {
            futures::future::poll_fn(|cx| events_tx.poll_local_permit(cx))
                .await
                .unwrap()
                .send(block.clone());
            local_tx.try_send(IncomingLocalBlock::Unexecuted(block.clone())).unwrap();
        }
        let mut service = ImportService::new(
            MockProvider::new(),
            Arc::new(BscChainSpec::from(bsc_mainnet())),
            ConsensusEngineHandle::new(engine_tx),
            network_rx,
            local_rx,
            hashes_rx,
            events_tx,
        );
        let send = local_tx.send(IncomingLocalBlock::Unexecuted(block.clone()));
        tokio::pin!(send);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(send.as_mut().poll(&mut cx).is_pending());
        network_tx.try_send((block, PeerId::random())).unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert_eq!(service.from_local.len(), propagation::LOCAL_BLOCK_CAPACITY);
        assert!(service.pending_local_imports.is_empty());
        assert!(matches!(
            poll_until_engine_request(&mut service, &mut engine_rx).await,
            BeaconEngineMessage::NewPayload { .. }
        ));
        assert!(send.as_mut().poll(&mut cx).is_pending());

        // Taking one grouped local block releases one slot and resumes local admission.
        assert!(matches!(
            events_rx.try_recv(),
            Ok(BlockImportEvent::Announcement(BlockValidation::ValidHeader { .. }))
        ));
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert_eq!(service.pending_local_imports.len(), 1);
        assert!(matches!(send.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }

    #[tokio::test]
    async fn local_fallback_waits_for_validation_and_uses_local_propagation() {
        let (engine_tx, mut engine_rx) = mpsc::unbounded_channel();
        let (_, network_rx) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (local_tx, local_rx) = mpsc::channel(propagation::LOCAL_BLOCK_CAPACITY);
        let (_, hashes_rx) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (events_tx, mut events_rx) = propagation::channel();
        let mut service = ImportService::new(
            MockProvider::new(),
            Arc::new(BscChainSpec::from(bsc_mainnet())),
            ConsensusEngineHandle::new(engine_tx),
            network_rx,
            local_rx,
            hashes_rx,
            events_tx,
        );
        // Remote saturation must not reject a local fallback block.
        for _ in 0..MAX_PENDING_IMPORTS {
            service.pending_imports.push(Box::pin(futures::future::pending()));
        }
        local_tx.send(IncomingLocalBlock::Unexecuted(create_test_block())).await.unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(events_rx.try_recv().is_err());
        let BeaconEngineMessage::NewPayload { tx, .. } = engine_rx.try_recv().unwrap() else {
            panic!("local fallback did not reach Engine");
        };
        tx.send(Ok(PayloadStatus::new(
            PayloadStatusEnum::Invalid { validation_error: "test".into() },
            None,
        )))
        .unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(events_rx.try_recv().is_err());
        assert!(service.pending_local_imports.is_empty());
        // Invalid work releases its reserved slot; a subsequent valid submission can proceed.
        local_tx.send(IncomingLocalBlock::Unexecuted(create_test_block())).await.unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::NewPayload { tx, .. } = engine_rx.try_recv().unwrap() else {
            panic!("local capacity was not released");
        };
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None))).unwrap();
        // Fork-choice may require a reply, depending on the fixture's canonical head.
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        if let Ok(BeaconEngineMessage::ForkchoiceUpdated { tx, .. }) = engine_rx.try_recv() {
            tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
                PayloadStatusEnum::Valid,
                None,
            ))))
            .unwrap();
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        }
        assert!(matches!(
            events_rx.try_recv(),
            Ok(BlockImportEvent::Announcement(BlockValidation::ValidHeader { .. }))
        ));
        assert!(matches!(
            events_rx.try_recv(),
            Ok(BlockImportEvent::Announcement(BlockValidation::ValidBlock { .. }))
        ));
        assert!(service.pending_local_imports.is_empty());
    }

    #[tokio::test]
    async fn closed_propagation_stops_import_service_with_error() {
        let (engine_tx, _engine_rx) = mpsc::unbounded_channel();
        let (_, network_rx) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (_, local_rx) = mpsc::channel(propagation::LOCAL_BLOCK_CAPACITY);
        let (_, hashes_rx) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (events_tx, events_rx) = propagation::channel();
        drop(events_rx);
        let mut service = ImportService::new(
            MockProvider::new(),
            Arc::new(BscChainSpec::from(bsc_mainnet())),
            ConsensusEngineHandle::new(engine_tx),
            network_rx,
            local_rx,
            hashes_rx,
            events_tx,
        );
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(matches!(Pin::new(&mut service).poll(&mut cx), Poll::Ready(Err(_))));
    }

    #[tokio::test]
    async fn slow_engine_bounds_imports_and_completion_allows_retry() {
        let (tx, mut engine_rx) = mpsc::unbounded_channel();
        let (_, network_rx) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (_, local_rx) = mpsc::channel(propagation::LOCAL_BLOCK_CAPACITY);
        let (_, hashes_rx) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (events_tx, mut events_rx) = propagation::channel();
        let mut service = ImportService::new(
            MockProvider::new(),
            Arc::new(BscChainSpec::from(bsc_mainnet())),
            ConsensusEngineHandle::new(tx),
            network_rx,
            local_rx,
            hashes_rx,
            events_tx,
        );
        let peer = PeerId::random();
        let make_block = |n: u64| {
            let block = BscBlock {
                header: Header {
                    number: 1,
                    extra_data: {
                        let mut extra = vec![0; 97];
                        extra[..8].copy_from_slice(&n.to_be_bytes());
                        extra.into()
                    },
                    ..import_test_header(1)
                },
                body: BscBlockBody::default(),
            };
            NewBlockMessage {
                hash: block.header.hash_slow(),
                block: Arc::new(BscNewBlock(NewBlock { block, td: U128::ZERO }, None)),
            }
        };
        for n in 0..1024 {
            service.on_new_block(make_block(n), peer);
        }
        assert_eq!(service.pending_imports.len(), MAX_PENDING_IMPORTS);
        let rejected = make_block(1023);
        assert!(!service.queued_blocks.contains_key(&rejected.hash));
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let mut replies = Vec::new();
        for _ in 0..MAX_PENDING_IMPORTS {
            let BeaconEngineMessage::NewPayload { tx, .. } =
                poll_until_engine_request(&mut service, &mut engine_rx).await
            else {
                panic!("new payload");
            };
            replies.push(tx);
        }
        assert_eq!(replies.len(), MAX_PENDING_IMPORTS);
        for _ in 0..100 {
            service.on_new_block(make_block(2000), peer);
        }
        assert_eq!(service.pending_imports.len(), MAX_PENDING_IMPORTS);
        for tx in replies {
            let _ = tx.send(Ok(PayloadStatus::new(
                PayloadStatusEnum::Invalid { validation_error: "test".into() },
                None,
            )));
        }
        while events_rx.try_recv().is_ok() {}
        // The service deliberately limits completions per poll for fairness.
        poll_until_imports_complete(&mut service).await;
        assert!(service.pending_imports.is_empty());
        service.on_new_block(rejected.clone(), peer);
        assert_eq!(service.pending_imports.len(), 1);
        assert!(service.queued_blocks.contains_key(&rejected.hash));
    }

    #[tokio::test]
    async fn valid_header_can_relay_before_execution_rejection() {
        // When new_payload returns Invalid, the peer should NOT be penalized.
        // A header-valid block with a queryable parent may be announced early;
        // an Engine execution rejection must still not penalize its sender.
        let parent = test_parent();
        let mut provider = MockProvider::new();
        provider.insert(parent.clone(), U256::from(100));
        let mut fixture =
            TestFixture::new_with_provider(EngineResponses::invalid_new_payload(), provider).await;
        fixture
            .assert_block_import_with_block(create_test_block(), |outcome| {
                matches!(
                    outcome,
                    BlockImportEvent::Announcement(BlockValidation::ValidHeader { .. })
                )
            })
            .await;

        // Verify no error outcome was emitted
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut extra = Vec::new();
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(200);
        loop {
            match fixture.handle.poll_outcome(&mut cx) {
                Poll::Ready(Some(event)) => extra.push(event),
                Poll::Ready(None) => break,
                Poll::Pending => {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
        }
        assert!(
            !extra.iter().any(|e| matches!(
                e,
                BlockImportEvent::Outcome(BlockImportOutcome { result: Err(_), .. })
            )),
            "Should not penalize peer for Invalid new_payload. Extra events: {extra:?}"
        );
    }

    #[tokio::test]
    async fn invalid_peer_headers_are_neither_relayed_nor_executed() {
        for case in [
            "extra",
            "signer",
            "unauthorized",
            "difficulty",
            "parent_time",
            "body",
            "ommers",
            "withdrawals",
        ] {
            let mut provider = MockProvider::new();
            provider.insert(test_parent(), U256::from(1));
            let mut snapshots = test_snapshot();
            let mut block = create_test_block();
            let header = &mut Arc::make_mut(&mut block.block).0.block.header;
            match case {
                "extra" => header.extra_data = vec![0; 32].into(),
                "signer" => header.beneficiary = alloy_primitives::Address::ZERO,
                "unauthorized" => snapshots.0.validators = vec![alloy_primitives::Address::ZERO],
                "difficulty" => {
                    header.difficulty = crate::consensus::parlia::DIFF_NOTURN;
                    sign_test_header(header);
                }
                "parent_time" => header.timestamp = test_parent().timestamp,
                "body" => header.transactions_root = B256::ZERO,
                "ommers" | "withdrawals" => {}
                _ => unreachable!(),
            }
            block.hash = header.hash_slow();
            // Change only the body: the previously valid signed header stays intact.
            let body = &mut Arc::make_mut(&mut block.block).0.block.body;
            match case {
                "ommers" => body.inner.ommers.push(Header::default()),
                "withdrawals" => body.inner.withdrawals = Some(Default::default()),
                _ => {}
            }
            let (mut service, mut engine, mut events) = relay_test_service(provider, snapshots);
            service.on_new_block(block, PeerId::random());
            let outcome = if service.pending_imports.is_empty() {
                // Rejected by the stateless admission check before anything was queued.
                let Ok(BlockImportEvent::Outcome(outcome)) = events.try_recv() else {
                    panic!("{case}: expected a rejection at admission");
                };
                outcome
            } else {
                assert!(events.try_recv().is_err(), "{case}: relayed on admission");
                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    service.pending_imports.next(),
                )
                .await
                .expect(case)
                .and_then(|result| result.outcome)
                .expect("header rejection")
            };
            assert!(outcome.result.is_err(), "{case}: accepted invalid header");
            assert!(events.try_recv().is_err(), "{case}: relayed after validation");
            assert!(engine.try_recv().is_err(), "{case}: sent to execution engine");
        }
    }

    /// A valid header with a body that does not match it (here an extra ommer) is rejected, but
    /// its hash must not stay queued: a correct copy of the block from another peer still
    /// imports.
    #[tokio::test]
    async fn correct_body_is_retried_after_body_validation_fails() {
        let mut provider = MockProvider::new();
        provider.insert(test_parent(), U256::from(1));
        let good = create_test_block();
        let mut bad = good.clone();
        Arc::make_mut(&mut bad.block).0.block.body.inner.ommers.push(Header::default());
        let (mut service, _engine, mut events) = relay_test_service(provider, test_snapshot());

        let bad_peer = PeerId::random();
        service.on_new_block(bad, bad_peer);
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !service.pending_imports.is_empty() {
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            assert!(tokio::time::Instant::now() < deadline, "body rejection did not complete");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let Ok(BlockImportEvent::Outcome(outcome)) = events.try_recv() else {
            panic!("expected a bad-block outcome");
        };
        assert_eq!(outcome.peer, bad_peer);
        assert!(outcome.result.is_err());
        assert!(!service.queued_blocks.contains_key(&good.hash));

        service.on_new_block(good.clone(), PeerId::random());
        assert!(service.queued_blocks.contains_key(&good.hash));
        assert_eq!(service.pending_imports.len(), 1, "the correct body must be imported");
    }

    /// go-bsc's fetcher fills in an empty withdrawals list when the header commits to the empty
    /// root and the propagated body omits it. The body-commitment check itself stays strict.
    #[test]
    fn new_block_fills_in_omitted_empty_withdrawals() {
        use crate::consensus::parlia::EMPTY_WITHDRAWALS_HASH;
        use reth::consensus::Consensus;

        let consensus = crate::node::consensus::BscConsensus::new(Arc::new(BscChainSpec::from(
            crate::chainspec::bsc::bsc_mainnet(),
        )));
        let mut block = create_test_block().block.0.block.clone();
        block.header.withdrawals_root = Some(EMPTY_WITHDRAWALS_HASH);
        block.body.inner.withdrawals = None;
        let header = reth_primitives_traits::SealedHeader::seal_slow(block.header.clone());
        assert!(
            consensus.validate_body_against_header(&block.body, &header).is_err(),
            "the body-commitment check must stay strict"
        );

        normalize_empty_withdrawals(&mut block);
        assert_eq!(block.body.inner.withdrawals, Some(Default::default()));
        assert!(consensus.validate_body_against_header(&block.body, &header).is_ok());

        // Any other withdrawals root is left alone, and so is a header without one.
        for withdrawals_root in [Some(B256::repeat_byte(1)), None] {
            let mut other = create_test_block().block.0.block.clone();
            other.header.withdrawals_root = withdrawals_root;
            other.body.inner.withdrawals = None;
            normalize_empty_withdrawals(&mut other);
            assert_eq!(other.body.inner.withdrawals, None);
        }
    }

    #[tokio::test]
    async fn deferred_peer_headers_relay_only_after_engine_validation() {
        for context in ["parent", "snapshot", "snapshot_mismatch"] {
            for status in [
                PayloadStatusEnum::Valid,
                PayloadStatusEnum::Invalid { validation_error: "test rejection".into() },
                PayloadStatusEnum::Syncing,
                PayloadStatusEnum::Accepted,
            ] {
                let mut provider = MockProvider::new();
                if context != "parent" {
                    provider.insert(test_parent(), U256::from(1));
                } else {
                    // Keep a canonical head for forkchoice while withholding the
                    // incoming block's exact parent from public header lookup.
                    provider.engine_tds.insert(test_parent().hash_slow(), U256::from(1));
                    provider.insert(
                        Header { gas_limit: 30_000_000, ..Default::default() },
                        U256::from(1),
                    );
                }
                let mut snapshots = test_snapshot();
                if context == "snapshot" {
                    snapshots.0.block_hash = B256::ZERO;
                } else if context == "snapshot_mismatch" {
                    snapshots.0.block_number = 123;
                }
                let block = create_test_block();
                let (mut service, mut engine, mut events) = relay_test_service(provider, snapshots);
                // Keep this test isolated from ancestor-recovery tasks.
                service.failed_heads.mark_failed(block.hash);
                service.on_new_block(block, PeerId::random());
                assert!(events.try_recv().is_err());
                let BeaconEngineMessage::NewPayload { tx, .. } =
                    poll_until_engine_request(&mut service, &mut engine).await
                else {
                    panic!("expected NewPayload")
                };
                assert!(events.try_recv().is_err(), "{context}: relayed before engine verdict");
                let accepted = matches!(status, PayloadStatusEnum::Accepted);
                let valid = matches!(status, PayloadStatusEnum::Valid) || accepted;
                tx.send(Ok(PayloadStatus::new(status, None))).unwrap();
                if accepted {
                    let message = poll_until_engine_request(&mut service, &mut engine).await;
                    assert!(events.try_recv().is_err(), "ACCEPTED must not authorize relay");
                    let BeaconEngineMessage::NewPayload { tx, .. } = message else {
                        panic!("forkchoice must wait for VALID");
                    };
                    tx.send(Ok(PayloadStatus::from_status(PayloadStatusEnum::Valid))).unwrap();
                }
                if valid {
                    let BeaconEngineMessage::ForkchoiceUpdated { tx, .. } =
                        poll_until_engine_request(&mut service, &mut engine).await
                    else {
                        panic!("expected forkchoice")
                    };
                    assert!(events.try_recv().is_err(), "forkchoice still pending");
                    tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
                        PayloadStatusEnum::Valid,
                        None,
                    ))))
                    .unwrap();
                }
                poll_until_imports_complete(&mut service).await;
                if valid && context != "parent" {
                    assert!(matches!(
                        events.try_recv(),
                        Ok(BlockImportEvent::Announcement(BlockValidation::ValidHeader { .. }))
                    ));
                    assert!(matches!(
                        events.try_recv(),
                        Ok(BlockImportEvent::Outcome(Outcome { result: Ok(_), .. }))
                    ));
                }
                // Engine VALID cannot publish a full block whose parent is not queryable.
                assert!(events.try_recv().is_err(), "{context}: unexpected relay or penalty");
            }
        }
    }

    fn early_block(ahead: u64) -> BlockMsg {
        let mut block = create_test_block();
        let header = &mut Arc::make_mut(&mut block.block).0.block.header;
        header.timestamp = future_payload::wall_time().as_secs() + ahead;
        sign_test_header(header);
        block.hash = header.hash_slow();
        block
    }

    #[tokio::test]
    async fn future_peer_block_leaves_the_last_active_slot_for_current_work() {
        let (mut service, mut engine, mut events) =
            relay_test_service(MockProvider::new(), test_snapshot());
        for _ in 1..MAX_PENDING_IMPORTS {
            service.pending_imports.push(Box::pin(futures::future::pending()));
        }
        let early = early_block(15);
        service.on_new_block(early.clone(), PeerId::random());
        assert_eq!(service.pending_imports.len(), MAX_PENDING_IMPORTS - 1);
        assert!(!service.queued_blocks.contains_key(&early.hash));

        let current = create_test_block();
        service.on_new_block(current.clone(), PeerId::random());
        let BeaconEngineMessage::NewPayload { payload, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("expected current payload");
        };
        assert_eq!(payload.block_hash_cached(), current.hash);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_peer_block_is_deduplicated_and_expires_even_when_imports_are_full() {
        let (mut service, mut engine, mut events) =
            relay_test_service(MockProvider::new(), test_snapshot());
        for _ in 0..MAX_PENDING_IMPORTS {
            service.pending_imports.push(Box::pin(futures::future::pending()));
        }
        let early = early_block(15);
        let pending = service.forkchoice_engine.future_payloads.clone();
        for _ in 0..2 {
            service.on_new_block(early.clone(), PeerId::random());
        }
        assert_eq!(service.deferred_imports.len(), 1);
        assert!(pending.contains(early.hash));
        assert!(futures::poll!(&mut service).is_pending());
        tokio::time::advance(future_payload::MAX_WAIT).await;
        assert!(futures::poll!(&mut service).is_pending());
        assert!(service.deferred_imports.is_empty());
        assert!(!pending.contains(early.hash));
        assert!(engine.try_recv().is_err());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn deferred_peer_block_resumes_through_normal_admission_without_reannouncement() {
        let (mut service, mut engine, _events) =
            relay_test_service(MockProvider::new(), test_snapshot());
        let block = create_test_block();
        let pending = service.forkchoice_engine.future_payloads.clone();
        // Hold a parent reservation so the test does not depend on the wall-clock boundary.
        let parent = pending
            .reserve_block(block.block.0.block.header.parent_hash, &BscBlock::default())
            .unwrap();
        service.on_new_block(early_block(15), PeerId::random());
        service.on_new_block(block.clone(), PeerId::random());
        assert!(service.pending_imports.is_empty());
        assert!(pending.contains(block.hash));
        assert!(futures::poll!(&mut service).is_pending());
        assert!(engine.try_recv().is_err());
        drop(parent);

        // The deferred timer must wake the service even with no new input.
        let request = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                _ = &mut service => panic!("import service stopped"),
                request = engine.recv() => request.unwrap(),
            }
        })
        .await
        .unwrap();
        let BeaconEngineMessage::NewPayload { payload, .. } = request else {
            panic!("expected resumed payload");
        };
        assert_eq!(payload.block_hash_cached(), block.hash);
        assert!(service.queued_blocks.contains_key(&block.hash));
        assert!(!pending.contains(block.hash));
        assert_eq!(service.deferred_imports.len(), 1);
        assert_eq!(service.pending_imports.len(), 1);
    }

    #[tokio::test]
    async fn far_future_peer_header_is_neither_submitted_nor_relayed() {
        let (mut service, mut engine, mut events) =
            relay_test_service(MockProvider::new(), test_snapshot());
        let block = early_block(60);
        let hash = block.hash;
        service.on_new_block(block, PeerId::random());
        assert!(service.deferred_imports.is_empty());
        assert!(service.pending_imports.is_empty());
        assert!(!service.forkchoice_engine.future_payloads.contains(hash));
        assert!(engine.try_recv().is_err());
        assert!(events.try_recv().is_err());
    }

    fn relay_test_service(
        provider: MockProvider,
        snapshots: TestSnapshots,
    ) -> (
        ImportService<MockProvider>,
        mpsc::UnboundedReceiver<BeaconEngineMessage<BscPayloadTypes>>,
        propagation::PropagationReceiver,
    ) {
        let (mut service, engine, events) = fetched_fixture(provider);
        service.relay_snapshots = Some(Arc::new(snapshots));
        (service, engine, events)
    }

    fn early_relay_fixture(
        source: PeerId,
    ) -> (
        ImportService<MockProvider>,
        mpsc::UnboundedReceiver<BeaconEngineMessage<BscPayloadTypes>>,
        propagation::PropagationReceiver,
        Arc<AnnouncedBlocks>,
        Header,
    ) {
        use crate::node::network::{
            block_import::publication::ReadyBlock, early_relay::EarlyRelay, EarlyRelayConfig,
        };
        let config = EarlyRelayConfig::new(
            evn::NetworkRole::Sentry,
            true,
            &[alloy_primitives::keccak256(source)],
            &[B256::repeat_byte(9)],
        )
        .unwrap()
        .unwrap();
        let mut cache = AnnouncedBlocks::default();
        cache.early = Some(Arc::new(EarlyRelay::new(config)));
        let cache = Arc::new(cache);
        let parent = Header {
            number: 100,
            timestamp: (startup_diagnostics::wall_ms() / 1000) as u64 - 12,
            ..propagation_test_parent()
        };
        let mut provider = MockProvider::new();
        provider.insert(parent.clone(), U256::from(100));
        let (mut service, engine, events) = fetched_fixture(provider);
        let anchor = parent.clone();
        service.publication = Some(Publication::new(cache.clone(), move |hash| {
            Ok((hash == anchor.hash_slow()).then(|| ReadyBlock {
                block: Arc::new(BscBlock { header: anchor.clone(), ..Default::default() }),
                td: U256::from(100),
            }))
        }));

        (service, engine, events, cache, parent)
    }

    #[tokio::test]
    async fn early_relay_trusted_duplicate_before_body_check() {
        check_trusted_duplicate(false).await;
    }

    #[tokio::test]
    async fn early_relay_trusted_duplicate_during_execution() {
        check_trusted_duplicate(true).await;
    }

    async fn check_trusted_duplicate(during_execution: bool) {
        use reth_network::eth_requests::EthBlockSource;

        let trusted = PeerId::random();
        let (mut service, mut engine, mut events, cache, parent) = early_relay_fixture(trusted);
        let block = propagation_test_child(&parent);
        service.on_new_block(block.clone(), PeerId::random());
        let mut pending = None;
        if during_execution {
            pending = Some(poll_until_engine_request(&mut service, &mut engine).await);
        }
        // An active import can also hold a retry reservation when Engine returns ACCEPTED.
        let _reservation = during_execution.then(|| {
            service
                .forkchoice_engine
                .future_payloads
                .reserve_block(block.hash, &block.block.0.block)
                .unwrap()
        });
        // A second ordinary peer, a fetched copy or a mismatched body cannot qualify.
        service.on_new_block(block.clone(), PeerId::random());
        service.on_new_block_inner(block.clone(), trusted, true);
        let mut wrong = block.clone();
        Arc::make_mut(&mut wrong.block).0.block.body.inner.ommers.push(parent);
        service.on_new_block(wrong, trusted);
        assert!(cache.block_by_hash(block.hash).is_none());
        assert!(service.queued_blocks[&block.hash].is_some(), "still waiting for trusted data");

        let mut duplicate = block.clone();
        let packet = &mut Arc::make_mut(&mut duplicate.block).0;
        packet.td = U128::MAX;
        packet.block.body.sidecars = Some(Vec::new());
        service.on_new_block(duplicate, trusted);
        assert!(service.queued_blocks[&block.hash].is_none(), "trusted copy consumed");
        service.on_new_block(block.clone(), trusted);
        if !during_execution {
            assert!(cache.block_by_hash(block.hash).is_none(), "body validation still pending");
            pending = Some(poll_until_engine_request(&mut service, &mut engine).await);
        }
        let Some(BeaconEngineMessage::NewPayload { tx, .. }) = pending else {
            panic!("expected one pending NewPayload");
        };
        assert_eq!(service.pending_imports.len(), 1);
        assert!(engine.try_recv().is_err());
        assert!(cache.block_by_hash(block.hash).is_some(), "trusted copy must enable early relay");
        assert!(cache.get(block.hash).is_none());
        assert!(events.try_recv().is_err());
        drop(tx);
        poll_until_imports_complete(&mut service).await;
        assert!(!service.queued_blocks.contains_key(&block.hash));
    }

    #[tokio::test]
    async fn early_relay_keeps_imports_pending_without_authorizing_normal_publication() {
        use reth_network::eth_requests::EthBlockSource;

        let source = PeerId::random();
        let (mut service, mut engine, mut events, cache, parent) = early_relay_fixture(source);
        // No parent snapshots and deliberately no NewPayload replies. Child 102 must
        // use 101 from the isolated network cache, not the provider or forkchoice.
        let mut pending = Vec::new();
        let mut parent = parent;
        for height in 101..=103 {
            let block = propagation_test_child(&parent);
            service.on_new_block(block.clone(), source);
            let request = poll_until_engine_request(&mut service, &mut engine).await;
            assert!(matches!(request, BeaconEngineMessage::NewPayload { .. }));
            pending.push(request);
            assert_eq!(cache.block_by_hash(block.hash).unwrap().header.number, height);
            assert!(cache.get(block.hash).is_none());
            assert!(events.try_recv().is_err());
            assert_eq!(service.forkchoice_engine.provider.best_block_number().unwrap(), 100);
            parent = block.block.0.block.header.clone();
        }
        assert_eq!(pending.len(), 3);
    }

    #[tokio::test]
    async fn authenticated_header_relays_without_waiting_for_execution() {
        let mut provider = MockProvider::new();
        provider.insert(test_parent(), U256::from(1));
        let (mut service, mut engine, mut events) = relay_test_service(provider, test_snapshot());
        service.on_new_block(create_test_block(), PeerId::random());
        assert!(events.try_recv().is_err());
        let task = tokio::spawn(async move { service.pending_imports.next().await });
        let message = tokio::time::timeout(std::time::Duration::from_secs(2), engine.recv())
            .await
            .unwrap()
            .unwrap();
        let BeaconEngineMessage::NewPayload { tx, .. } = message else {
            panic!("expected NewPayload");
        };
        // The engine has not replied yet, but the authenticated header is relayable.
        assert!(matches!(
            events.try_recv().unwrap(),
            BlockImportEvent::Announcement(BlockValidation::ValidHeader { .. })
        ));
        tx.send(Ok(PayloadStatus::new(
            PayloadStatusEnum::Invalid { validation_error: "execution rejection".into() },
            None,
        )))
        .unwrap();
        assert!(tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .and_then(|result| result.outcome)
            .is_none());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn rejects_new_payload_with_mismatched_announced_hash() {
        let mut fixture = TestFixture::new(EngineResponses::both_valid()).await;
        let mut block_msg = create_test_block();
        block_msg.hash = B256::random();

        fixture
            .assert_block_import_with_block(block_msg, |outcome| {
                matches!(
                    outcome,
                    BlockImportEvent::Outcome(BlockImportOutcome {
                        peer: _,
                        result: Err(BlockImportError::Other(_))
                    })
                )
            })
            .await;
    }

    #[tokio::test]
    async fn deduplicates_blocks() {
        let mut fixture = TestFixture::new(EngineResponses::both_valid()).await;

        // Send the same block twice from different peers
        let block_msg = create_test_block();
        let peer1 = PeerId::random();
        let peer2 = PeerId::random();

        // First block should be processed
        fixture.handle.send_block(block_msg.clone(), peer1).unwrap();

        // Wait for the first block to be processed
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        // Wait for the first block to be processed
        loop {
            match fixture.handle.poll_outcome(&mut cx) {
                Poll::Ready(Some(event)) => {
                    if matches!(event, BlockImportEvent::Outcome(_)) {
                        break;
                    }
                }
                Poll::Ready(None) => break,
                Poll::Pending => tokio::task::yield_now().await,
            }
        }

        // Second block with same hash should be deduplicated
        fixture.handle.send_block(block_msg, peer2).unwrap();

        // Wait a bit and check that no additional outcomes are generated
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Should not have any additional outcomes
        match fixture.handle.poll_outcome(&mut cx) {
            Poll::Ready(Some(_)) => {
                panic!("Duplicate block should not generate additional outcomes")
            }
            Poll::Ready(None) | Poll::Pending => {
                // This is expected - no additional outcomes
            }
        }
    }

    /// Build a minimal sealed BidBlock (no txs) at the given height for the BidBlock import path.

    #[tokio::test]
    async fn winning_bid_preserves_bal_through_local_channel_broadcast_and_engine() {
        use crate::node::miner::{
            bid_block::prepared_amsterdam_bid, payload::send_bid_block_after_delay,
        };

        let (spec, bid, sealed) = prepared_amsterdam_bid();
        let expected = bid.block_access_list.clone().unwrap();
        let hash = sealed.hash();
        assert_eq!(
            sealed.header().block_access_list_hash,
            Some(alloy_primitives::keccak256(&expected))
        );

        let (mut service, mut engine, mut events) =
            fetched_fixture_with_spec(MockProvider::new(), spec.clone());
        let (tx, rx) = mpsc::channel(1);
        service.from_local = rx;
        let incoming = IncomingLocalBlock::bid(sealed, &bid);
        send_bid_block_after_delay(
            tx.reserve_owned().await.unwrap(),
            incoming,
            std::time::Duration::ZERO,
        )
        .await;

        // Hold the engine response open while checking the outgoing full packet.
        let request = poll_until_engine_request(&mut service, &mut engine).await;
        let BeaconEngineMessage::NewPayload { payload, .. } = &request else {
            panic!("no engine payload")
        };
        let BlockImportEvent::Announcement(BlockValidation::ValidHeader { block }) =
            events.try_recv().unwrap()
        else {
            panic!("missing full block")
        };
        assert_eq!(block.hash, hash);
        assert!(block.block.can_broadcast_full());
        let decoded =
            alloy_rlp::decode_exact::<BscNewBlock>(alloy_rlp::encode(block.block.as_ref()))
                .unwrap();
        assert_eq!(decoded.1.as_ref(), Some(&expected));
        validate_bal_attachment(spec.as_ref(), &decoded.0.block, &expected).unwrap();
        assert_eq!(payload.block_access_list.as_ref(), Some(&expected));
        assert_eq!(payload.block.header.hash_slow(), hash);
    }

    fn create_bid_sealed_block(number: u64) -> SealedBlock<BscBlock> {
        use reth_primitives_traits::Block as _;
        let block = BscBlock {
            header: Header { number, ..Default::default() },
            body: BscBlockBody {
                inner: BlockBody {
                    transactions: Vec::new(),
                    ommers: Vec::new(),
                    withdrawals: None,
                },
                sidecars: None,
            },
        };
        let hash = block.header.hash_slow();
        block.seal_unchecked(hash)
    }

    #[tokio::test(start_paused = true)]
    async fn bid_block_verdict_controls_revoke_and_forkchoice() {
        for (valid, local_fault, accepted_first, builder, block_number) in [
            (false, false, false, 0x7e, 900_102),
            (false, true, false, 0x7d, 900_103),
            (true, false, false, 0x7b, 900_104),
            (true, false, true, 0x7a, 900_105),
        ] {
            let sealed = create_bid_sealed_block(block_number);
            let sealed_hash = sealed.hash();
            let bid_hash = B256::repeat_byte(0xb1);
            let parent_hash = sealed.header().parent_hash;
            let mut provider = MockProvider::new();
            provider.insert(sealed.header().clone(), U256::from(1));
            provider.insert_receipts(sealed_hash, Vec::new());
            let (observed_tx, mut new_payload_observed) = mpsc::unbounded_channel();
            let mut responses = if valid {
                EngineResponses::both_valid()
            } else {
                EngineResponses::invalid_new_payload()
            };
            responses.new_payload_local_fault = local_fault;
            responses.accepted_first = accepted_first;
            responses.new_payload_observed = Some(observed_tx);
            let mut fixture = TestFixture::new_with_provider(responses, provider).await;
            let builder = Address::repeat_byte(builder);
            let pm = crate::shared::get_bid_block_permission_manager();
            assert!(pm.is_allowed(builder), "builder should start allowed");

            // The miner claims the slot before handing the signed block to this service.
            assert!(crate::shared::check_and_record_mined_block(block_number, parent_hash));
            fixture
                .bid_tx
                .send(IncomingLocalBlock::Bid(Box::new(IncomingBidBlock {
                    sealed,
                    builder,
                    bid_hash,
                    gas_fee: U256::ZERO,
                    system_tx_start: 0,
                    block_access_list: None,
                })))
                .await
                .unwrap();

            tokio::time::timeout(tokio::time::Duration::from_secs(2), async {
                loop {
                    let event = futures::future::poll_fn(|cx| fixture.handle.poll_outcome(cx))
                        .await
                        .expect("import service closed before broadcast");
                    if matches!(
                        event,
                        BlockImportEvent::Announcement(BlockValidation::ValidBlock { .. })
                    ) {
                        break;
                    }
                }
            })
            .await
            .expect("BidBlock was not broadcast");
            tokio::time::timeout(tokio::time::Duration::from_secs(2), new_payload_observed.recv())
                .await
                .expect("engine.new_payload was never called")
                .expect("engine mock closed without observing new_payload");
            if accepted_first {
                assert!(pm.is_allowed(builder), "ACCEPTED must not revoke a builder");
                assert!(fixture.forkchoice_updates.try_recv().is_err());
                tokio::time::timeout(
                    tokio::time::Duration::from_secs(2),
                    new_payload_observed.recv(),
                )
                .await
                .expect("BidBlock was not retried")
                .unwrap();
            }
            // The paused clock advances after ready verification work has run.
            tokio::time::sleep(tokio::time::Duration::from_millis(1)).await;

            assert_eq!(pm.is_allowed(builder), valid || local_fault);
            assert_eq!(fixture.forkchoice_updates.try_recv().is_ok(), valid);
            if !valid && !local_fault {
                let revoked = pm.get_status(builder).block_hash;
                assert_eq!(revoked, sealed_hash);
                assert_ne!(revoked, bid_hash);
            }
            assert!(
                !crate::shared::check_and_record_mined_block(block_number, parent_hash),
                "a broadcast block must retain its double-sign reservation"
            );
        }
    }

    #[tokio::test]
    async fn bid_block_engine_err_leaves_double_sign_slot_claimed() {
        // An engine failure proves no builder fault, but cannot undo an already-broadcast
        // signature.
        let (responses, mut new_payload_observed) = EngineResponses::unavailable_new_payload();
        let mut fixture = TestFixture::new(responses).await;

        // High, test-local block number: `RECENT_MINED_BLOCKS` is process-global.
        let block_number = 900_101_u64;
        let sealed = create_bid_sealed_block(block_number);
        let parent_hash = sealed.header().parent_hash;

        let builder = Address::repeat_byte(0x7c);
        let bid_hash = B256::repeat_byte(0xb2);
        let pm = crate::shared::get_bid_block_permission_manager();
        assert!(pm.is_allowed(builder), "builder should start allowed");

        // Stand in for the miner, which claims the slot before handing the block to this service
        // (`pick_best_payload_and_finalize` → `check_and_record_mined_block`).
        assert!(
            crate::shared::check_and_record_mined_block(block_number, parent_hash),
            "slot must start unclaimed"
        );

        fixture
            .bid_tx
            .send(IncomingLocalBlock::Bid(Box::new(IncomingBidBlock {
                sealed,
                builder,
                bid_hash,
                gas_fee: U256::ZERO,
                system_tx_start: 0,
                block_access_list: None,
            })))
            .await
            .unwrap();

        // 1. Broadcast still happens, before (and despite) the failed verification.
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut saw_broadcast = false;
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
        while !saw_broadcast && tokio::time::Instant::now() < deadline {
            match fixture.handle.poll_outcome(&mut cx) {
                Poll::Ready(Some(event)) => {
                    if matches!(
                        event,
                        BlockImportEvent::Announcement(BlockValidation::ValidBlock { .. })
                    ) {
                        saw_broadcast = true;
                    }
                }
                Poll::Ready(None) => break,
                Poll::Pending => tokio::task::yield_now().await,
            }
        }
        assert!(saw_broadcast, "BidBlock must be broadcast before verification");

        // 2. Wait for positive proof the engine call was made and failed, rather than assuming it
        //    from a bare timeout — otherwise the negative assertions below could pass vacuously.
        tokio::time::timeout(tokio::time::Duration::from_secs(2), new_payload_observed.recv())
            .await
            .expect("engine.new_payload was never called")
            .expect("engine mock closed without observing new_payload");
        // The responder was already dropped when the observation fired, so the handle's `Err` is
        // determined; yield briefly to let the spawned verify task reach its `Err` arm.
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // 3. The slot is still claimed: a second call for the same pair is refused.
        assert!(
            !crate::shared::check_and_record_mined_block(block_number, parent_hash),
            "double-sign slot must remain claimed after an engine error — the block was already \
             broadcast, so releasing it would permit a second signature at this height"
        );

        // 4. The builder keeps its permission: `Err` is not provable dishonesty.
        assert!(pm.is_allowed(builder), "an engine-side error must not revoke the builder");
    }

    #[tokio::test]
    async fn bid_block_low_average_gas_price_revokes() {
        // Post-import average-gas-price floor check (go-bsc `validateBidBlockAverageGasPrice`):
        // a Valid BidBlock whose deposit-derived gas_fee implies an average price below the
        // validator's floor must still get canonicalized (it already passed InsertChain-equivalent
        // verification) but must revoke the builder's *future* SendBidBlock permission.
        let sealed = create_bid_sealed_block(1);
        let block_hash = sealed.hash();

        let mut provider = MockProvider::new();
        // gas_fee = 0 over 21_000 non-system gas => avg = 0, below any positive floor (including
        // the compiled-in DEFAULT_MIN_GAS_TIP the test process falls back to).
        provider.insert_receipts(
            block_hash,
            vec![Receipt {
                tx_type: alloy_consensus::TxType::Legacy,
                success: true,
                cumulative_gas_used: 21_000,
                logs: Vec::new(),
            }],
        );

        let mut fixture =
            TestFixture::new_with_provider(EngineResponses::both_valid(), provider).await;

        let builder = Address::repeat_byte(0x7f);
        let bid_hash = B256::repeat_byte(0xb2);
        let pm = crate::shared::get_bid_block_permission_manager();
        assert!(pm.is_allowed(builder), "builder should start allowed");

        // system_tx_start = 1: the single receipt above is the entire non-system-tx region.
        fixture
            .bid_tx
            .send(IncomingLocalBlock::Bid(Box::new(IncomingBidBlock {
                sealed,
                builder,
                bid_hash,
                gas_fee: U256::ZERO,
                system_tx_start: 1,
                block_access_list: None,
            })))
            .await
            .unwrap();

        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
        while pm.is_allowed(builder) && tokio::time::Instant::now() < deadline {
            let _ = fixture.handle.poll_outcome(&mut cx);
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        }
        assert!(!pm.is_allowed(builder), "builder must be revoked for a too-low average gas price");
        let revoked = pm.get_status(builder).block_hash;
        assert_eq!(revoked, block_hash);
        assert_ne!(revoked, bid_hash);
    }

    #[tokio::test]
    async fn bid_block_sufficient_average_gas_price_does_not_revoke() {
        // Regression guard for the check above: a BidBlock whose average gas price clears the
        // floor must not be revoked, even though it goes through the exact same code path.
        let sealed = create_bid_sealed_block(1);
        let block_hash = sealed.hash();

        let mut provider = MockProvider::new();
        provider.insert_receipts(
            block_hash,
            vec![Receipt {
                tx_type: alloy_consensus::TxType::Legacy,
                success: true,
                cumulative_gas_used: 21_000,
                logs: Vec::new(),
            }],
        );

        let mut fixture =
            TestFixture::new_with_provider(EngineResponses::both_valid(), provider).await;

        let builder = Address::repeat_byte(0x80);
        let bid_hash = B256::repeat_byte(0xb3);
        let pm = crate::shared::get_bid_block_permission_manager();
        assert!(pm.is_allowed(builder), "builder should start allowed");

        // gas_fee well above 21_000 * DEFAULT_MIN_GAS_TIP (21_000 * 50_000_000) clears the floor
        // with room to spare regardless of whatever the test process's ambient config resolves to.
        let gas_fee = U256::from(21_000u64) * U256::from(1_000_000_000_000u64);
        fixture
            .bid_tx
            .send(IncomingLocalBlock::Bid(Box::new(IncomingBidBlock {
                sealed,
                builder,
                bid_hash,
                gas_fee,
                system_tx_start: 1,
                block_access_list: None,
            })))
            .await
            .unwrap();

        // There's no state change to poll for in the non-revoked case; give the spawned
        // verify-then-check task ample time to run, then assert nothing happened.
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            let _ = fixture.handle.poll_outcome(&mut cx);
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        }
        assert!(
            pm.is_allowed(builder),
            "builder must not be revoked for a sufficient average gas price"
        );
    }

    #[derive(Clone)]
    struct MockProvider {
        headers_by_number: HashMap<BlockNumber, Header>,
        concurrent_headers: Arc<RwLock<HashMap<BlockHash, Header>>>,
        concurrent_canonical: Arc<RwLock<HashMap<BlockNumber, BlockHash>>>,
        headers_by_hash: HashMap<BlockHash, Header>,
        td_by_hash: HashMap<BlockHash, U256>,
        /// Executed metadata can be available to the engine before public header serving.
        engine_tds: HashMap<BlockHash, U256>,
        engine_headers: Arc<parking_lot::RwLock<HashMap<BlockHash, Header>>>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        /// Configurable receipts for the post-import average-gas-price check
        /// (`validate_bid_block_average_gas_price`); empty unless a test opts in via
        /// [`MockProvider::insert_receipts`].
        receipts_by_hash: HashMap<BlockHash, Vec<Receipt>>,
    }

    impl MockProvider {
        fn new() -> Self {
            let headers_by_number = HashMap::new();
            let headers_by_hash = HashMap::new();
            let td_by_hash = HashMap::new();
            Self {
                headers_by_number,
                concurrent_headers: Default::default(),
                concurrent_canonical: Default::default(),
                headers_by_hash,
                td_by_hash,
                engine_tds: Default::default(),
                engine_headers: Default::default(),
                head_number: 0,
                head_hash: BlockHash::ZERO,
                receipts_by_hash: HashMap::new(),
            }
        }

        fn insert(&mut self, header: Header, td: U256) {
            self.headers_by_number.insert(header.number, header.clone());
            self.headers_by_hash.insert(header.hash_slow(), header.clone());
            self.td_by_hash.insert(header.hash_slow(), td);
            // Keep chain_info consistent with headers_by_number, including genesis and ties.
            if header.number >= self.head_number {
                self.head_number = header.number;
                self.head_hash = header.hash_slow();
            }
        }

        /// Simulates the engine's exact-hash view, including accepted side-branch headers.
        fn engine_td(&self, hash: B256) -> Option<U256> {
            let mut cursor = hash;
            let mut suffix = U256::ZERO;
            for _ in 0..8192 {
                if let Some(td) = self.engine_tds.get(&cursor) {
                    return td.checked_add(suffix);
                }
                let header = self
                    .engine_headers
                    .read()
                    .get(&cursor)
                    .cloned()
                    .or_else(|| self.header(cursor).unwrap())?;
                if self.block_hash(header.number).unwrap() == Some(cursor) {
                    if let Some(td) = self.td_by_hash.get(&cursor) {
                        return td.checked_add(suffix);
                    }
                }
                suffix = suffix.checked_add(header.difficulty)?;
                if header.number == 0 {
                    return Some(suffix);
                }
                cursor = header.parent_hash;
            }
            None
        }

        fn insert_receipts(&mut self, block_hash: BlockHash, receipts: Vec<Receipt>) {
            self.receipts_by_hash.insert(block_hash, receipts);
        }
    }

    impl ReceiptProvider for MockProvider {
        type Receipt = Receipt;

        fn receipt(&self, _id: u64) -> Result<Option<Self::Receipt>, ProviderError> {
            Ok(None)
        }

        fn receipt_by_hash(&self, _hash: B256) -> Result<Option<Self::Receipt>, ProviderError> {
            Ok(None)
        }

        fn receipts_by_block(
            &self,
            block: alloy_eips::BlockHashOrNumber,
        ) -> Result<Option<Vec<Self::Receipt>>, ProviderError> {
            let hash = match block {
                alloy_eips::BlockHashOrNumber::Hash(hash) => hash,
                alloy_eips::BlockHashOrNumber::Number(number) => {
                    match self.headers_by_number.get(&number) {
                        Some(header) => header.hash_slow(),
                        None => return Ok(None),
                    }
                }
            };
            Ok(self.receipts_by_hash.get(&hash).cloned())
        }

        fn receipts_by_tx_range(
            &self,
            _range: impl core::ops::RangeBounds<u64>,
        ) -> Result<Vec<Self::Receipt>, ProviderError> {
            Ok(vec![])
        }

        fn receipts_by_block_range(
            &self,
            _block_range: core::ops::RangeInclusive<BlockNumber>,
        ) -> Result<Vec<Vec<Self::Receipt>>, ProviderError> {
            Ok(vec![])
        }
    }

    impl BlockHashReader for MockProvider {
        fn block_hash(&self, number: BlockNumber) -> Result<Option<B256>, ProviderError> {
            Ok(self
                .concurrent_canonical
                .read()
                .get(&number)
                .copied()
                .or_else(|| self.headers_by_number.get(&number).map(|h| h.hash_slow())))
        }

        fn canonical_hashes_range(
            &self,
            _start: BlockNumber,
            _end: BlockNumber,
        ) -> Result<Vec<B256>, ProviderError> {
            Ok(vec![])
        }
    }

    impl BlockNumReader for MockProvider {
        fn chain_info(&self) -> Result<ChainInfo, ProviderError> {
            Ok(ChainInfo { best_hash: self.head_hash, best_number: self.head_number })
        }

        fn best_block_number(&self) -> Result<BlockNumber, ProviderError> {
            Ok(self.head_number)
        }

        fn last_block_number(&self) -> Result<BlockNumber, ProviderError> {
            Ok(self.head_number)
        }

        fn block_number(&self, hash: B256) -> Result<Option<BlockNumber>, ProviderError> {
            Ok(self.headers_by_hash.get(&hash).map(|h| h.number))
        }
    }

    impl HeaderProvider for MockProvider {
        type Header = Header;

        fn header(&self, block_hash: B256) -> Result<Option<Self::Header>, ProviderError> {
            Ok(self
                .concurrent_headers
                .read()
                .get(&block_hash)
                .cloned()
                .or_else(|| self.headers_by_hash.get(&block_hash).cloned()))
        }

        fn header_by_number(&self, num: u64) -> Result<Option<Self::Header>, ProviderError> {
            Ok(self.headers_by_number.get(&num).cloned())
        }

        fn header_td(&self, hash: &B256) -> Result<Option<U256>, ProviderError> {
            Ok(self.td_by_hash.get(hash).copied())
        }

        fn header_td_by_number(&self, number: BlockNumber) -> Result<Option<U256>, ProviderError> {
            if let Some(h) = self.headers_by_number.get(&number) {
                Ok(self.td_by_hash.get(&h.hash_slow()).cloned())
            } else {
                Ok(None)
            }
        }

        fn headers_range(
            &self,
            range: impl core::ops::RangeBounds<BlockNumber>,
        ) -> Result<Vec<Self::Header>, ProviderError> {
            use std::ops::Bound::*;
            let start = match range.start_bound() {
                Included(&s) => s,
                Excluded(&s) => s + 1,
                Unbounded => 0,
            };
            let end = match range.end_bound() {
                Included(&e) => e,
                Excluded(&e) => e - 1,
                Unbounded => self.head_number,
            };
            let mut out = Vec::new();
            for n in start..=end {
                if let Some(h) = self.headers_by_number.get(&n) {
                    out.push(h.clone());
                }
            }
            Ok(out)
        }

        fn sealed_header(
            &self,
            number: BlockNumber,
        ) -> Result<Option<SealedHeader<Self::Header>>, ProviderError> {
            Ok(self.headers_by_number.get(&number).cloned().map(SealedHeader::seal_slow))
        }

        fn sealed_headers_while(
            &self,
            range: impl core::ops::RangeBounds<BlockNumber>,
            mut predicate: impl FnMut(&SealedHeader<Self::Header>) -> bool,
        ) -> Result<Vec<SealedHeader<Self::Header>>, ProviderError> {
            let hs = self.headers_range(range)?;
            let mut out = Vec::new();
            for h in hs {
                let sh = SealedHeader::seal_slow(h);
                if !predicate(&sh) {
                    break;
                }
                out.push(sh);
            }
            Ok(out)
        }
    }
    /// Response configuration for engine messages
    struct EngineResponses {
        new_payload: PayloadStatusEnum,
        accepted_first: bool,
        new_payload_local_fault: bool,
        fcu: PayloadStatusEnum,
        /// Drop the responder so `new_payload` returns `EngineUnavailable`.
        new_payload_unavailable: bool,
        /// Signals that the mock has replied to or dropped a `NewPayload` request.
        new_payload_observed: Option<mpsc::UnboundedSender<()>>,
    }

    impl EngineResponses {
        fn both_valid() -> Self {
            Self {
                new_payload: PayloadStatusEnum::Valid,
                accepted_first: false,
                new_payload_local_fault: false,
                fcu: PayloadStatusEnum::Valid,
                new_payload_unavailable: false,
                new_payload_observed: None,
            }
        }

        fn invalid_new_payload() -> Self {
            Self {
                new_payload: PayloadStatusEnum::Invalid { validation_error: "test error".into() },
                ..Self::both_valid()
            }
        }

        fn invalid_fcu() -> Self {
            Self {
                fcu: PayloadStatusEnum::Invalid { validation_error: "fcu error".into() },
                ..Self::both_valid()
            }
        }

        fn unavailable_new_payload() -> (Self, mpsc::UnboundedReceiver<()>) {
            let (observed_tx, observed_rx) = mpsc::unbounded_channel();
            (
                Self {
                    new_payload_unavailable: true,
                    new_payload_observed: Some(observed_tx),
                    ..Self::both_valid()
                },
                observed_rx,
            )
        }
    }

    /// Test fixture for block import tests
    struct TestFixture {
        handle: ImportHandle,
        forkchoice_updates: mpsc::UnboundedReceiver<ForkchoiceState>,
        /// Sender feeding the bounded local ingress with selected BidBlocks.
        bid_tx: mpsc::Sender<IncomingLocalBlock>,
    }

    impl TestFixture {
        /// Create a new test fixture with the given engine responses
        async fn new(responses: EngineResponses) -> Self {
            Self::new_with_provider(responses, MockProvider::new()).await
        }

        /// Create a new test fixture with the given engine responses and a pre-configured
        /// provider (e.g. with receipts installed via [`MockProvider::insert_receipts`] for the
        /// post-import average-gas-price check).
        async fn new_with_provider(responses: EngineResponses, mut provider: MockProvider) -> Self {
            provider.insert(test_parent(), U256::from(1));
            // Use mainnet rules, including pre-relay header validation.
            let chain_spec = Arc::new(crate::chainspec::BscChainSpec::from(
                crate::chainspec::bsc::bsc_mainnet(),
            ));

            let (to_engine, from_engine) = mpsc::unbounded_channel();
            let engine_handle = ConsensusEngineHandle::new(to_engine);

            let forkchoice_updates =
                handle_engine_msg(from_engine, responses, provider.clone()).await;

            let (to_import, from_network) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
            let (to_import_bid, from_local) = mpsc::channel(propagation::LOCAL_BLOCK_CAPACITY);
            let (to_hashes, from_hashes) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
            let (to_network, import_outcome) = propagation::channel();

            let handle = ImportHandle::new(to_import, to_hashes, import_outcome);

            let mut service = ImportService::new(
                provider,
                chain_spec,
                engine_handle,
                from_network,
                from_local,
                from_hashes,
                to_network,
            );
            service.relay_snapshots = Some(Arc::new(test_snapshot()));
            tokio::spawn(Box::pin(async move {
                service.await.unwrap();
            }));

            Self { handle, bid_tx: to_import_bid, forkchoice_updates }
        }

        /// Run a block import test with the given event assertion
        async fn assert_block_import<F>(&mut self, assert_fn: F)
        where
            F: Fn(&BlockImportEvent<BscNewBlock>) -> bool,
        {
            let block_msg = create_test_block();
            self.assert_block_import_with_block(block_msg, assert_fn).await;
        }

        async fn assert_block_import_with_block<F>(
            &mut self,
            block_msg: NewBlockMessage<BscNewBlock>,
            assert_fn: F,
        ) where
            F: Fn(&BlockImportEvent<BscNewBlock>) -> bool,
        {
            self.handle.send_block(block_msg, PeerId::random()).unwrap();

            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);
            let mut outcomes = Vec::new();

            // Wait for the first block to be processed
            let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(1);
            loop {
                match self.handle.poll_outcome(&mut cx) {
                    Poll::Ready(Some(event)) => {
                        outcomes.push(event);
                        if outcomes.iter().any(&assert_fn) {
                            break;
                        }
                    }
                    Poll::Ready(None) => break,
                    Poll::Pending => {
                        if tokio::time::Instant::now() >= deadline {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                }
            }

            // Assert that at least one outcome matches our criteria
            assert!(
                outcomes.iter().any(assert_fn),
                "No outcome matched the expected criteria. Outcomes: {outcomes:?}"
            );
        }
    }

    /// The test validator's signing key, generated once per test process so the block signer,
    /// the header seal and the snapshot's validator agree.
    fn test_signer_key() -> secp256k1::SecretKey {
        static KEY: std::sync::LazyLock<secp256k1::SecretKey> = std::sync::LazyLock::new(|| loop {
            if let Ok(key) = secp256k1::SecretKey::from_byte_array(&rand::random()) {
                break key;
            }
        });
        *KEY
    }

    /// Creates a test block message
    fn create_test_block() -> NewBlockMessage<BscNewBlock> {
        let secret = test_signer_key();
        let public = secp256k1::PublicKey::from_secret_key(&secp256k1::Secp256k1::new(), &secret);
        let address = alloy_primitives::Address::from_slice(
            &alloy_primitives::keccak256(&public.serialize_uncompressed()[1..])[12..],
        );
        let mut header = Header {
            parent_hash: test_parent().hash_slow(),
            number: 1,
            timestamp: 4,
            gas_limit: 30_000_000,
            beneficiary: address,
            difficulty: crate::consensus::parlia::DIFF_INTURN,
            extra_data: vec![0; 97].into(),
            ..Default::default()
        };
        sign_test_header(&mut header);
        let block = BscBlock {
            header,
            body: BscBlockBody {
                inner: BlockBody {
                    transactions: Vec::new(),
                    ommers: Vec::new(),
                    withdrawals: None,
                },
                sidecars: None,
            },
        };
        let new_block = BscNewBlock(NewBlock { block, td: U128::from(1) }, None);
        let hash = new_block.0.block.header.hash_slow();
        NewBlockMessage { hash, block: Arc::new(new_block) }
    }

    fn sign_test_header(header: &mut Header) {
        let secret = test_signer_key();
        let signature =
            crate::node::miner::signer::MinerSigner::new(secret).seal_header(header, 56).unwrap();
        let mut extra = header.extra_data.to_vec();
        extra[32..].copy_from_slice(&signature);
        header.extra_data = extra.into();
    }

    fn test_parent() -> Header {
        Header { timestamp: 1, gas_limit: 30_000_000, ..Default::default() }
    }

    struct TestSnapshots(crate::consensus::parlia::Snapshot);

    impl crate::consensus::parlia::SnapshotProvider for TestSnapshots {
        fn snapshot_by_hash(&self, hash: &B256) -> Option<crate::consensus::parlia::Snapshot> {
            (*hash == self.0.block_hash).then(|| self.0.clone())
        }

        fn insert(&self, _: crate::consensus::parlia::Snapshot) {}
    }

    fn test_snapshot() -> TestSnapshots {
        TestSnapshots(crate::consensus::parlia::Snapshot::new(
            vec![create_test_block().block.0.block.header.beneficiary],
            0,
            test_parent().hash_slow(),
            200,
            None,
        ))
    }

    /// Helper function to handle engine messages with specified payload statuses
    async fn handle_engine_msg(
        mut from_engine: mpsc::UnboundedReceiver<BeaconEngineMessage<BscPayloadTypes>>,
        responses: EngineResponses,
        provider: MockProvider,
    ) -> mpsc::UnboundedReceiver<ForkchoiceState> {
        let (fcu_tx, fcu_rx) = mpsc::unbounded_channel();
        tokio::spawn(Box::pin(async move {
            let mut accepted_first = responses.accepted_first;
            while let Some(message) = from_engine.recv().await {
                match message {
                    BeaconEngineMessage::QueryTd { hash, tx, .. } => {
                        let _ = tx.send(Ok(provider.engine_td(hash)));
                    }
                    BeaconEngineMessage::NewPayload { payload, tx, .. } => {
                        if responses.new_payload == PayloadStatusEnum::Valid {
                            provider
                                .engine_headers
                                .write()
                                .insert(payload.block_hash_cached(), payload.block.header.clone());
                        }
                        if responses.new_payload_local_fault {
                            let local_fault = payload.local_fault.as_ref().expect("request marker");
                            assert!(!local_fault.load(Ordering::Acquire));
                            local_fault.store(true, Ordering::Release);
                        }
                        if responses.new_payload_unavailable {
                            drop(tx);
                        } else if std::mem::take(&mut accepted_first) {
                            tx.send(Ok(PayloadStatus::from_status(PayloadStatusEnum::Accepted)))
                                .unwrap();
                        } else {
                            tx.send(Ok(PayloadStatus::new(responses.new_payload.clone(), None)))
                                .unwrap();
                        }
                        if let Some(observed) = &responses.new_payload_observed {
                            let _ = observed.send(());
                        }
                    }
                    BeaconEngineMessage::ForkchoiceUpdated {
                        state, payload_attrs: _, tx, ..
                    } => {
                        let _ = fcu_tx.send(state);
                        tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
                            responses.fcu.clone(),
                            None,
                        ))))
                        .unwrap();
                    }
                    _ => {}
                }
            }
        }));
        fcu_rx
    }

    /// Spawn an `ImportService` with `MockProvider::best_block_number = local_tip`
    /// and an engine handler that forwards every observed `ForkchoiceState`
    /// into the returned channel, and every `NewPayload` into the other.
    /// Replies Valid to both kinds of message so the service doesn't block.
    async fn spawn_service_with_tip(
        local_tip: u64,
    ) -> (ImportHandle, mpsc::UnboundedReceiver<ForkchoiceState>, mpsc::UnboundedReceiver<()>) {
        let mut provider = MockProvider::new();
        let header = Header { number: local_tip, ..Default::default() };
        provider.insert(header, U256::from(1));
        // The engine fixture has no ancestry for the announced remote branches.
        let chain_spec =
            Arc::new(crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet()));

        let (to_engine, mut from_engine) = mpsc::unbounded_channel();
        let engine_handle = ConsensusEngineHandle::new(to_engine);

        let (fcu_tx, fcu_rx) = mpsc::unbounded_channel();
        let (np_tx, np_rx) = mpsc::unbounded_channel();
        let engine_provider = provider.clone();
        tokio::spawn(async move {
            while let Some(message) = from_engine.recv().await {
                match message {
                    BeaconEngineMessage::QueryTd { hash, tx, .. } => {
                        let _ = tx.send(Ok(engine_provider.engine_td(hash)));
                    }
                    BeaconEngineMessage::NewPayload { payload: _, tx, .. } => {
                        let _ = np_tx.send(());
                        let _ = tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None)));
                    }
                    BeaconEngineMessage::ForkchoiceUpdated {
                        state, payload_attrs: _, tx, ..
                    } => {
                        let _ = fcu_tx.send(state);
                        let _ = tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
                            PayloadStatusEnum::Valid,
                            None,
                        ))));
                    }
                    _ => {}
                }
            }
        });

        let (to_import, from_network) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (_to_local, from_local) = mpsc::channel(propagation::LOCAL_BLOCK_CAPACITY);
        let (to_hashes, from_hashes) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (to_network, import_outcome) = propagation::channel();
        let handle = ImportHandle::new(to_import, to_hashes, import_outcome);

        let service = ImportService::new(
            provider,
            chain_spec,
            engine_handle,
            from_network,
            from_local,
            from_hashes,
            to_network,
        );
        tokio::spawn(Box::pin(async move {
            service.await.unwrap();
        }));

        (handle, fcu_rx, np_rx)
    }

    /// Try to receive a FCU from the observation channel within `timeout`.
    async fn recv_fcu_within(
        fcu_rx: &mut mpsc::UnboundedReceiver<ForkchoiceState>,
        timeout: tokio::time::Duration,
    ) -> Option<ForkchoiceState> {
        tokio::time::timeout(timeout, fcu_rx.recv()).await.ok().flatten()
    }

    async fn assert_forged_announcement_is_retryable(known: bool) {
        let (mut service, _events, mut engine) = direct_service();
        service
            .forkchoice_engine
            .provider
            .insert(Header { number: 100, ..Default::default() }, U256::from(100));
        let losing = Header { number: 4, extra_data: vec![1; 97].into(), ..Default::default() };
        let hash = losing.hash_slow();
        if known {
            service.forkchoice_engine.provider.insert(losing, U256::from(4));
        }
        let hashes = NewBlockHashes(vec![BlockHashNumber { hash, number: u64::MAX }]);
        for _ in 0..2 {
            service.on_new_block_hashes(hashes.clone(), PeerId::random());
            tokio::task::yield_now().await;
            assert!(engine.try_recv().is_err(), "announcement sent raw FCU");
            assert!(
                !service.processed_blocks.contains(&hash),
                "unverified announcement marked processed"
            );
            assert!(!service.recovering_heads.lock().contains(&hash));
        }
    }

    /// The engine explicitly returns missing TD for unavailable incoming ancestry.
    async fn spawn_service_with_td_unknown(
        local_tip: u64,
    ) -> (ImportHandle, mpsc::UnboundedReceiver<ForkchoiceState>, mpsc::UnboundedReceiver<()>) {
        let mut provider = MockProvider::new();
        let header = Header { number: local_tip, ..Default::default() };
        provider.insert(header, U256::from(1));
        let chain_spec =
            Arc::new(crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet()));

        let (to_engine, mut from_engine) = mpsc::unbounded_channel();
        let engine_handle = ConsensusEngineHandle::new(to_engine);

        let (fcu_tx, fcu_rx) = mpsc::unbounded_channel();
        let (np_tx, np_rx) = mpsc::unbounded_channel();
        let engine_provider = provider.clone();
        tokio::spawn(async move {
            while let Some(message) = from_engine.recv().await {
                match message {
                    BeaconEngineMessage::QueryTd { hash, tx, .. } => {
                        let _ = tx.send(Ok(engine_provider.engine_td(hash)));
                    }
                    BeaconEngineMessage::NewPayload { payload: _, tx, .. } => {
                        let _ = np_tx.send(());
                        let _ = tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None)));
                    }
                    BeaconEngineMessage::ForkchoiceUpdated {
                        state, payload_attrs: _, tx, ..
                    } => {
                        let _ = fcu_tx.send(state);
                        let _ = tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
                            PayloadStatusEnum::Valid,
                            None,
                        ))));
                    }
                    _ => {}
                }
            }
        });

        let (to_import, from_network) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (_to_local, from_local) =
            mpsc::channel(super::super::propagation::LOCAL_BLOCK_CAPACITY);
        let (to_hashes, from_hashes) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (to_network, import_outcome) = super::super::propagation::channel();
        let handle = ImportHandle::new(to_import, to_hashes, import_outcome);

        let service = ImportService::new(
            provider,
            chain_spec,
            engine_handle,
            from_network,
            from_local,
            from_hashes,
            to_network,
        );
        tokio::spawn(Box::pin(async move {
            service.await.unwrap();
        }));

        (handle, fcu_rx, np_rx)
    }

    /// Builds a test block message at `number`.
    fn create_test_block_at(number: u64) -> NewBlockMessage<BscNewBlock> {
        let block = BscBlock {
            header: Header { number, ..import_test_header(number) },
            body: BscBlockBody {
                inner: BlockBody {
                    transactions: Vec::new(),
                    ommers: Vec::new(),
                    withdrawals: None,
                },
                sidecars: None,
            },
        };
        let new_block = BscNewBlock(NewBlock { block, td: U128::from(1) }, None);
        let hash = new_block.0.block.header.hash_slow();
        NewBlockMessage { hash, block: Arc::new(new_block) }
    }

    /// A VALID payload is not permission to guess the weight of unavailable ancestry.
    #[tokio::test]
    async fn unresolvable_td_does_not_emit_forkchoice_update() {
        let (handle, mut fcu_rx, mut np_rx) = spawn_service_with_td_unknown(63).await;
        handle.send_block(create_test_block_at(653), PeerId::random()).unwrap();
        tokio::time::timeout(tokio::time::Duration::from_secs(2), np_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(recv_fcu_within(&mut fcu_rx, tokio::time::Duration::from_millis(100))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn far_ahead_102_hash_replay_never_selects_raw_head() {
        let (handle, mut fcu_rx, _np_rx) = spawn_service_with_tip(100).await;
        let peer = PeerId::random();
        let hashes = NewBlockHashes(
            (1..=102u64)
                .map(|n| BlockHashNumber {
                    hash: B256::from(U256::from(n).to_be_bytes::<32>()),
                    number: 100 + PIPELINE_TRIGGER_DELTA + n,
                })
                .collect(),
        );
        handle.send_hashes(hashes.clone(), peer).unwrap();
        handle.send_hashes(hashes, peer).unwrap();
        assert!(
            recv_fcu_within(&mut fcu_rx, tokio::time::Duration::from_millis(100)).await.is_none(),
            "unverified far-ahead hashes must not select a raw forkchoice target"
        );
    }

    #[tokio::test]
    async fn forged_known_losing_head_never_selects_raw_head() {
        assert_forged_announcement_is_retryable(true).await;
    }

    #[tokio::test]
    async fn forged_unknown_head_and_duplicates_remain_retryable() {
        assert_forged_announcement_is_retryable(false).await;
    }

    /// An announced head far behind the tip must not start fork recovery, which would
    /// execute on cold historical state (SRC-2598). A near-tip head still does.
    #[tokio::test]
    async fn stale_announced_head_does_not_start_fork_recovery() {
        let (mut service, _events, _engine) = direct_service();
        service
            .forkchoice_engine
            .provider
            .insert(Header { number: 100, ..Default::default() }, U256::from(100));

        for (number, recovers) in [(100 - MAX_STALE_BLOCK_DISTANCE - 1, false), (99, true)] {
            let hash = B256::random();
            service.on_new_block_hashes(
                NewBlockHashes(vec![BlockHashNumber { hash, number }]),
                PeerId::random(),
            );
            assert_eq!(service.head_fetches.pending_len() > 0, recovers, "announced head {number}");
        }
    }

    #[tokio::test]
    async fn at_recovery_depth_announcements_remain_retryable() {
        let (mut service, _events, mut engine) = direct_service();
        let hash = B256::random();
        service.on_new_block_hashes(
            NewBlockHashes(vec![BlockHashNumber {
                hash,
                number: crate::node::network::block_import::fork_recover::MAX_FORK_DEPTH,
            }]),
            PeerId::random(),
        );
        tokio::task::yield_now().await;
        assert!(!service.processed_blocks.contains(&hash));
        assert!(engine.try_recv().is_err());
    }

    #[tokio::test]
    async fn far_ahead_full_block_is_submitted_before_syncing_recovery() {
        let (mut service, _events, mut engine) = direct_service();
        let mut block = create_test_block();
        let header = &mut Arc::make_mut(&mut block.block).0.block.header;
        header.number = 3001;
        block.hash = header.hash_slow();
        let hash = block.hash;
        BscConsensus::new(service.forkchoice_engine.chain_spec().clone())
            .validate_header(&SealedHeader::new(block.block.0.block.header.clone(), hash))
            .expect("far-ahead fixture must pass basic header validation");
        service.on_new_block(block, PeerId::random());
        let BeaconEngineMessage::NewPayload { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("full block bypassed new_payload");
        };
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Syncing, None))).unwrap();
        poll_until_imports_complete(&mut service).await;
        tokio::task::yield_now().await;
        assert!(engine.try_recv().is_err());
        assert!(!service.processed_blocks.contains(&hash));
        assert!(!service.queued_blocks.contains_key(&hash));
    }

    fn peer(tag: u8, best_number: Option<u64>) -> (PeerId, Option<u64>) {
        // `PeerId` is `alloy_primitives::B512`. Build a deterministic 64-byte
        // value from the tag via the `From<[u8; 64]>` impl.
        let mut bytes = [0u8; 64];
        bytes[0] = tag;
        (PeerId::from(bytes), best_number)
    }

    #[test]
    fn planner_announces_when_we_are_ahead() {
        let peers = vec![peer(1, Some(100))];
        let result = plan_head_announcements(200, &peers);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], peers[0].0);
    }

    #[test]
    fn planner_announces_at_exact_64_gap_boundary() {
        // Receiver drops only on strict `num + 64 < peer_best`, so gap == 64 is still fine.
        let local = 100;
        let peers = vec![peer(1, Some(local + 64))];
        let result = plan_head_announcements(local, &peers);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn planner_skips_peer_more_than_64_ahead() {
        let local = 100;
        let peers = vec![peer(1, Some(local + 65))];
        let result = plan_head_announcements(local, &peers);
        assert!(result.is_empty());
    }

    #[test]
    fn planner_announces_when_peer_best_number_unknown() {
        // best_number is None before any head info has been observed; announce is the right
        // default.
        let peers = vec![peer(1, None)];
        let result = plan_head_announcements(100, &peers);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn planner_mixes_skip_and_announce_across_peers() {
        let local = 1000;
        let p_ahead = peer(1, Some(local + 65)); // skipped
        let p_at_boundary = peer(2, Some(local + 64)); // announced
        let p_behind = peer(3, Some(local - 10)); // announced
        let p_unknown = peer(4, None); // announced
        let peers = vec![p_ahead, p_at_boundary, p_behind, p_unknown];
        let result = plan_head_announcements(local, &peers);
        assert_eq!(result.len(), 3);
        assert!(result.contains(&p_at_boundary.0));
        assert!(result.contains(&p_behind.0));
        assert!(result.contains(&p_unknown.0));
        assert!(!result.contains(&p_ahead.0));
    }

    #[test]
    fn planner_returns_empty_on_no_peers() {
        let result = plan_head_announcements(100, &[]);
        assert!(result.is_empty());
    }

    fn fetched_fixture(
        provider: MockProvider,
    ) -> (
        ImportService<MockProvider>,
        mpsc::UnboundedReceiver<BeaconEngineMessage<BscPayloadTypes>>,
        propagation::PropagationReceiver,
    ) {
        fetched_fixture_with_spec(provider, Arc::new(BscChainSpec::from(bsc_mainnet())))
    }

    fn fetched_fixture_with_spec(
        provider: MockProvider,
        spec: Arc<BscChainSpec>,
    ) -> (
        ImportService<MockProvider>,
        mpsc::UnboundedReceiver<BeaconEngineMessage<BscPayloadTypes>>,
        propagation::PropagationReceiver,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (_, blocks) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (_, local) = mpsc::channel(propagation::LOCAL_BLOCK_CAPACITY);
        let (_, hashes) = mpsc::channel(IMPORT_QUEUE_CAPACITY);
        let (events, receiver) = propagation::channel();
        let mut service = ImportService::new(
            provider,
            spec,
            ConsensusEngineHandle::new(tx),
            blocks,
            local,
            hashes,
            events,
        );
        service.recovery_gate = crate::node::network::block_import::fork_recover::RecoveryGate::new(
            1,
            std::time::Duration::from_secs(60),
        );
        service.relay_snapshots = Some(Arc::new(TestSnapshots(Default::default())));
        (service, rx, receiver)
    }

    #[tokio::test]
    async fn canonical_notification_replays_each_ready_hash_with_poll_budget() {
        use super::super::publication::ReadyBlock;
        use crate::node::network::announced_blocks::AnnouncedBlocks;
        use reth_execution_types::Chain;
        use reth_primitives_traits::RecoveredBlock;
        use std::sync::atomic::AtomicUsize;
        let mut blocks = Vec::new();
        let mut parent_hash = B256::ZERO;
        for number in 1..=65 {
            let block = BscBlock {
                header: Header { number, parent_hash, ..Default::default() },
                ..Default::default()
            };
            parent_hash = block.header.hash_slow();
            blocks.push(block);
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let reads = calls.clone();
        let available = blocks.clone();
        let publication = Publication::new(Arc::new(AnnouncedBlocks::default()), move |hash| {
            reads.fetch_add(1, Ordering::Relaxed);
            Ok(available.iter().find(|b| b.header.hash_slow() == hash).map(|b| ReadyBlock {
                block: Arc::new(b.clone()),
                td: U256::from(b.header.number),
            }))
        });
        let mut provider = MockProvider::new();
        provider.insert(blocks.last().unwrap().header.clone(), U256::from(65));
        let (mut service, _engine, mut events) = fetched_fixture(provider);
        let config =
            super::super::config::BlockSyncArgs { stale_distance: 100, ..Default::default() }
                .into_config()
                .unwrap();
        service = service.with_sync_config(config);
        let (tx, rx) = tokio::sync::broadcast::channel(4);
        service = service.with_publication(publication.clone(), rx);
        let chain = Arc::new(Chain::new(
            blocks.iter().cloned().map(|b| RecoveredBlock::new_unhashed(b, vec![])),
            Default::default(),
            Default::default(),
        ));
        tx.send(CanonStateNotification::Commit { new: chain.clone() }).unwrap();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut announced = Vec::new();
        for poll in 0..4 {
            let before = calls.load(Ordering::Relaxed);
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            assert!(calls.load(Ordering::Relaxed) - before <= POLL_BATCH);
            if poll == 0 {
                assert!(service.pending_canonical.is_some());
            }
            while let Ok(event) = events.try_recv() {
                let Some(BlockImportEvent::Announcement(BlockValidation::ValidBlock { block })) =
                    publication.filter_event(event)
                else {
                    panic!("ready hash expected")
                };
                announced.push(block.hash);
            }
        }
        assert_eq!(announced, blocks.iter().map(|b| b.header.hash_slow()).collect::<Vec<_>>());
        assert!(service.pending_canonical.is_none());
        tx.send(CanonStateNotification::Reorg { old: chain, new: Arc::new(Chain::default()) })
            .unwrap();
        for _ in 0..4 {
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        }
        assert!(events.try_recv().is_err(), "pure revert never announces an empty tip");
        assert_eq!(calls.load(Ordering::Relaxed), 65, "revert does no body/provider lookup");
        // A catch-up notification far behind the current head updates classification but does
        // not read/admit old bodies or turn the retention cache into a historical gossip cache.
        service
            .forkchoice_engine
            .provider
            .insert(Header { number: 1000, ..Default::default() }, U256::from(1000));
        service.publication = Some(Publication::new(Arc::new(AnnouncedBlocks::default()), |_| {
            panic!("obsolete publication must not read a body")
        }));
        let historical = Arc::new(Chain::new(
            blocks.into_iter().map(|b| RecoveredBlock::new_unhashed(b, vec![])),
            Default::default(),
            Default::default(),
        ));
        tx.send(CanonStateNotification::Commit { new: historical }).unwrap();
        for _ in 0..4 {
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        }
        assert!(events.try_recv().is_err());
        assert!(service
            .publication
            .as_ref()
            .unwrap()
            .retained
            .classification_batch(100)
            .is_empty());
    }

    #[tokio::test]
    async fn retained_sidebranch_parent_allows_validated_full_with_provider_parent_absent() {
        use crate::node::network::announced_blocks::{AnnouncedBlocks, Classification};
        for fetched in [false, true] {
            let parent = propagation_test_parent();
            let cache = Arc::new(AnnouncedBlocks::default());
            cache.retain(
                Arc::new(BscBlock { header: parent.clone(), ..Default::default() }),
                U256::from(100),
                Classification::Sidechain,
                0,
            );
            let publication = Publication::new(cache, |_| Ok(None));
            let mut provider = MockProvider::new();
            provider.insert(Header { number: 9, ..Default::default() }, U256::from(98));
            // Forkchoice's already-executed chain metadata remains separate from ETH serving.
            provider.engine_tds.insert(parent.hash_slow(), U256::from(100));
            let (mut service, mut engine, mut events) = fetched_fixture(provider);
            let (_tx, rx) = tokio::sync::broadcast::channel(4);
            service = service.with_publication(publication.clone(), rx);
            let mut message = propagation_test_child(&parent);
            // Force the post-validation path; the mock Engine, not the propagation checks,
            // authorizes this fixture's execution and forkchoice.
            // No relay snapshot is available, so validation is deferred without
            // corrupting the structural header.
            message.hash = message.block.0.block.header.hash_slow();
            service.on_new_block_inner(message.clone(), PeerId::random(), fetched);
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            let BeaconEngineMessage::NewPayload { tx, .. } =
                poll_until_engine_request(&mut service, &mut engine).await
            else {
                panic!("execution must run")
            };
            tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None))).unwrap();
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            let BeaconEngineMessage::ForkchoiceUpdated { tx, .. } =
                poll_until_engine_request(&mut service, &mut engine).await
            else {
                panic!("forkchoice must run")
            };
            tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
                PayloadStatusEnum::Valid,
                None,
            ))))
            .unwrap();
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            let event = events.try_recv().expect("retained parent authorizes post-validation full");
            let Some(BlockImportEvent::Announcement(BlockValidation::ValidHeader { block })) =
                publication.filter_event(event)
            else {
                panic!("full announcement expected")
            };
            assert_eq!(block.hash, message.hash);
            assert_eq!(block.block.0.td, U128::from(102));
            assert!(events.try_recv().is_err(), "unready child hash is withheld");
        }
    }

    #[tokio::test]
    async fn missing_public_parent_skips_full_but_import_and_canonical_hash_continue() {
        use super::super::publication::ReadyBlock;
        use crate::node::network::announced_blocks::AnnouncedBlocks;
        use reth_execution_types::Chain;
        use reth_primitives_traits::RecoveredBlock;
        let parent = propagation_test_parent();
        let mut provider = MockProvider::new();
        provider.insert(Header { number: 9, ..Default::default() }, U256::from(98));
        provider.engine_tds.insert(parent.hash_slow(), U256::from(100));
        let ready = Arc::new(parking_lot::Mutex::new(None::<BscBlock>));
        let source = ready.clone();
        let publication = Publication::new(Arc::new(AnnouncedBlocks::default()), move |hash| {
            Ok(source
                .lock()
                .as_ref()
                .filter(|b| b.header.hash_slow() == hash)
                .map(|b| ReadyBlock { block: Arc::new(b.clone()), td: U256::from(102) }))
        });
        let (mut service, mut engine, mut events) = fetched_fixture(provider);
        let (canonical_tx, rx) = tokio::sync::broadcast::channel(4);
        service = service.with_publication(publication.clone(), rx);
        let block = propagation_test_child(&parent);
        service.on_new_block(block.clone(), PeerId::random());
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::NewPayload { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("missing public parent must not stop execution")
        };
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None))).unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::ForkchoiceUpdated { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("missing public parent must not stop forkchoice")
        };
        tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(PayloadStatusEnum::Valid, None))))
            .unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(events.try_recv().is_err());
        *ready.lock() = Some(block.block.0.block.clone());
        let chain = Chain::new(
            [RecoveredBlock::new_unhashed(block.block.0.block.clone(), vec![])],
            Default::default(),
            Default::default(),
        );
        canonical_tx.send(CanonStateNotification::Commit { new: Arc::new(chain) }).unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let Some(BlockImportEvent::Announcement(BlockValidation::ValidBlock { block: announced })) =
            publication.filter_event(events.try_recv().unwrap())
        else {
            panic!("canonical-ready child must replay hash")
        };
        assert_eq!(announced.hash, block.hash);
        assert!(events.try_recv().is_err());
        assert!(engine.try_recv().is_err(), "hash replay never reexecutes or changes forkchoice");
    }

    #[test]
    fn hash_admission_filters_finalized_stale_and_handles_u64_edges() {
        assert!(obsolete_announcement(99, 100, 99, MAX_UNCLE_DISTANCE));
        assert!(obsolete_announcement(88, 100, 80, MAX_UNCLE_DISTANCE));
        assert!(!obsolete_announcement(89, 100, 80, MAX_UNCLE_DISTANCE));
        assert!(!obsolete_announcement(101, 100, 80, MAX_UNCLE_DISTANCE));
        assert!(obsolete_announcement(0, 0, 0, MAX_UNCLE_DISTANCE));
        assert!(!obsolete_announcement(u64::MAX, u64::MAX, u64::MAX - 1, MAX_UNCLE_DISTANCE));
    }

    #[tokio::test]
    async fn known_parent_fetched_block_propagates_exact_branch_td_and_dedups() {
        let mut provider = MockProvider::new();
        let parent = Header { number: 10, ..import_test_header(10) };
        provider.insert(parent.clone(), U256::from(100));
        let (mut service, mut engine, mut events) = fetched_fixture(provider);
        let block = BscBlock {
            header: Header {
                number: 11,
                parent_hash: parent.hash_slow(),
                difficulty: U256::from(2),
                ..import_test_header(11)
            },
            ..Default::default()
        };
        let message = NewBlockMessage {
            hash: block.header.hash_slow(),
            block: Arc::new(BscNewBlock(NewBlock { block, td: U128::ZERO }, None)),
        };
        service.on_new_block_inner(message.clone(), PeerId::random(), true);
        assert!(events.try_recv().is_err(), "fetched headers must await Engine validation");
        service.on_new_block_inner(message, PeerId::random(), true);
        assert_eq!(service.pending_imports.len(), 1);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::NewPayload { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("new payload expected")
        };
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None))).unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(events.try_recv().is_err());
        let BeaconEngineMessage::ForkchoiceUpdated { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("fork choice expected")
        };
        tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(PayloadStatusEnum::Valid, None))))
            .unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BlockImportEvent::Announcement(BlockValidation::ValidHeader { block }) =
            events.try_recv().unwrap()
        else {
            panic!("full propagation expected")
        };
        assert_eq!(block.block.0.td, U128::from(102));
        let BlockImportEvent::Outcome(Outcome {
            result: Ok(BlockValidation::ValidBlock { block }),
            ..
        }) = events.try_recv().unwrap()
        else {
            panic!("hash propagation expected")
        };
        assert_eq!(block.block.0.td, U128::from(102));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn fetched_td_errors_never_wrap_or_truncate() {
        let mut provider = MockProvider::new();
        let parent = Header::default();
        provider.insert(parent.clone(), U256::MAX);
        let header = Header {
            parent_hash: parent.hash_slow(),
            difficulty: U256::from(1),
            ..Default::default()
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let reply_provider = provider.clone();
        tokio::spawn(async move {
            let BeaconEngineMessage::QueryTd { hash, tx, .. } = rx.recv().await.unwrap() else {
                panic!("TD query expected")
            };
            tx.send(Ok(reply_provider.engine_td(hash))).unwrap();
        });
        let engine = BscForkChoiceEngine::new(
            provider.clone(),
            ConsensusEngineHandle::new(tx),
            Arc::new(BscChainSpec::from(bsc_mainnet())),
        );
        assert_eq!(
            fetched_block_td(&engine, &header).await.unwrap_err().to_string(),
            "fetched block total difficulty overflow"
        );
        provider.insert(parent, U256::from(u128::MAX));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let reply_provider = provider.clone();
        tokio::spawn(async move {
            let BeaconEngineMessage::QueryTd { hash, tx, .. } = rx.recv().await.unwrap() else {
                panic!("TD query expected")
            };
            tx.send(Ok(reply_provider.engine_td(hash))).unwrap();
        });
        let engine = BscForkChoiceEngine::new(
            provider,
            ConsensusEngineHandle::new(tx),
            Arc::new(BscChainSpec::from(bsc_mainnet())),
        );
        assert_eq!(
            fetched_block_td(&engine, &header).await.unwrap_err().to_string(),
            "fetched block total difficulty exceeds wire u128"
        );
    }

    #[tokio::test]
    async fn fetched_unknown_parent_recovers_then_revalidates_target_before_propagation() {
        for (case, (target_status, fcu_valid)) in [
            (PayloadStatusEnum::Valid, true),
            (PayloadStatusEnum::Valid, false),
            (PayloadStatusEnum::Syncing, true),
            (PayloadStatusEnum::Invalid { validation_error: "target invalid".into() }, true),
        ]
        .into_iter()
        .enumerate()
        {
            let mut provider = MockProvider::new();
            let common = Header { number: 10, ..import_test_header(10) };
            provider.insert(common.clone(), U256::from(100));
            let parent = BscBlock {
                header: Header {
                    number: 11,
                    parent_hash: common.hash_slow(),
                    difficulty: U256::from(1),
                    ..import_test_header(11)
                },
                ..Default::default()
            };
            let head = BscBlock {
                header: Header {
                    number: 12,
                    extra_data: vec![u8::try_from(case).unwrap(); 97].into(),
                    parent_hash: parent.header.hash_slow(),
                    difficulty: U256::from(1),
                    ..import_test_header(12)
                },
                ..Default::default()
            };
            let (mut service, mut engine, mut events) = fetched_fixture(provider);
            let shared_headers = service.forkchoice_engine.provider.concurrent_headers.clone();
            let peer = PeerId::random();
            let recovery_peer = PeerId::random();
            let (tx, mut ranges) = mpsc::unbounded_channel();
            crate::node::network::bsc_protocol::registry::register_peer(recovery_peer, tx, 2);
            crate::node::network::bsc_protocol::registry::record_announcer(
                head.header.hash_slow(),
                recovery_peer,
            );
            crate::node::network::bsc_protocol::registry::record_announcer(
                parent.header.hash_slow(),
                recovery_peer,
            );
            assert!(!crate::node::network::bsc_protocol::registry::is_v2_peer(peer));
            let message = NewBlockMessage {
                hash: head.header.hash_slow(),
                block: Arc::new(BscNewBlock(
                    NewBlock { block: head.clone(), td: U128::ZERO },
                    None,
                )),
            };
            service.on_new_block_inner(message, peer, true);
            assert!(events.try_recv().is_err(), "unknown TD must not be propagated");
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            let mut payloads = Vec::new();
            let mut result = None;
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                tokio::task::yield_now().await;
                if let Poll::Ready(Some(outcome)) = service.pending_imports.poll_next_unpin(&mut cx)
                {
                    result = Some(outcome.outcome);
                    break;
                }
                if let Ok(
                    crate::node::network::bsc_protocol::stream::BscCommand::GetBlocksByRange(
                        request,
                        response,
                    ),
                ) = ranges.try_recv()
                {
                    assert_eq!(
                        (request.start_block_height, request.start_block_hash, request.count),
                        (11, parent.header.hash_slow(), 1)
                    );
                    response
                        .send(Ok(crate::node::network::blocks_by_range::BlocksByRangePacket {
                            request_id: request.request_id,
                            blocks: vec![parent.clone()],
                        }))
                        .unwrap();
                }
                if let Ok(message) = engine.try_recv() {
                    match message {
                        BeaconEngineMessage::QueryTd { hash, tx, .. } => {
                            tx.send(Ok(service.forkchoice_engine.provider.engine_td(hash)))
                                .unwrap();
                        }
                        BeaconEngineMessage::NewPayload { payload, tx, .. } => {
                            service
                                .forkchoice_engine
                                .provider
                                .engine_headers
                                .write()
                                .insert(payload.block_hash_cached(), payload.block.header.clone());
                            payloads.push(payload.block.header.number);
                            let status = match payloads.len() {
                                1 => PayloadStatusEnum::Syncing,
                                2 => PayloadStatusEnum::Valid,
                                3 => target_status.clone(),
                                _ => panic!("unexpected duplicate import"),
                            };
                            tx.send(Ok(PayloadStatus::new(status, None))).unwrap();
                        }
                        BeaconEngineMessage::ForkchoiceUpdated { state, tx, .. } => {
                            if payloads.len() < 3 {
                                assert_eq!(state.head_block_hash, parent.header.hash_slow());
                                // Simulate canonicalization making the recovered parent
                                // available to the same provider that serves ETH headers.
                                shared_headers
                                    .write()
                                    .insert(parent.header.hash_slow(), parent.header.clone());
                            }
                            let status = if payloads.len() == 3 && !fcu_valid {
                                PayloadStatusEnum::Invalid {
                                    validation_error: "target FCU rejected".into(),
                                }
                            } else {
                                PayloadStatusEnum::Valid
                            };
                            tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
                                status, None,
                            ))))
                            .unwrap();
                        }
                        _ => panic!("unexpected engine message"),
                    }
                }
                assert!(events.try_recv().is_err());
            }
            assert_eq!(payloads, vec![12, 11, 12]);
            if matches!(target_status, PayloadStatusEnum::Valid) && fcu_valid {
                let Some(Some(outcome)) = result else { panic!("verified head outcome expected") };
                let Ok(BlockValidation::ValidHeader { block }) = &outcome.result else {
                    panic!("verified full-block outcome expected")
                };
                assert_eq!(block.hash, head.header.hash_slow());
                assert_eq!(block.block.0.td, U128::from(102));
                let hash = head.header.hash_slow();
                service.pending_imports.push(Box::pin(async move {
                    RemoteImportResult { hash, outcome: Some(outcome) }
                }));
                assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
                let BlockImportEvent::Announcement(BlockValidation::ValidHeader { block }) =
                    events.try_recv().unwrap()
                else {
                    panic!("full propagation expected")
                };
                assert_eq!(block.block.0.td, U128::from(102));
                let BlockImportEvent::Outcome(Outcome {
                    result: Ok(BlockValidation::ValidBlock { block }),
                    ..
                }) = events.try_recv().unwrap()
                else {
                    panic!("hash propagation expected")
                };
                assert_eq!(block.block.0.td, U128::from(102));
                assert!(events.try_recv().is_err());
            } else {
                assert!(matches!(result, Some(None)));
                assert!(service.failed_heads.is_cooling(&head.header.hash_slow()));
            }
            assert!(service.recovery_gate.try_acquire(13).is_ok());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn full_new_block_rechecks_target_while_parent_range_is_stalled() {
        for newer_head in [false, true] {
            let mut provider = MockProvider::new();
            let common = Header { number: 10, difficulty: U256::from(1), ..import_test_header(10) };
            provider.insert(common.clone(), U256::from(100));
            let parent = BscBlock {
                header: Header {
                    number: 11,
                    parent_hash: common.hash_slow(),
                    difficulty: U256::from(1),
                    ..import_test_header(11)
                },
                ..Default::default()
            };
            let head = BscBlock {
                header: Header {
                    number: 12,
                    parent_hash: parent.header.hash_slow(),
                    difficulty: U256::from(1),
                    ..import_test_header(12)
                },
                ..Default::default()
            };
            let hash = head.header.hash_slow();
            provider.engine_tds.insert(parent.header.hash_slow(), U256::from(101));
            let better = Header {
                number: 13,
                difficulty: U256::from(100),
                extra_data: vec![0x7f].into(),
                ..import_test_header(13)
            };
            if newer_head {
                provider.insert(better.clone(), U256::from(200));
            }
            let shared_headers = provider.concurrent_headers.clone();
            let shared_canonical = provider.concurrent_canonical.clone();
            let (mut service, mut engine, mut events) = fetched_fixture(provider);
            service.sync_config = crate::node::network::block_import::config::BlockSyncArgs {
                quick_timeout: std::time::Duration::from_secs(5),
                ..Default::default()
            }
            .into_config()
            .unwrap();
            let peer = PeerId::random();
            let (tx, mut ranges) = mpsc::unbounded_channel();
            crate::node::network::bsc_protocol::registry::register_peer(peer, tx, 2);
            crate::node::network::bsc_protocol::registry::record_announcer(
                parent.header.hash_slow(),
                peer,
            );
            let message = |block: BscBlock| NewBlockMessage {
                hash: block.header.hash_slow(),
                block: Arc::new(BscNewBlock(NewBlock { block, td: U128::ZERO }, None)),
            };
            service.on_new_block_inner(message(head.clone()), peer, false);
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            let BeaconEngineMessage::NewPayload { tx, .. } =
                poll_until_engine_request(&mut service, &mut engine).await
            else {
                panic!("original target")
            };
            tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Syncing, None))).unwrap();
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            let crate::node::network::bsc_protocol::stream::BscCommand::GetBlocksByRange(
                _,
                stalled,
            ) = ranges.try_recv().unwrap()
            else {
                panic!("stalled ancestor request")
            };
            let mut stalled = Some(stalled);
            // Header sync alone does not authorize any target FCU.
            shared_headers.write().insert(parent.header.hash_slow(), parent.header.clone());
            tokio::time::advance(std::time::Duration::from_millis(50)).await;
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            let BeaconEngineMessage::NewPayload { tx: probe, .. } = engine.try_recv().unwrap()
            else {
                panic!("target execution recheck")
            };
            tokio::time::advance(std::time::Duration::from_millis(500)).await;
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            assert!(engine.try_recv().is_err(), "a busy Engine must not accumulate target probes");
            probe.send(Ok(PayloadStatus::new(PayloadStatusEnum::Syncing, None))).unwrap();
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            if let Ok(message) = engine.try_recv() {
                let BeaconEngineMessage::NewPayload { tx, .. } = message else {
                    panic!("cached parent header must not produce FCU")
                };
                tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Syncing, None))).unwrap();
                assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            }
            assert!(engine.try_recv().is_err());
            assert!(!stalled.as_ref().unwrap().is_closed());
            // A separate complete NewBlock entrance executes the missing parent.
            let parent_import = service.new_payload_inner(
                message(parent.clone()),
                peer,
                false,
                Some(Arc::new(std::sync::atomic::AtomicBool::new(false))),
            );
            tokio::pin!(parent_import);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let request = loop {
                assert!(parent_import.as_mut().poll(&mut cx).is_pending());
                if let Ok(request) = engine.try_recv() {
                    break request;
                }
                assert!(std::time::Instant::now() < deadline, "parent authentication stalled");
                tokio::task::yield_now().await;
            };
            let BeaconEngineMessage::NewPayload { payload, tx, .. } = request else {
                panic!("independent parent payload")
            };
            assert_eq!(payload.block.header.number, 11);
            tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None))).unwrap();
            shared_canonical.write().insert(11, parent.header.hash_slow());
            if newer_head {
                // Error arrival racing with local progress must not mark the head failed.
                stalled.take().unwrap().send(Err("range timed out concurrently".into())).unwrap();
            }
            let tx = loop {
                assert!(parent_import.as_mut().poll(&mut cx).is_pending());
                match engine.try_recv().unwrap() {
                    BeaconEngineMessage::QueryTd { hash, tx, .. } => {
                        tx.send(Ok(service.forkchoice_engine.provider.engine_td(hash))).unwrap();
                    }
                    BeaconEngineMessage::ForkchoiceUpdated { tx, .. } => break tx,
                    _ => panic!("parent forkchoice"),
                }
            };
            tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
                PayloadStatusEnum::Valid,
                None,
            ))))
            .unwrap();
            assert!(parent_import.as_mut().poll(&mut cx).is_ready());
            tokio::time::advance(std::time::Duration::from_millis(50)).await;
            let mut target_valid = false;
            let mut target_fcu = false;
            for _ in 0..16 {
                assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
                let mut target_probe = None;
                // Drain the current Engine batch before completing a target probe. Parent
                // recovery can preserve the same better-head hash as the target's final FCU;
                // hash alone cannot identify which future owns a queued response channel.
                while let Ok(message) = engine.try_recv() {
                    match message {
                        BeaconEngineMessage::QueryTd { hash, tx, .. } => {
                            tx.send(Ok(service.forkchoice_engine.provider.engine_td(hash)))
                                .unwrap();
                        }
                        BeaconEngineMessage::NewPayload { payload, tx, .. } => {
                            assert_eq!(payload.block.header.number, 12);
                            assert_eq!(payload.block.header.hash_slow(), hash);
                            assert!(!target_valid, "a Valid target must not be imported again");
                            assert!(
                                target_probe.replace(tx).is_none(),
                                "only one target probe may be in flight"
                            );
                        }
                        BeaconEngineMessage::ForkchoiceUpdated { state, tx, .. } => {
                            let expected_head = if newer_head {
                                better.hash_slow()
                            } else if target_valid {
                                hash
                            } else {
                                parent.header.hash_slow()
                            };
                            assert_eq!(state.head_block_hash, expected_head);
                            // Every FCU remains strict, including parent recovery and the
                            // target/better-head update after target execution is Valid.
                            tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
                                PayloadStatusEnum::Valid,
                                None,
                            ))))
                            .unwrap();
                            if target_valid {
                                target_fcu = true;
                            }
                        }
                        _ => panic!("unexpected engine message"),
                    }
                }
                if let Some(tx) = target_probe {
                    tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None))).unwrap();
                    target_valid = true;
                } else if service.pending_imports.is_empty() {
                    break;
                }
            }
            assert!(
                target_valid && target_fcu,
                "target must be revalidated and considered before the 5s stale request expires"
            );
            if let Some(stalled) = stalled {
                assert!(stalled.is_closed());
                assert!(stalled.send(Err("late response".into())).is_err());
            }
            assert!(service.pending_imports.is_empty());
            assert!(!service.queued_blocks.contains_key(&hash));
            assert!(!service.recovering_heads.lock().contains(&hash));
            assert!(!service.failed_heads.is_cooling(&hash));
            assert!(service.recovery_gate.try_acquire(13).is_ok());
            while events.try_recv().is_ok() {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn full_new_block_timeout_rechecks_execution_and_releases_dedup() {
        let (mut service, mut engine, _events) = fetched_fixture(MockProvider::new());
        service.sync_config = crate::node::network::block_import::config::BlockSyncArgs {
            recovery_timeout: std::time::Duration::from_millis(100),
            head_timeout: std::time::Duration::from_millis(100),
            quick_timeout: std::time::Duration::from_millis(50),
            eth_fallback_delay: std::time::Duration::from_millis(20),
            recovery_peer_attempts: 1,
            ..Default::default()
        }
        .into_config()
        .unwrap();
        let peer = PeerId::random();
        let (tx, mut ranges) = mpsc::unbounded_channel();
        crate::node::network::bsc_protocol::registry::register_peer(peer, tx, 2);
        let block = BscBlock {
            header: Header { number: 2, parent_hash: B256::random(), ..import_test_header(2) },
            ..Default::default()
        };
        crate::node::network::bsc_protocol::registry::record_announcer(
            block.header.parent_hash,
            peer,
        );
        let hash = block.header.hash_slow();
        let message = NewBlockMessage {
            hash,
            block: Arc::new(BscNewBlock(NewBlock { block, td: U128::ZERO }, None)),
        };
        service.on_new_block_inner(message.clone(), peer, false);
        service.on_new_block_inner(message.clone(), peer, false);
        assert_eq!(service.pending_imports.len(), 1);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::NewPayload { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("initial target")
        };
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Syncing, None))).unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let crate::node::network::bsc_protocol::stream::BscCommand::GetBlocksByRange(_, stalled) =
            ranges.try_recv().unwrap()
        else {
            panic!("ancestor range")
        };
        tokio::time::advance(std::time::Duration::from_millis(100)).await;
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::NewPayload { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("final target recheck before accepting timeout")
        };
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Syncing, None))).unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(stalled.is_closed());
        assert!(service.pending_imports.is_empty());
        assert!(!service.queued_blocks.contains_key(&hash));
        assert!(!service.recovering_heads.lock().contains(&hash));
        assert!(service.failed_heads.is_cooling(&hash));
        assert!(service.recovery_gate.try_acquire(3).is_ok());
        assert!(
            engine.try_recv().is_err(),
            "a genuinely missing parent must not produce target FCU"
        );
        // Model cooldown expiry: no permanent queue/dedup marker prevents a retry.
        service.failed_heads =
            crate::node::network::block_import::fork_recover::FailedHeadsCooler::new(
                16,
                std::time::Duration::from_secs(30),
            );
        service.on_new_block_inner(message, peer, false);
        assert_eq!(service.pending_imports.len(), 1);
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(matches!(
            poll_until_engine_request(&mut service, &mut engine).await,
            BeaconEngineMessage::NewPayload { .. }
        ));
        let gate = service.recovery_gate.clone();
        drop(service);
        assert!(gate.try_acquire(3).is_ok());
    }

    #[tokio::test]
    async fn dropping_fetched_parent_recovery_releases_slot_and_request() {
        let (mut service, mut engine, mut events) = fetched_fixture(MockProvider::new());
        let peer = PeerId::random();
        let (tx, mut ranges) = mpsc::unbounded_channel();
        crate::node::network::bsc_protocol::registry::register_peer(peer, tx, 2);
        let block = BscBlock {
            header: Header { number: 2, parent_hash: B256::random(), ..import_test_header(2) },
            ..Default::default()
        };
        crate::node::network::bsc_protocol::registry::record_announcer(
            block.header.parent_hash,
            peer,
        );
        let hash = block.header.hash_slow();
        service.on_new_block_inner(
            NewBlockMessage {
                hash,
                block: Arc::new(BscNewBlock(NewBlock { block, td: U128::ZERO }, None)),
            },
            peer,
            true,
        );
        assert!(events.try_recv().is_err());
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(service.pending_imports.poll_next_unpin(&mut cx).is_pending());
        let BeaconEngineMessage::NewPayload { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("new payload expected")
        };
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Syncing, None))).unwrap();
        assert!(service.pending_imports.poll_next_unpin(&mut cx).is_pending());
        let crate::node::network::bsc_protocol::stream::BscCommand::GetBlocksByRange(_, response) =
            ranges.try_recv().unwrap()
        else {
            panic!("parent recovery expected")
        };
        let gate = service.recovery_gate.clone();
        assert!(matches!(gate.try_acquire(3), Err(2)));
        drop(service);
        assert!(response.is_closed());
        assert!(gate.try_acquire(3).is_ok());
    }

    #[tokio::test]
    async fn known_and_stale_hashes_do_not_claim_recovery_or_import_slots() {
        let mut provider = MockProvider::new();
        provider.insert(Header { number: 100, ..import_test_header(100) }, U256::from(100));
        let known = Header { number: 133, ..import_test_header(133) };
        let known_hash = known.hash_slow();
        provider.headers_by_hash.insert(known_hash, known.clone());
        let (mut service, mut engine, mut events) = fetched_fixture(provider);
        service.on_new_block_hashes(
            NewBlockHashes(vec![
                BlockHashNumber { hash: known_hash, number: 133 },
                BlockHashNumber { hash: B256::random(), number: 88 },
            ]),
            PeerId::random(),
        );
        assert!(service.recovery_gate.try_acquire(134).is_ok());
        for header in [known, Header { number: 88, ..import_test_header(88) }] {
            let block = BscBlock { header, ..Default::default() };
            let message = NewBlockMessage {
                hash: block.header.hash_slow(),
                block: Arc::new(BscNewBlock(NewBlock { block, td: U128::ZERO }, None)),
            };
            service.on_new_block_inner(message, PeerId::random(), true);
        }
        assert!(service.pending_imports.is_empty());
        assert!(engine.try_recv().is_err());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn full_block_arrival_cancels_fetch_before_a_second_import() {
        let (mut service, mut engine, _events) = fetched_fixture(MockProvider::new());
        let block = BscBlock {
            header: Header { number: 1, ..import_test_header(1) },
            ..Default::default()
        };
        let hash = block.header.hash_slow();
        let (sender, receiver) = tokio::sync::oneshot::channel::<(BscBlock, PeerId)>();
        service.head_fetches.insert(hash, async { Ok(receiver.await?) });
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(service.head_fetches.poll(&mut cx).is_pending());
        let message = NewBlockMessage {
            hash,
            block: Arc::new(BscNewBlock(NewBlock { block, td: U128::from(1) }, None)),
        };
        service.on_new_block(message.clone(), PeerId::random());
        assert!(matches!(service.head_fetches.poll(&mut cx), Poll::Ready(None)));
        assert!(sender.is_closed());
        service.on_new_block(message, PeerId::random());
        assert_eq!(service.pending_imports.len(), 1);
        assert!(service.pending_imports.poll_next_unpin(&mut cx).is_pending());
        assert!(matches!(
            poll_until_engine_request(&mut service, &mut engine).await,
            BeaconEngineMessage::NewPayload { .. }
        ));
        assert!(engine.try_recv().is_err());
    }

    #[tokio::test]
    async fn fetched_side_parent_td_queries_engine_not_canonical_height_td() {
        let common = Header { number: 10, ..import_test_header(10) };
        let canonical = Header {
            number: 11,
            parent_hash: common.hash_slow(),
            difficulty: U256::from(1000),
            ..import_test_header(11)
        };
        let side = Header {
            number: 11,
            parent_hash: common.hash_slow(),
            difficulty: U256::from(1),
            ..import_test_header(11)
        };
        let mut provider = MockProvider::new();
        provider.insert(common, U256::from(100));
        provider.insert(canonical.clone(), U256::from(1100));
        provider.headers_by_hash.insert(side.hash_slow(), side.clone());
        // Model ConsistentProvider's hash -> number -> canonical TD lookup.
        provider.td_by_hash.insert(side.hash_slow(), U256::from(1100));
        let (mut service, mut engine, mut events) = fetched_fixture(provider);
        let query = service.forkchoice_engine.header_td_by_hash(side.hash_slow());
        let reply = async {
            let BeaconEngineMessage::QueryTd { hash, tx, .. } = engine.recv().await.unwrap() else {
                panic!("TD query expected")
            };
            assert_eq!(hash, side.hash_slow());
            tx.send(Ok(Some(U256::from(101)))).unwrap();
        };
        let (td, ()) = tokio::join!(query, reply);
        assert_eq!(td.unwrap(), Some(U256::from(101)));
        let head = BscBlock {
            header: Header {
                number: 12,
                parent_hash: side.hash_slow(),
                difficulty: U256::from(1),
                ..import_test_header(12)
            },
            ..Default::default()
        };
        assert_eq!(
            fetched_block_td(&service.forkchoice_engine, &head.header).await.unwrap(),
            Some(U128::from(102))
        );
        let hash = head.header.hash_slow();
        service.on_new_block_inner(
            NewBlockMessage {
                hash,
                block: Arc::new(BscNewBlock(NewBlock { block: head, td: U128::ZERO }, None)),
            },
            PeerId::random(),
            true,
        );
        assert!(events.try_recv().is_err());
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::NewPayload { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("new payload expected")
        };
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Valid, None))).unwrap();
        let BeaconEngineMessage::ForkchoiceUpdated { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("forkchoice expected")
        };
        tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(PayloadStatusEnum::Valid, None))))
            .unwrap();
        poll_until_imports_complete(&mut service).await;
        let BlockImportEvent::Announcement(BlockValidation::ValidHeader { block }) =
            events.try_recv().unwrap()
        else {
            panic!("full side-branch propagation expected")
        };
        assert_eq!(block.block.0.td, U128::from(102));
        let BlockImportEvent::Outcome(Outcome {
            result: Ok(BlockValidation::ValidBlock { block }),
            ..
        }) = events.try_recv().unwrap()
        else {
            panic!("hash side-branch propagation expected")
        };
        assert_eq!(block.block.0.td, U128::from(102));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn fetched_eth_only_parent_gap_stays_inflight_without_unqualified_bsc_requests() {
        let (mut service, mut engine, mut events) = fetched_fixture(MockProvider::new());
        let peer = PeerId::random();
        let block = BscBlock {
            header: Header { number: 2, parent_hash: B256::random(), ..import_test_header(2) },
            ..Default::default()
        };
        let hash = block.header.hash_slow();
        let parent_hash = block.header.parent_hash;
        let message = NewBlockMessage {
            hash,
            block: Arc::new(BscNewBlock(NewBlock { block, td: U128::ZERO }, None)),
        };
        // A connected bsc/2 peer that never announced this head must not be queried.
        let unrelated = PeerId::random();
        let (unrelated_tx, mut unrelated_rx) = mpsc::unbounded_channel();
        crate::node::network::bsc_protocol::registry::register_peer(unrelated, unrelated_tx, 2);
        let closed = PeerId::random();
        let (closed_tx, closed_rx) = mpsc::unbounded_channel();
        crate::node::network::bsc_protocol::registry::register_peer(closed, closed_tx, 2);
        drop(closed_rx);
        crate::node::network::bsc_protocol::registry::record_announcer(hash, closed);
        service.on_new_block_inner(message.clone(), peer, true);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        let BeaconEngineMessage::NewPayload { tx, .. } =
            poll_until_engine_request(&mut service, &mut engine).await
        else {
            panic!("new payload expected")
        };
        // A second complete delivery while Engine is pending remains deduplicated.
        service.on_new_block_inner(message.clone(), peer, true);
        assert_eq!(service.pending_imports.len(), 1);
        assert!(service.queued_blocks.contains_key(&hash));
        tx.send(Ok(PayloadStatus::new(PayloadStatusEnum::Syncing, None))).unwrap();
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert_eq!(service.pending_imports.len(), 1, "ETH-only parent recovery now remains active");
        assert!(service.queued_blocks.contains_key(&hash));
        assert!(!service.failed_heads.is_cooling(&hash));
        assert!(unrelated_rx.try_recv().is_err());
        assert!(events.try_recv().is_err());
        let gate = service.recovery_gate.clone();
        drop(service);
        assert!(gate.try_acquire(3).is_ok());
    }

    struct WakeCounter(std::sync::atomic::AtomicUsize);

    impl futures::task::ArcWake for WakeCounter {
        fn wake_by_ref(this: &Arc<Self>) {
            this.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn configured_head_capacity_above_poll_batch_reschedules_remaining_completions() {
        let config = crate::node::network::block_import::config::BlockSyncArgs {
            max_head_fetches: 48,
            ..Default::default()
        }
        .into_config()
        .unwrap();
        let (service, _engine, _events) = fetched_fixture(MockProvider::new());
        let mut service = service.with_sync_config(config);
        for n in 0..33 {
            service.head_fetches.insert(B256::with_last_byte(n), async {
                Err(eyre::eyre!("simulated failed download"))
            });
        }
        let counter = Arc::new(WakeCounter(std::sync::atomic::AtomicUsize::new(0)));
        let waker = futures::task::waker(counter.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert_eq!(service.head_fetches.pending_len(), 1);
        assert!(counter.0.load(Ordering::Relaxed) > 0);
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert_eq!(service.head_fetches.pending_len(), 0);
        assert!(service.pending_imports.is_empty());
    }

    #[tokio::test]
    async fn configured_recovery_depth_does_not_authorize_raw_forkchoice() {
        let mut provider = MockProvider::new();
        provider.insert(Header { number: 10, ..Default::default() }, U256::from(100));
        let config = crate::node::network::block_import::config::BlockSyncArgs {
            max_depth: 2,
            near_head_distance: 1,
            stale_distance: 2,
            ..Default::default()
        }
        .into_config()
        .unwrap();
        let (service, mut engine, _events) = fetched_fixture(provider);
        let mut service = service.with_sync_config(config);
        let hash = B256::random();
        service.on_new_block_hashes(
            NewBlockHashes(vec![BlockHashNumber { hash, number: 13 }]),
            PeerId::random(),
        );
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
        assert!(engine.try_recv().is_err(), "depth hint must not authorize raw forkchoice");
        assert!(service.pending_imports.is_empty());
        assert!(obsolete_announcement(7, 10, 0, 2));
        assert!(!obsolete_announcement(7, 10, 0, 3));
    }
}
