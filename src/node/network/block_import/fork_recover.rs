//! Fork recovery: ancestor-aware block pull that replaces the naive
//! batch range-request call in the import service.

use super::config::{BlockSyncArgs, BlockSyncConfig};
use std::{sync::Arc, time::Duration};

use alloy_primitives::B256;
use alloy_rpc_types_engine::PayloadStatusEnum;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use reth::network::cache::LruCache;
use reth_engine_primitives::ConsensusEngineHandle;
use reth_network_api::PeerId;
use reth_payload_primitives::PayloadTypes;
use reth_primitives_traits::{AlloyBlockHeader, Block as _};
use reth_provider::{BlockHashReader, BlockNumReader, HeaderProvider};

use crate::{
    hardforks::BscHardforks,
    node::{
        consensus::BscForkChoiceEngine, engine_api::payload::BscPayloadTypes,
        network::blocks_by_range::RangeBlock,
    },
};

/// Default ancestor walk depth; runtime recovery uses the configured max-depth.
pub const MAX_FORK_DEPTH: u64 = 2048;

/// Default blocks per ancestor hop. Runtime requests use recovery-hop-count.
pub const FORK_RECOVER_HOP_COUNT: u64 = 4;

/// Default per-peer ancestor request timeout, overridden by recovery-timeout.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Default bounded BSC peer attempts per hop. Runtime uses recovery-peer-attempts.
/// The default stalled-hop window is 5s + 2 * 200ms; a full walk's network budget
/// scales with ceil(max-depth / recovery-hop-count), excluding Engine execution.
pub const MAX_PEER_ATTEMPTS: usize = 3;

/// How long a head stays suppressed after `recover_ancestors` fails.
/// Prevents the 3s periodic head-announce tick from re-spawning a
/// doomed recovery every loop.
pub const FAILED_HEAD_COOLDOWN: Duration = Duration::from_secs(30);

/// Safety valve for [`RecoveryGate`]: a recovery that reports no progress for
/// this long is presumed wedged and stops blocking new attempts.
///
/// This measures **silence, not duration**. A full-depth walk (512 hops) over
/// slow peers is legitimately slow but never quiet — `recover_ancestors`
/// reports progress after every network hop and every imported block. Timing
/// out on total elapsed time instead would reclaim slots from healthy deep
/// recoveries exactly when gaps are largest, quietly restoring the unbounded
/// concurrency this gate exists to prevent.
///
/// Derived rather than guessed: the longest legitimate silence is one stalled
/// hop, `FETCH_TIMEOUT + (MAX_PEER_ATTEMPTS - 1) * 200ms` = 5.4s, plus
/// execution of a single heavy block. 60s leaves ample margin over that.
pub const RECOVERY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How many ancestor recoveries may run at once.
///
/// Concurrent recoveries duplicate each other's work (they converge on the same
/// common ancestor), so this is the constant factor of wasted imports: with a
/// cap of N, the worst case is N× rather than the unbounded ~2 recoveries/s ×
/// walk-duration that produced 15-17× on a healthy LAN and far worse on the
/// testnet node in bnb-chain/reth-bsc#456.
///
/// Not 1: a single slot means one unresponsive peer stalls all catch-up until
/// [`RECOVERY_IDLE_TIMEOUT`] elapses, and `resolve_bsc_peer_static` currently
/// routes every recovery to the same peer. Three keeps the duplication small
/// while preserving a spare walk that can make progress meanwhile.
pub const MAX_CONCURRENT_RECOVERIES: usize = 3;

/// Error kinds produced by `recover_ancestors` / `discover_fork_blocks`.
#[derive(Debug, thiserror::Error)]
pub enum ForkRecoverError {
    #[error("peer returned empty response at cursor ({num}, {hash})")]
    EmptyResponse { num: u64, hash: alloy_primitives::B256 },

    #[error("no common ancestor found within max_depth={max_depth} blocks")]
    ForkTooDeep { max_depth: u64 },

    #[error("range fetch failed: {0}")]
    FetchFailed(String),

    #[error(
        "recovery block ({got_number}, {got}) does not match requested ({number}, {expected})"
    )]
    RecoveryAncestryMismatch { number: u64, expected: B256, got_number: u64, got: B256 },

    #[error("fork base {base} is below the finalized block {finalized}")]
    BelowFinalized { base: u64, finalized: u64 },

    #[error("finality unavailable at local head {head}")]
    FinalityUnavailable { head: u64 },

    #[error("local provider error: {0}")]
    Provider(#[from] reth_provider::ProviderError),

    #[error("engine new_payload returned Invalid for block {num}: {reason}")]
    ImportInvalid { num: u64, reason: String },

    /// The engine asked for more ancestors part-way through Phase 2.
    ///
    /// Despite the historic name this is *not* evidence that a parent we
    /// imported went missing: the engine also answers `Syncing` when backfill
    /// is active, when tree state was reset under us, or (with triedb) when the
    /// parent has no difflayer chain back to the disk layer. In every case the
    /// engine's contract is "walk further back", not "give up".
    ///
    /// `committed` is the highest block this attempt did make canonical before
    /// halting; the next attempt starts from there rather than from scratch.
    #[error("engine new_payload returned Syncing for block {num}; committed up to {committed:?}")]
    ImportHalted { num: u64, committed: Option<u64> },

    #[error("engine call failed: {0}")]
    EngineCall(String),

    #[error("head header {hash} not in provider after recovery")]
    HeadHeaderMissing { hash: alloy_primitives::B256 },

    #[error("fcu_target_header.hash {got} ≠ fcu_target_hash {expected}")]
    FcuTargetHeaderMismatch { expected: alloy_primitives::B256, got: alloy_primitives::B256 },
}

/// Abstraction over `GetBlocksByRange`. Tests substitute a fake; production
/// forwards to `bsc_protocol::registry::request_blocks_by_range_with_failover`,
/// which rotates through registered BSC peers on empty/error responses.
pub trait RangeFetcher: Send + Sync {
    /// Maximum ancestor walk depth for this fetcher; must be positive.
    fn max_depth(&self) -> u64 {
        BlockSyncArgs::default().max_depth
    }

    /// Maximum blocks per ancestor hop; must be in 1..=64.
    fn hop_count(&self) -> u64 {
        BlockSyncArgs::default().recovery_hop_count
    }

    /// Fetch up to `count` blocks starting at `(start_num, start_hash)` and
    /// walking backwards via `parent_hash`. Response is ordered
    /// **newest -> oldest**.
    fn fetch<'a>(
        &'a self,
        peer: PeerId,
        start_num: u64,
        start_hash: B256,
        count: u64,
    ) -> BoxFuture<'a, Result<Vec<RangeBlock>, String>>;
}

/// Fetches an intermediate header from the announcing ETH peer.
pub(crate) trait HeaderFetcher: Send + Sync {
    fn fetch<'a>(
        &'a self,
        peer: PeerId,
        number: u64,
    ) -> BoxFuture<'a, Result<Vec<alloy_consensus::Header>, String>>;
}

/// Production ETH header lookup, addressed to the same peer as range recovery.
pub(crate) struct EthHeaderFetcher(pub Arc<crate::chainspec::BscChainSpec>);

impl HeaderFetcher for EthHeaderFetcher {
    fn fetch<'a>(
        &'a self,
        peer: PeerId,
        number: u64,
    ) -> BoxFuture<'a, Result<Vec<alloy_consensus::Header>, String>> {
        Box::pin(async move {
            use reth::consensus::HeaderValidator;
            use reth_eth_wire::{GetBlockHeaders, HeadersDirection};
            use reth_network::PeerRequest;

            let network = crate::shared::get_network_handle()
                .ok_or_else(|| "network handle unavailable for recovery header".to_string())?;
            let (response, receiver) = tokio::sync::oneshot::channel();
            network.send_request(
                peer,
                PeerRequest::GetBlockHeaders {
                    request: GetBlockHeaders {
                        start_block: number.into(),
                        limit: 1,
                        skip: 0,
                        direction: HeadersDirection::Rising,
                    },
                    response,
                },
            );
            let headers = receiver
                .await
                .map_err(|err| format!("header response dropped: {err}"))?
                .map_err(|err| format!("header request failed: {err}"))?
                .0;
            if headers.len() != 1 {
                return Err(format!("expected one recovery header, got {}", headers.len()));
            }
            let consensus = crate::node::consensus::BscConsensus::new(self.0.clone());
            let header = &headers[0];
            consensus
                .validate_header(&reth_primitives_traits::SealedHeader::new(
                    header.clone(),
                    header.hash_slow(),
                ))
                .map_err(|err| format!("invalid recovery header: {err}"))?;
            Ok(headers)
        })
    }
}

/// Validated noncanonical progress, bounded and isolated by announced head hash.
/// DB-backed providers need not expose blocks accepted into the engine tree.
#[derive(Clone)]
pub(crate) struct RecoveryCheckpoints {
    inner: Arc<Mutex<schnellru::LruMap<B256, alloy_consensus::Header, schnellru::ByLength>>>,
}

impl RecoveryCheckpoints {
    pub(crate) fn new(capacity: u32) -> Self {
        Self {
            inner: Arc::new(Mutex::new(schnellru::LruMap::new(schnellru::ByLength::new(capacity)))),
        }
    }

    /// Continue within the same admitted task: newer announcements may use a
    /// different head hash, so progress must not depend on this head repeating.
    pub(crate) async fn recover<P>(
        &self,
        peer: PeerId,
        original: RecoverTarget,
        forkchoice_engine: BscForkChoiceEngine<P>,
        headers: &dyn HeaderFetcher,
        blocks: &dyn RangeFetcher,
        progress: &dyn ProgressSink,
    ) -> Result<(), ForkRecoverError>
    where
        P: BlockHashReader
            + BlockNumReader
            + HeaderProvider<Header = alloy_consensus::Header>
            + Clone
            + Send
            + Sync
            + 'static,
    {
        let announced = original.fcu_target_hash;
        let mut next = self.resume(original.clone());
        loop {
            let target = resolve_recovery_target_with_limit(
                next,
                peer,
                &forkchoice_engine.provider,
                headers,
                blocks.max_depth(),
            )
            .await?;
            let result = recover_ancestors(
                peer,
                target,
                forkchoice_engine.provider.clone(),
                forkchoice_engine.engine_handle.clone(),
                forkchoice_engine.clone(),
                blocks,
                progress,
            )
            .await;
            let header = match result {
                Ok(header) => header,
                Err(err) => return self.finish(announced, Err(err)),
            };
            let complete = header.hash_slow() == announced;
            self.finish(announced, Ok(header.clone()))?;
            if complete {
                return Ok(());
            }
            next = original.clone();
            next.validated_ancestor = Some(header);
        }
    }

    pub(crate) fn resume(&self, mut target: RecoverTarget) -> RecoverTarget {
        target.validated_ancestor = self
            .inner
            .lock()
            .get(&target.fcu_target_hash)
            .filter(|header| header.number < target.fcu_target_num)
            .cloned();
        target
    }

    /// Only a completed, payload-validated segment can advance this cursor.
    /// A successful FCU by itself does not mean the candidate became canonical.
    pub(crate) fn finish(
        &self,
        announced: B256,
        result: Result<alloy_consensus::Header, ForkRecoverError>,
    ) -> Result<(), ForkRecoverError> {
        match result {
            Ok(header) => {
                let mut checkpoints = self.inner.lock();
                if header.hash_slow() == announced {
                    checkpoints.remove(&announced);
                } else if checkpoints.get(&announced).is_none_or(|old| old.number < header.number) {
                    checkpoints.insert(announced, header);
                }
                Ok(())
            }
            Err(err) => {
                // Syncing can mean the engine forgot our accepted ancestor.
                // A different ancestry must start a fresh, bounded discovery too.
                if matches!(
                    err,
                    ForkRecoverError::ImportHalted { .. } |
                        ForkRecoverError::RecoveryAncestryMismatch { .. }
                ) {
                    self.inner.lock().remove(&announced);
                }
                Err(err)
            }
        }
    }
}

/// Resolve under the recovery permit. An announced height is only a fetch hint:
/// an intermediate header still needs full recovery, execution and Parlia selection.
#[cfg(test)]
pub(crate) async fn resolve_recovery_target<P>(
    original: RecoverTarget,
    peer: PeerId,
    provider: &P,
    headers: &dyn HeaderFetcher,
) -> Result<RecoverTarget, ForkRecoverError>
where
    P: BlockNumReader + HeaderProvider<Header = alloy_consensus::Header>,
{
    resolve_recovery_target_with_limit(original, peer, provider, headers, MAX_FORK_DEPTH).await
}

pub(crate) async fn resolve_recovery_target_with_limit<P>(
    original: RecoverTarget,
    peer: PeerId,
    provider: &P,
    headers: &dyn HeaderFetcher,
    max_depth: u64,
) -> Result<RecoverTarget, ForkRecoverError>
where
    P: BlockNumReader + HeaderProvider<Header = alloy_consensus::Header>,
{
    if let Some(header) = provider.header(original.fcu_target_hash)? {
        return Ok(RecoverTarget::single_pair(original.fcu_target_hash, header.number));
    }
    let local_tip = match original.validated_ancestor.as_ref() {
        Some(header) => header.number,
        None => provider.best_block_number()?,
    };
    if original.fcu_target_num.saturating_sub(local_tip) <= max_depth {
        // Preserve the parent-start broadcast-before-commit protection near tip.
        return Ok(original);
    }
    let number = local_tip.saturating_add((max_depth / 2).max(1)).min(original.fcu_target_num);
    let mut response = tokio::time::timeout(FETCH_TIMEOUT, headers.fetch(peer, number))
        .await
        .map_err(|_| ForkRecoverError::FetchFailed("recovery header lookup timed out".into()))?
        .map_err(ForkRecoverError::FetchFailed)?;
    if response.len() != 1 {
        return Err(ForkRecoverError::FetchFailed(format!(
            "expected one recovery header at {number}, got {}",
            response.len(),
        )));
    }
    let header = response.pop().expect("checked singleton response");
    if header.number != number {
        return Err(ForkRecoverError::FetchFailed(format!(
            "expected recovery header {number}, got {}",
            header.number,
        )));
    }
    // Never carry the original head/override across an intermediate recovery.
    let mut target = RecoverTarget::single_pair(header.hash_slow(), header.number);
    target.validated_ancestor = original.validated_ancestor;
    Ok(target)
}

/// Production fetcher that calls into the BSC sub-protocol registry.
#[derive(Clone)]
pub struct BscRangeFetcher(pub Arc<crate::chainspec::BscChainSpec>, pub Arc<BlockSyncConfig>);

impl RangeFetcher for BscRangeFetcher {
    fn max_depth(&self) -> u64 {
        self.1.args.max_depth
    }
    fn hop_count(&self) -> u64 {
        self.1.args.recovery_hop_count
    }

    fn fetch<'a>(
        &'a self,
        peer: PeerId,
        start_num: u64,
        start_hash: B256,
        count: u64,
    ) -> BoxFuture<'a, Result<Vec<RangeBlock>, String>> {
        Box::pin(async move {
            let resp = crate::node::network::bsc_protocol::registry::request_blocks_by_range_with_failover(
                peer,
                reth_eth_wire::BlockHashNumber { number: start_num, hash: start_hash },
                count,
                self.1.args.recovery_timeout,
                usize::from(self.1.args.recovery_peer_attempts),
                self.1.args.recovery_fallback_delay,
                &self.0,
            )
            .await?;
            Ok(resp.blocks)
        })
    }
}

/// Near-head missing parents use the same single-block downloader as hash
/// announcements; older cursors retain the configured range batch strategy.
pub(crate) struct ParentRangeFetcher {
    pub range: BscRangeFetcher,
    pub eth_peer: PeerId,
    pub single_block_floor: Option<u64>,
}

impl RangeFetcher for ParentRangeFetcher {
    fn max_depth(&self) -> u64 {
        self.range.max_depth()
    }
    fn hop_count(&self) -> u64 {
        self.range.hop_count()
    }
    fn fetch<'a>(
        &'a self,
        peer: PeerId,
        start_num: u64,
        start_hash: B256,
        count: u64,
    ) -> BoxFuture<'a, Result<Vec<RangeBlock>, String>> {
        if self.single_block_floor.is_some_and(|floor| start_num >= floor) {
            let download = self.range.1.downloader.download(
                reth_eth_wire::BlockHashNumber { hash: start_hash, number: start_num },
                self.eth_peer,
                false,
                self.range.0.clone(),
                self.range.1.args,
            );
            return Box::pin(async move {
                let (block, _) = download.await.map_err(|error| format!("{error:#}"))?;
                if block.header.number != start_num || block.header.hash_slow() != start_hash {
                    return Err("shared parent download target mismatch".into());
                }
                Ok(vec![block])
            });
        }
        self.range.fetch(peer, start_num, start_hash, count)
    }
}

/// Outcome classification from `discover_fork_blocks`.
#[derive(Debug)]
pub enum DiscoveryOutcome {
    /// Peer's head hash (or a prefix of its chain) is already present in our
    /// local provider. No Phase-2 import is required, but Phase 3 (FCU) still
    /// runs in the caller so engine-tree can re-evaluate the chain.
    Shortcircuit,
    /// Fetched fork blocks up to but not including the common ancestor; the
    /// caller must import them oldest-first and then FCU.
    AncestorFound,
}

/// Result of Phase 1.
#[derive(Debug)]
pub struct Discovery {
    /// Fork blocks **newest -> oldest**. Empty on `Shortcircuit`.
    pub fork_blocks: Vec<RangeBlock>,
    pub outcome: DiscoveryOutcome,
}

/// Walk backwards from `(start_num, start_hash)` via `parent_hash`-walked
/// `GetBlocksByRange` hops until a local-chain match is found or
/// the fetcher's configured maximum depth is exhausted.
///
/// The starting cursor is the *first block we want to learn about*, not
/// necessarily the announced head: the parent-start path (`on_new_block`)
/// passes `parent_hash` here while the legacy path (`on_new_block_hashes`)
/// passes the announced head itself.
pub async fn discover_fork_blocks<
    P: BlockHashReader + HeaderProvider<Header = alloy_consensus::Header>,
>(
    peer: PeerId,
    start_hash: B256,
    start_num: u64,
    provider: &P,
    fetcher: &dyn RangeFetcher,
    progress: &dyn ProgressSink,
) -> Result<Discovery, ForkRecoverError> {
    discover_fork_blocks_after(peer, start_hash, start_num, provider, fetcher, progress, None).await
}

async fn discover_fork_blocks_after<
    P: BlockHashReader + HeaderProvider<Header = alloy_consensus::Header>,
>(
    peer: PeerId,
    start_hash: B256,
    start_num: u64,
    provider: &P,
    fetcher: &dyn RangeFetcher,
    progress: &dyn ProgressSink,
    validated_ancestor: Option<&alloy_consensus::Header>,
) -> Result<Discovery, ForkRecoverError> {
    let mut fork_blocks: Vec<RangeBlock> = Vec::new();
    let mut cursor_num = start_num;
    let mut cursor_hash = start_hash;
    let mut walked: u64 = 0;

    loop {
        // Only executed canonical history or this task's exact payload-validated
        // checkpoint can terminate discovery. A side-chain header alone is insufficient.
        let cursor_is_local = if let Some(ancestor) = validated_ancestor {
            // Continue on this exact validated branch, even if the provider
            // cannot see it. Never substitute a canonical/side-chain hit.
            if cursor_num <= ancestor.number {
                let expected = ancestor.hash_slow();
                if cursor_num != ancestor.number || cursor_hash != expected {
                    return Err(ForkRecoverError::RecoveryAncestryMismatch {
                        number: cursor_num,
                        expected,
                        got_number: cursor_num,
                        got: cursor_hash,
                    });
                }
                true
            } else {
                false
            }
        } else {
            provider.block_hash(cursor_num)? == Some(cursor_hash)
        };
        if cursor_is_local {
            let outcome = if fork_blocks.is_empty() {
                DiscoveryOutcome::Shortcircuit
            } else {
                DiscoveryOutcome::AncestorFound
            };
            return Ok(Discovery { fork_blocks, outcome });
        }

        let max_depth = fetcher.max_depth();
        if walked >= max_depth {
            return Err(ForkRecoverError::ForkTooDeep { max_depth });
        }

        let remaining = max_depth - walked;
        let mut count = fetcher.hop_count().min(remaining);
        if let Some(ancestor) = validated_ancestor {
            count = count.min(cursor_num - ancestor.number);
        }

        let request = fetcher.fetch(peer, cursor_num, cursor_hash, count);
        tokio::pin!(request);
        let result = loop {
            tokio::select! {
                result = &mut request => break result,
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    if validated_ancestor.is_none() && provider.block_hash(cursor_num)? == Some(cursor_hash) {
                        tracing::info!(target: "bsc::fork_recover", cursor_num, %cursor_hash,
                            "Local canonical progress canceled pending ancestor request");
                        return Ok(Discovery { fork_blocks, outcome: DiscoveryOutcome::Shortcircuit });
                    }
                }
            }
        };
        // Another importer may have completed at the same instant as a timeout/error.
        if validated_ancestor.is_none() && provider.block_hash(cursor_num)? == Some(cursor_hash) {
            return Ok(Discovery { fork_blocks, outcome: DiscoveryOutcome::Shortcircuit });
        }
        let resp = result.map_err(ForkRecoverError::FetchFailed)?;
        if resp.is_empty() {
            return Err(ForkRecoverError::EmptyResponse { num: cursor_num, hash: cursor_hash });
        }
        // A hop came back: this walk is alive, however deep it still has to go.
        progress.record_progress();

        // Check the discovery boundary as well as the production fetcher: every response must
        // follow the requested cursor before any locally known ancestor can end the walk.
        if resp.len() as u64 > count {
            return Err(ForkRecoverError::FetchFailed("oversized recovery range".into()));
        }
        let mut found_ancestor = false;
        for block in &resp {
            let got = block.header.hash_slow();
            if block.header.number != cursor_num || got != cursor_hash {
                return Err(ForkRecoverError::RecoveryAncestryMismatch {
                    number: cursor_num,
                    expected: cursor_hash,
                    got_number: block.header.number,
                    got,
                });
            }
            cursor_hash = block.header.parent_hash;
            cursor_num = cursor_num.saturating_sub(1);
            if validated_ancestor.is_none() &&
                provider.block_hash(block.header.number)? == Some(got)
            {
                found_ancestor = true;
                break;
            }
            fork_blocks.push(block.clone());
        }
        if found_ancestor {
            return Ok(Discovery { fork_blocks, outcome: DiscoveryOutcome::AncestorFound });
        }

        walked += resp.len() as u64;
    }
}

/// Checks the validated recovery range before opening any historical execution state.
/// A fork may build on the finalized block, but cannot replace it or an older block.
fn ensure_fork_above_finalized(
    fork_blocks: &[RangeBlock],
    finalized: u64,
) -> Result<(), ForkRecoverError> {
    let Some(oldest) = fork_blocks.last() else {
        return Ok(());
    };
    let base = oldest.header.number.saturating_sub(1);
    if base < finalized {
        return Err(ForkRecoverError::BelowFinalized { base, finalized });
    }
    Ok(())
}

/// Inputs to [`recover_ancestors`]. The discovery start and FCU target are
/// kept separate so callers with the full block payload (`on_new_block`) can
/// start the backward walk from `parent_hash` — avoiding BSC's
/// broadcast-before-commit race — while still flipping canonical to the
/// announced head. Construct via [`RecoverTarget::single_pair`] or
/// [`RecoverTarget::from_parent`].
#[derive(Debug, Clone)]
pub struct RecoverTarget {
    /// Cursor for the backward walk. Parent of the announced block on the
    /// `on_new_block` path; the head itself on header-only paths.
    pub fetch_start_hash: B256,
    /// Block number paired with `fetch_start_hash`.
    pub fetch_start_num: u64,
    /// Block we want canonical at the end of recovery.
    pub fcu_target_hash: B256,
    /// Block number paired with `fcu_target_hash`.
    pub fcu_target_num: u64,
    /// Header for the FCU target. `Some` when the caller already has it
    /// decoded — lets Phase 3 skip a `provider.header(fcu_target_hash)` lookup
    /// that may miss a block engine-tree just unbuffered but hasn't persisted.
    /// `None` falls back to phase-2 tail / provider.
    pub fcu_target_header: Option<alloy_consensus::Header>,
    /// Previously payload-validated cursor on this recovery branch. It can
    /// remain absent from the provider while losing Parlia fork choice.
    validated_ancestor: Option<alloy_consensus::Header>,
}

impl RecoverTarget {
    /// Fetch from and FCU to the same `(hash, num)`. Used by header-only
    /// paths (`on_new_block_hashes`) where we can't compute `parent_hash`;
    /// stays exposed to a small broadcast-before-commit race window.
    pub fn single_pair(hash: B256, num: u64) -> Self {
        Self {
            fetch_start_hash: hash,
            fetch_start_num: num,
            fcu_target_hash: hash,
            fcu_target_num: num,
            fcu_target_header: None,
            validated_ancestor: None,
        }
    }

    /// Fetch from `(parent_hash, parent_num)`, FCU to `(target_hash,
    /// target_num)`. Used by `on_new_block` to dodge the broadcast-before-
    /// commit race: `parent_hash` is always committed on the source peer
    /// (since `target` was built on top of it).
    ///
    /// Caller must already have called `engine.new_payload(target)` so the
    /// block is buffered in engine-tree; Phase 2's parent import unbuffers
    /// and imports it via `try_connect_buffered_blocks`.
    pub fn from_parent(
        parent_hash: B256,
        parent_num: u64,
        target_hash: B256,
        target_num: u64,
        target_header: alloy_consensus::Header,
    ) -> Self {
        Self {
            fetch_start_hash: parent_hash,
            fetch_start_num: parent_num,
            fcu_target_hash: target_hash,
            fcu_target_num: target_num,
            fcu_target_header: Some(target_header),
            validated_ancestor: None,
        }
    }
}

/// Three-phase ancestor-aware recovery:
///
/// 1. `discover_fork_blocks` walks back from `target.fetch_start_*` to the common ancestor.
/// 2. Imports fork blocks oldest → newest via `engine.new_payload`, awaiting `Valid` then
///    `fork_choice_updated` on each before submitting the next.
/// 3. `fork_choice_updated` for `target.fcu_target_*` so engine-tree re-evaluates canonical
///    selection.
///
/// See [`RecoverTarget`] for the parent-start vs single-pair design.
pub async fn recover_ancestors<P>(
    peer: PeerId,
    target: RecoverTarget,
    provider: P,
    engine: ConsensusEngineHandle<BscPayloadTypes>,
    forkchoice_engine: BscForkChoiceEngine<P>,
    fetcher: &dyn RangeFetcher,
    progress: &dyn ProgressSink,
) -> Result<alloy_consensus::Header, ForkRecoverError>
where
    P: BlockHashReader
        + BlockNumReader
        + HeaderProvider<Header = alloy_consensus::Header>
        + Clone
        + Send
        + Sync
        + 'static,
{
    let RecoverTarget {
        fetch_start_hash,
        fetch_start_num,
        fcu_target_hash,
        fcu_target_num,
        fcu_target_header,
        validated_ancestor,
    } = target;

    tracing::info!(
        target: "bsc::fork_recover",
        %peer,
        %fetch_start_hash,
        fetch_start_num,
        %fcu_target_hash,
        fcu_target_num,
        "Starting fork recovery"
    );

    // ---- Phase 1 ----
    let discovery = discover_fork_blocks_after(
        peer,
        fetch_start_hash,
        fetch_start_num,
        &provider,
        fetcher,
        progress,
        validated_ancestor.as_ref(),
    )
    .await?;
    tracing::debug!(
        target: "bsc::fork_recover",
        %peer,
        %fetch_start_hash,
        fetch_start_num,
        %fcu_target_hash,
        fcu_target_num,
        fork_blocks = discovery.fork_blocks.len(),
        outcome = ?discovery.outcome,
        "Phase 1 complete"
    );

    import_discovered_header(
        RecoverTarget {
            fetch_start_hash,
            fetch_start_num,
            fcu_target_hash,
            fcu_target_num,
            fcu_target_header,
            validated_ancestor,
        },
        discovery,
        provider,
        engine,
        forkchoice_engine,
        progress,
    )
    .await
}

/// Import an already hash-linked ancestor walk through the ordinary recovery/fork-choice path.
/// Startup callers authenticate its common ancestor against executed and finalized history first.
pub(crate) async fn import_discovered<P>(
    target: RecoverTarget,
    discovery: Discovery,
    provider: P,
    engine: ConsensusEngineHandle<BscPayloadTypes>,
    forkchoice_engine: BscForkChoiceEngine<P>,
    progress: &dyn ProgressSink,
) -> Result<(), ForkRecoverError>
where
    P: BlockHashReader
        + BlockNumReader
        + HeaderProvider<Header = alloy_consensus::Header>
        + Clone
        + Send
        + Sync
        + 'static,
{
    import_discovered_header(target, discovery, provider, engine, forkchoice_engine, progress)
        .await
        .map(|_| ())
}

pub(crate) async fn import_discovered_header<P>(
    target: RecoverTarget,
    discovery: Discovery,
    provider: P,
    engine: ConsensusEngineHandle<BscPayloadTypes>,
    forkchoice_engine: BscForkChoiceEngine<P>,
    progress: &dyn ProgressSink,
) -> Result<alloy_consensus::Header, ForkRecoverError>
where
    P: BlockHashReader
        + BlockNumReader
        + HeaderProvider<Header = alloy_consensus::Header>
        + Clone
        + Send
        + Sync
        + 'static,
{
    let RecoverTarget { fcu_target_hash, fcu_target_num, fcu_target_header, .. } = target;
    // Finality can advance during discovery. After Plato, require the current finalized
    // height before submitting any fork blocks. An empty range skips straight to fork choice.
    let local_tip = provider.best_block_number()?;
    if !discovery.fork_blocks.is_empty() &&
        forkchoice_engine.chain_spec().is_plato_active_at_block(local_tip)
    {
        let finalized = forkchoice_engine
            .finalized_number_at_head(local_tip)?
            .ok_or(ForkRecoverError::FinalityUnavailable { head: local_tip })?;
        ensure_fork_above_finalized(&discovery.fork_blocks, finalized)?;
    }
    // ---- Phase 2: import oldest → newest via new_payload ----
    let mut to_import = discovery.fork_blocks;
    to_import.reverse();
    // Highest block the engine accepted this attempt. On a halt it becomes the
    // FCU target so the work already done is committed rather than discarded —
    // without this every attempt re-imports the same prefix and the canonical
    // tip never moves (bnb-chain/reth-bsc#456).
    let mut last_valid: Option<alloy_consensus::Header> = None;
    let mut halted_at: Option<u64> = None;
    for block in to_import {
        let header = block.header.clone();
        let block_hash = header.hash_slow();
        let block_num = header.number;
        let sealed = block.block.seal_unchecked(block_hash);
        let payload = BscPayloadTypes::block_to_payload(sealed, block.bal);

        match super::future_payload::submit(&engine, payload, &forkchoice_engine.future_payloads)
            .await
        {
            Ok(status) => match status.status {
                PayloadStatusEnum::Valid => {
                    tracing::debug!(
                        target: "bsc::fork_recover",
                        %block_hash,
                        block_num,
                        "Fork block imported Valid"
                    );
                    // An accepted block is unambiguous progress.
                    progress.record_progress();

                    match forkchoice_engine.update_forkchoice(&header).await {
                        Ok(()) => {
                            progress.record_progress();
                        }
                        Err(err) => {
                            tracing::warn!(
                                target: "bsc::fork_recover",
                                %block_hash,
                                block_num,
                                error = %err,
                                "fork_choice_updated returned error mid-recovery"
                            );
                        }
                    }

                    last_valid = Some(header);
                }
                PayloadStatusEnum::Invalid { validation_error } => {
                    return Err(ForkRecoverError::ImportInvalid {
                        num: block_num,
                        reason: validation_error,
                    });
                }
                PayloadStatusEnum::Syncing => {
                    // The engine wants ancestors we did not reach. Stop here and
                    // commit what was accepted; see `ImportHalted`.
                    tracing::info!(
                        target: "bsc::fork_recover",
                        %block_hash,
                        block_num,
                        committed = ?last_valid.as_ref().map(|h| h.number),
                        "Fork recovery halted; committing partial progress"
                    );
                    halted_at = Some(block_num);
                    break;
                }
                other => {
                    return Err(ForkRecoverError::EngineCall(format!(
                        "unexpected new_payload status {other:?}"
                    )));
                }
            },
            Err(err) => {
                return Err(ForkRecoverError::EngineCall(err.to_string()));
            }
        }
    }

    // ---- Phase 3: FCU so engine-tree re-evaluates canonical head ----
    //
    // On a halt the target is the highest block the engine accepted, not the
    // announced head we never reached. That FCU is exactly as safe as the
    // success-path one: the engine returned Valid for this block moments ago.
    if let Some(num) = halted_at {
        let Some(head_header) = last_valid else {
            // Nothing was accepted, so there is no progress to commit — the
            // walk needs to start deeper. Report and let the caller back off.
            return Err(ForkRecoverError::ImportHalted { num, committed: None });
        };
        let committed = head_header.number;
        if let Err(err) = forkchoice_engine.update_forkchoice(&head_header).await {
            tracing::warn!(
                target: "bsc::fork_recover",
                committed,
                error = %err,
                "fork_choice_updated returned error after partial recovery"
            );
        }
        return Err(ForkRecoverError::ImportHalted { num, committed: Some(committed) });
    }

    let head_header = resolve_fcu_head_header(
        &provider,
        fcu_target_hash,
        fcu_target_header.as_ref(),
        last_valid.as_ref(),
    )?;

    if let Err(err) = forkchoice_engine.update_forkchoice(&head_header).await {
        // FCU failure is recoverable (engine-tree may retry on next import);
        // surface at warn level to match `service.rs` convention.
        tracing::warn!(
            target: "bsc::fork_recover",
            %fcu_target_hash,
            error = %err,
            "fork_choice_updated returned error after recovery"
        );
    } else {
        tracing::info!(
            target: "bsc::fork_recover",
            %fcu_target_hash,
            fcu_target_num,
            "Fork recovery FCU succeeded"
        );
    }

    Ok(head_header)
}

/// Resolve the FCU target header in priority order:
///
/// 1. Caller override (`fcu_target_header`) — used by `on_new_block` to skip a provider lookup for
///    a block engine-tree just unbuffered.
/// 2. Phase-2 tail iff its hash equals `fcu_target_hash` — single-pair callers; sidesteps the qanet
///    livelock where the DB-backed provider misses freshly-imported blocks.
/// 3. Provider — Shortcircuit path or last resort; missing → `HeadHeaderMissing`.
fn resolve_fcu_head_header<P>(
    provider: &P,
    fcu_target_hash: B256,
    fcu_target_header: Option<&alloy_consensus::Header>,
    phase_2_tail: Option<&alloy_consensus::Header>,
) -> Result<alloy_consensus::Header, ForkRecoverError>
where
    P: HeaderProvider<Header = alloy_consensus::Header>,
{
    // 1. Override. Hard-fail on hash mismatch: silently accepting a forged
    // header would flip canonical to the wrong head.
    if let Some(h) = fcu_target_header {
        let got = h.hash_slow();
        if got != fcu_target_hash {
            return Err(ForkRecoverError::FcuTargetHeaderMismatch {
                expected: fcu_target_hash,
                got,
            });
        }
        return Ok(h.clone());
    }

    // 2. Phase-2 tail iff it equals the FCU target.
    if let Some(last) = phase_2_tail {
        if last.hash_slow() == fcu_target_hash {
            return Ok(last.clone());
        }
    }

    // 3. Provider.
    provider
        .header(fcu_target_hash)?
        .ok_or(ForkRecoverError::HeadHeaderMissing { hash: fcu_target_hash })
}

/// Bounded LRU of recently-failed recovery heads with per-entry deadlines.
///
/// `is_cooling` returns true only for entries whose deadline has not yet
/// expired. Expired entries are lazily removed on access. Capacity eviction
/// is handled by the underlying `schnellru::LruMap` and matches the
/// `BODY_CACHE` / `RecoveringHeads` pattern elsewhere in the codebase.
#[derive(Clone)]
pub struct FailedHeadsCooler {
    inner: Arc<Mutex<schnellru::LruMap<B256, std::time::Instant, schnellru::ByLength>>>,
    cooldown: Duration,
}

impl FailedHeadsCooler {
    pub fn new(capacity: u32, cooldown: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(schnellru::LruMap::new(schnellru::ByLength::new(capacity)))),
            cooldown,
        }
    }

    pub fn mark_failed(&self, head: B256) {
        let mut g = self.inner.lock();
        g.insert(head, std::time::Instant::now() + self.cooldown);
    }

    pub fn is_cooling(&self, head: &B256) -> bool {
        let mut g = self.inner.lock();
        match g.get(head).copied() {
            None => false,
            Some(deadline) if std::time::Instant::now() >= deadline => {
                g.remove(head);
                false
            }
            Some(_) => true,
        }
    }
}

/// Factory matching the shape of `new_recovering_heads`.
pub fn new_failed_heads_cooler(capacity: u32) -> FailedHeadsCooler {
    FailedHeadsCooler::new(capacity, FAILED_HEAD_COOLDOWN)
}

/// Admission gate bounding how many ancestor recoveries run concurrently.
///
/// Every recovery walks back to the common ancestor, which while we are behind
/// is the local canonical tip. Two recoveries spawned seconds apart therefore
/// cover near-identical ranges — they differ only in the handful of blocks at
/// their heads. Without this gate one recovery is spawned per announced head
/// (~2/s on BSC), each replaying the whole range: `O(in_flight × depth)`
/// payload submissions for `O(depth)` of useful work, with `in_flight` growing
/// as the node falls further behind. See bnb-chain/reth-bsc#456.
///
/// The default cap is [`MAX_CONCURRENT_RECOVERIES`]; runtime uses max-recoveries.
/// Strict single-flight bounds duplicated work perfectly, but it also removes
/// the redundancy the old storm provided by accident: with one slot and
/// `resolve_bsc_peer_static` always choosing the same peer, a single
/// unresponsive peer stalls all catch-up until the staleness valve fires. A
/// small cap keeps duplicated work at a constant factor while leaving spare
/// capacity for a walk that makes progress when another is stuck.
#[derive(Clone, Debug)]
pub struct RecoveryGate {
    inner: Arc<Mutex<GateState>>,
    idle_timeout: Duration,
    capacity: usize,
    /// Shared time origin for the millisecond stamps in [`InFlight`], so every
    /// clone and every permit measures progress against the same clock.
    epoch: std::time::Instant,
}

#[derive(Debug, Default)]
struct GateState {
    /// Monotonic permit id, so a permit dropped after its slot was reclaimed
    /// cannot evict a live holder.
    next_generation: u64,
    in_flight: Vec<InFlight>,
}

#[derive(Debug)]
struct InFlight {
    generation: u64,
    head_num: u64,
    /// Milliseconds since the gate epoch at the recovery's last reported
    /// progress. Shared with the permit, which stamps it as work completes.
    last_progress: Arc<std::sync::atomic::AtomicU64>,
}

impl RecoveryGate {
    pub fn new(capacity: usize, idle_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(GateState::default())),
            idle_timeout,
            capacity,
            epoch: std::time::Instant::now(),
        }
    }

    /// A handle onto the same slots with a different idle threshold.
    /// Test-only: production receives its idle threshold from the per-node config.
    #[cfg(test)]
    fn with_idle_timeout(&self, idle_timeout: Duration) -> Self {
        Self { inner: self.inner.clone(), idle_timeout, capacity: self.capacity, epoch: self.epoch }
    }

    fn now_millis(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Claim a recovery slot for `head_num`. `Err` means every slot is taken by
    /// a live recovery — the head number of the oldest is returned for logging,
    /// and this announcement should be dropped, since the in-flight walks
    /// already cover its range.
    pub fn try_acquire(&self, head_num: u64) -> Result<RecoveryPermit, u64> {
        let now = self.now_millis();
        let idle_ms = self.idle_timeout.as_millis() as u64;
        let mut state = self.inner.lock();

        // Reclaim slots from recoveries that have gone silent. Silence, not
        // age: a deep walk over slow peers is slow but keeps reporting, and
        // reclaiming its slot would let concurrency grow past `capacity`
        // precisely when the gap is largest.
        state.in_flight.retain(|f| {
            let last = f.last_progress.load(std::sync::atomic::Ordering::Relaxed);
            now.saturating_sub(last) < idle_ms
        });

        if state.in_flight.len() >= self.capacity {
            let oldest = state.in_flight.iter().map(|f| f.head_num).min().unwrap_or(head_num);
            return Err(oldest);
        }

        state.next_generation += 1;
        let generation = state.next_generation;
        let last_progress = Arc::new(std::sync::atomic::AtomicU64::new(now));
        state.in_flight.push(InFlight {
            generation,
            head_num,
            last_progress: last_progress.clone(),
        });
        Ok(RecoveryPermit { gate: self.clone(), generation, last_progress })
    }
}

/// Reports that a recovery is still making progress, so its slot is not
/// reclaimed as wedged. Implemented by [`RecoveryPermit`]; `()` is the no-op
/// used by callers that hold no slot.
pub trait ProgressSink: Send + Sync {
    fn record_progress(&self);
}

impl ProgressSink for () {
    fn record_progress(&self) {}
}

/// RAII slot holder. Releasing on drop covers early return and task panic.
#[derive(Debug)]
pub struct RecoveryPermit {
    gate: RecoveryGate,
    generation: u64,
    last_progress: Arc<std::sync::atomic::AtomicU64>,
}

impl ProgressSink for RecoveryPermit {
    fn record_progress(&self) {
        self.last_progress.store(self.gate.now_millis(), std::sync::atomic::Ordering::Relaxed);
    }
}

impl Drop for RecoveryPermit {
    fn drop(&mut self) {
        // Match on generation, not position: a permit whose slot was already
        // reclaimed as idle must not evict whoever took the slot after it.
        let mut state = self.gate.inner.lock();
        state.in_flight.retain(|f| f.generation != self.generation);
    }
}

/// Factory matching the shape of `new_recovering_heads`.
pub fn new_recovery_gate() -> RecoveryGate {
    RecoveryGate::new(MAX_CONCURRENT_RECOVERIES, RECOVERY_IDLE_TIMEOUT)
}

/// RAII guard that removes a head hash from the dedup cache on drop, even on
/// task panic or early return.
pub struct RecoveringHeadGuard {
    hash: B256,
    set: Arc<Mutex<LruCache<B256>>>,
}

impl RecoveringHeadGuard {
    pub fn new(hash: B256, set: Arc<Mutex<LruCache<B256>>>) -> Self {
        Self { hash, set }
    }
}

impl Drop for RecoveringHeadGuard {
    fn drop(&mut self) {
        self.set.lock().remove(&self.hash);
    }
}

/// Shared dedup set — one entry per in-flight recovery.
pub type RecoveringHeads = Arc<Mutex<LruCache<B256>>>;

/// Convenience constructor matching `LRU_PROCESSED_BLOCKS_SIZE` cap.
pub fn new_recovering_heads(cap: u32) -> RecoveringHeads {
    Arc::new(Mutex::new(LruCache::new(cap)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use alloy_primitives::B256;
    use reth_primitives_traits::AlloyBlockHeader;
    use reth_provider::{BlockHashReader, HeaderProvider, ProviderError};
    use std::{
        collections::HashMap,
        future::Future,
        sync::{Arc, Mutex},
    };

    use crate::{BscBlock, BscBlockBody};

    // ---------- Fake provider ----------
    #[derive(Clone, Default)]
    struct FakeProvider {
        canonical_by_num: HashMap<u64, B256>, // number -> canonical hash
        headers_by_hash: HashMap<B256, Header>, // every known header (canonical + side)
        td_by_hash: HashMap<B256, alloy_primitives::U256>,
    }

    impl FakeProvider {
        fn insert_canonical(&mut self, header: Header) {
            let hash = header.hash_slow();
            self.td_by_hash.entry(hash).or_insert(alloy_primitives::U256::from(header.number));
            self.canonical_by_num.insert(header.number, hash);
            self.headers_by_hash.insert(hash, header);
        }
        fn insert_side(&mut self, header: Header) {
            let hash = header.hash_slow();
            self.headers_by_hash.insert(hash, header);
        }
    }

    impl BlockHashReader for FakeProvider {
        fn block_hash(&self, number: u64) -> Result<Option<B256>, ProviderError> {
            Ok(self.canonical_by_num.get(&number).copied())
        }
        fn canonical_hashes_range(
            &self,
            _start: u64,
            _end: u64,
        ) -> Result<Vec<B256>, ProviderError> {
            Ok(vec![])
        }
    }

    impl HeaderProvider for FakeProvider {
        type Header = Header;
        fn header(&self, block_hash: B256) -> Result<Option<Self::Header>, ProviderError> {
            Ok(self.headers_by_hash.get(&block_hash).cloned())
        }
        fn header_by_number(&self, num: u64) -> Result<Option<Self::Header>, ProviderError> {
            Ok(self.canonical_by_num.get(&num).and_then(|h| self.headers_by_hash.get(h).cloned()))
        }
        fn header_td(&self, hash: &B256) -> Result<Option<alloy_primitives::U256>, ProviderError> {
            Ok(self.td_by_hash.get(hash).copied())
        }
        fn header_td_by_number(
            &self,
            number: u64,
        ) -> Result<Option<alloy_primitives::U256>, ProviderError> {
            Ok(self
                .canonical_by_num
                .get(&number)
                .and_then(|hash| self.td_by_hash.get(hash).copied()))
        }
        fn headers_range(
            &self,
            _range: impl core::ops::RangeBounds<u64>,
        ) -> Result<Vec<Self::Header>, ProviderError> {
            Ok(vec![])
        }
        fn sealed_header(
            &self,
            _number: u64,
        ) -> Result<Option<reth_primitives_traits::SealedHeader<Self::Header>>, ProviderError>
        {
            Ok(None)
        }
        fn sealed_headers_while(
            &self,
            _range: impl core::ops::RangeBounds<u64>,
            _predicate: impl FnMut(&reth_primitives_traits::SealedHeader<Self::Header>) -> bool,
        ) -> Result<Vec<reth_primitives_traits::SealedHeader<Self::Header>>, ProviderError>
        {
            Ok(vec![])
        }
    }

    // ---------- Fake fetcher ----------
    /// Script-driven fetcher: returns one canned response per call, recording
    /// the requested `(start_num, start_hash, count)` tuples for assertions.
    struct ScriptedFetcher {
        responses: Mutex<Vec<Result<Vec<RangeBlock>, String>>>,
        requests: Mutex<Vec<(u64, B256, u64)>>,
    }

    impl ScriptedFetcher {
        fn new(responses: Vec<Result<Vec<RangeBlock>, String>>) -> Arc<Self> {
            Arc::new(Self { responses: Mutex::new(responses), requests: Mutex::new(vec![]) })
        }

        fn calls(&self) -> Vec<(u64, B256, u64)> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl RangeFetcher for ScriptedFetcher {
        fn fetch<'a>(
            &'a self,
            _peer: PeerId,
            start_num: u64,
            start_hash: B256,
            count: u64,
        ) -> BoxFuture<'a, Result<Vec<RangeBlock>, String>> {
            self.requests.lock().unwrap().push((start_num, start_hash, count));
            let resp = self.responses.lock().unwrap().remove(0);
            Box::pin(async move { resp })
        }
    }

    // ---------- Header & block builders ----------
    fn make_header(number: u64, parent_hash: B256, tag: u8) -> Header {
        // `tag` makes hash_slow deterministic-yet-distinguishable.
        Header {
            number,
            parent_hash,
            difficulty: alloy_primitives::U256::from(u64::from(number != 0)),
            extra_data: vec![tag].into(),
            ..Default::default()
        }
    }

    fn make_block(header: Header) -> RangeBlock {
        BscBlock { header, body: BscBlockBody::default() }.into()
    }

    /// Build a linear chain starting from `genesis_parent` of length `len`.
    /// Returns `(headers, hashes)` in ascending height order.
    fn linear_chain(
        start_num: u64,
        len: u64,
        genesis_parent: B256,
        tag: u8,
    ) -> (Vec<Header>, Vec<B256>) {
        let mut headers = Vec::new();
        let mut hashes = Vec::new();
        let mut parent = genesis_parent;
        for i in 0..len {
            let h = make_header(start_num + i, parent, tag);
            parent = h.hash_slow();
            hashes.push(parent);
            headers.push(h);
        }
        (headers, hashes)
    }

    fn fake_peer() -> PeerId {
        PeerId::from([0u8; 64])
    }

    #[tokio::test]
    async fn discover_rejects_spliced_first_walk_and_wrong_start() {
        let mut provider = FakeProvider::default();
        let (canonical, hashes) = linear_chain(0, 201, B256::ZERO, 0xC);
        for header in &canonical {
            provider.insert_canonical(header.clone());
        }
        let crafted = make_header(10_001, hashes[128], 0xD);
        let crafted_hash = crafted.hash_slow();
        for (response, number, expected, got_number, got) in [
            (
                vec![make_block(crafted.clone()), make_block(canonical[128].clone())],
                10_000,
                hashes[128],
                128,
                hashes[128],
            ),
            (vec![make_block(canonical[200].clone())], 10_001, crafted_hash, 200, hashes[200]),
        ] {
            let fetcher = ScriptedFetcher::new(vec![Ok(response)]);
            let error = discover_fork_blocks(
                fake_peer(),
                crafted_hash,
                10_001,
                &provider,
                fetcher.as_ref(),
                &(),
            )
            .await
            .unwrap_err();
            assert!(matches!(
                error,
                ForkRecoverError::RecoveryAncestryMismatch {
                    number: actual_number, expected: actual_expected,
                    got_number: actual_got_number, got: actual_got,
                } if (actual_number, actual_expected, actual_got_number, actual_got)
                    == (number, expected, got_number, got)
            ));
        }
    }

    #[tokio::test]
    async fn discover_rejects_broken_continuation_and_oversized_range() {
        let provider = FakeProvider::default();
        let (chain, hashes) = linear_chain(1, 8, B256::ZERO, 0xD);
        let first: Vec<_> = chain[4..].iter().rev().cloned().map(make_block).collect();
        let wrong = make_header(4, B256::ZERO, 0xE);
        let wrong_hash = wrong.hash_slow();
        let fetcher = ScriptedFetcher::new(vec![Ok(first), Ok(vec![make_block(wrong)])]);
        let error =
            discover_fork_blocks(fake_peer(), hashes[7], 8, &provider, fetcher.as_ref(), &())
                .await
                .unwrap_err();
        assert!(matches!(
            error,
            ForkRecoverError::RecoveryAncestryMismatch {
                number: 4, expected, got_number: 4, got,
            } if expected == hashes[3] && got == wrong_hash
        ));
        assert_eq!(fetcher.calls().len(), 2);

        let oversized = chain[3..].iter().rev().cloned().map(make_block).collect();
        let fetcher = ScriptedFetcher::new(vec![Ok(oversized)]);
        let error =
            discover_fork_blocks(fake_peer(), hashes[7], 8, &provider, fetcher.as_ref(), &())
                .await
                .unwrap_err();
        assert!(
            matches!(error, ForkRecoverError::FetchFailed(reason) if reason == "oversized recovery range")
        );
    }

    #[test]
    fn fork_base_finality_floor_allows_only_eligible_recovery() {
        let (chain, _) = linear_chain(129, 2, B256::ZERO, 0xD);
        let fork: Vec<_> = chain.into_iter().rev().map(make_block).collect();
        assert!(matches!(
            ensure_fork_above_finalized(&fork, 9_900),
            Err(ForkRecoverError::BelowFinalized { base: 128, finalized: 9_900 })
        ));
        ensure_fork_above_finalized(&fork, 128).unwrap();
        ensure_fork_above_finalized(&[], 9_900).unwrap();
    }

    // ---- Spec test #1: head already on canonical (pre-hop short-circuit) ----
    #[tokio::test]
    async fn discover_head_on_canonical_no_fetch() {
        let mut provider = FakeProvider::default();
        let (chain, hashes) = linear_chain(0, 101, B256::ZERO, 0xC);
        for h in chain {
            provider.insert_canonical(h);
        }

        let fetcher = ScriptedFetcher::new(vec![]);
        let out =
            discover_fork_blocks(fake_peer(), hashes[100], 100, &provider, fetcher.as_ref(), &())
                .await
                .unwrap();

        assert!(out.fork_blocks.is_empty(), "no blocks to import");
        assert!(matches!(out.outcome, DiscoveryOutcome::Shortcircuit));
        assert_eq!(fetcher.calls().len(), 0, "no network fetch should happen");
    }

    // ---- Spec test #2: simple linear-ahead, one hop, one extra pre-hop check ----
    #[tokio::test]
    async fn discover_linear_ahead_one_hop() {
        let mut provider = FakeProvider::default();
        let (local, local_hashes) = linear_chain(0, 101, B256::ZERO, 0xC); // canonical 0..=100
        for h in &local {
            provider.insert_canonical(h.clone());
        }

        // Peer extends with blocks 101..=104 parented on 100.
        let (peer_ext, _peer_hashes) = linear_chain(101, 4, local_hashes[100], 0xC);
        let hop1: Vec<RangeBlock> = peer_ext.iter().cloned().rev().map(make_block).collect();
        let fetcher = ScriptedFetcher::new(vec![Ok(hop1)]);

        let head_hash = peer_ext.last().unwrap().hash_slow();
        let out =
            discover_fork_blocks(fake_peer(), head_hash, 104, &provider, fetcher.as_ref(), &())
                .await
                .unwrap();

        assert!(matches!(out.outcome, DiscoveryOutcome::AncestorFound));
        // Ascending-hash list after reverse; we assert on numbers for clarity.
        let nums: Vec<u64> = out.fork_blocks.iter().map(|b| b.header.number).collect();
        assert_eq!(nums, vec![104, 103, 102, 101], "newest→oldest");
        assert_eq!(fetcher.calls().len(), 1);
        assert_eq!(fetcher.calls()[0], (104, head_hash, FORK_RECOVER_HOP_COUNT));
    }

    // ---- Spec test #3: short fork within two hops (divergence at 95, depth 7) ----
    #[tokio::test]
    async fn discover_short_fork_two_hops() {
        let mut provider = FakeProvider::default();

        // Shared 0..=95
        let (shared, shared_hashes) = linear_chain(0, 96, B256::ZERO, 0xC);
        for h in &shared {
            provider.insert_canonical(h.clone());
        }
        let ancestor_hash = shared_hashes[95];

        // Local fork X: 96X..=100X
        let (local_x, _) = linear_chain(96, 5, ancestor_hash, 0xA);
        for h in &local_x {
            provider.insert_canonical(h.clone());
        }

        // Peer fork Y: 96Y..=102Y
        let (peer_y, peer_y_hashes) = linear_chain(96, 7, ancestor_hash, 0xB);

        // Hop 1: server returns [102Y, 101Y, 100Y, 99Y] (newest→oldest).
        let hop1: Vec<RangeBlock> = peer_y[3..=6].iter().cloned().rev().map(make_block).collect();
        // Hop 2: server returns [98Y, 97Y, 96Y, 95_shared].
        let mut hop2: Vec<RangeBlock> =
            peer_y[0..=2].iter().cloned().rev().map(make_block).collect();
        hop2.push(make_block(shared[95].clone()));
        let fetcher = ScriptedFetcher::new(vec![Ok(hop1), Ok(hop2)]);

        let out = discover_fork_blocks(
            fake_peer(),
            peer_y_hashes[6],
            102,
            &provider,
            fetcher.as_ref(),
            &(),
        )
        .await
        .unwrap();

        assert!(matches!(out.outcome, DiscoveryOutcome::AncestorFound));
        let nums: Vec<u64> = out.fork_blocks.iter().map(|b| b.header.number).collect();
        assert_eq!(nums, vec![102, 101, 100, 99, 98, 97, 96]);
        assert_eq!(fetcher.calls().len(), 2);
        assert_eq!(fetcher.calls()[0].0, 102);
        assert_eq!(fetcher.calls()[1].0, 98, "second hop starts at 99Y.parent_hash num = 98");
    }

    // ---- Spec test #6: fork too deep (depth MAX_FORK_DEPTH + 1 → ForkTooDeep) ----
    #[tokio::test]
    async fn discover_fork_too_deep() {
        let mut provider = FakeProvider::default();
        let (shared, shared_hashes) = linear_chain(0, 1, B256::ZERO, 0xC);
        for h in &shared {
            provider.insert_canonical(h.clone());
        }

        // Peer chain: genesis + (MAX_FORK_DEPTH + FORK_RECOVER_HOP_COUNT) fork
        // blocks. None match canonical (which only has block 0).
        let peer_len = MAX_FORK_DEPTH + FORK_RECOVER_HOP_COUNT;
        let (peer, peer_hashes) = linear_chain(1, peer_len, shared_hashes[0], 0xB);

        // Script: return FORK_RECOVER_HOP_COUNT fork blocks per hop; after
        // `MAX_FORK_DEPTH / FORK_RECOVER_HOP_COUNT` hops, `walked ==
        // MAX_FORK_DEPTH`, so the next iteration's pre-hop check trips
        // ForkTooDeep.
        //
        // `peer` is indexed `0..=peer_len-1` with peer[idx] at height idx+1.
        // For hop `i` (0-indexed), the top height served is
        // `peer_len - FORK_RECOVER_HOP_COUNT * i` and the response covers
        // heights `(top - FORK_RECOVER_HOP_COUNT + 1)..=top` newest→oldest.
        let hops = (MAX_FORK_DEPTH / FORK_RECOVER_HOP_COUNT) as usize;
        let hop = FORK_RECOVER_HOP_COUNT as usize;
        let peer_len_usize = peer_len as usize;
        let mut responses: Vec<Result<Vec<RangeBlock>, String>> = Vec::new();
        for i in 0..hops {
            let top_height = peer_len_usize - hop * i;
            let slice: Vec<RangeBlock> = peer[(top_height - hop)..=(top_height - 1)]
                .iter()
                .cloned()
                .rev()
                .map(make_block)
                .collect();
            responses.push(Ok(slice));
        }
        let fetcher = ScriptedFetcher::new(responses);

        let err = discover_fork_blocks(
            fake_peer(),
            peer_hashes[peer_len_usize - 1],
            peer_len,
            &provider,
            fetcher.as_ref(),
            &(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ForkRecoverError::ForkTooDeep { max_depth: MAX_FORK_DEPTH }));
        assert_eq!(fetcher.calls().len(), hops);
    }

    // A side-chain header alone cannot establish executed ancestry.
    #[tokio::test]
    async fn discover_head_side_chain_requires_payload_validation() {
        let mut provider = FakeProvider::default();
        let (shared, shared_hashes) = linear_chain(0, 96, B256::ZERO, 0xC);
        for h in &shared {
            provider.insert_canonical(h.clone());
        }
        // Insert a side-chain block at 96 (not canonical).
        let side_96 = make_header(96, shared_hashes[95], 0xB);
        let side_hash = side_96.hash_slow();
        provider.insert_side(side_96.clone());

        let fetcher = ScriptedFetcher::new(vec![Ok(vec![make_block(side_96)])]);
        let out =
            discover_fork_blocks(fake_peer(), side_hash, 96, &provider, fetcher.as_ref(), &())
                .await
                .unwrap();
        assert!(matches!(out.outcome, DiscoveryOutcome::AncestorFound));
        assert_eq!(out.fork_blocks.len(), 1);
        assert_eq!(fetcher.calls().len(), 1);
    }

    // ---- Spec test #8: mid-chain side block already present, skipped ----
    #[tokio::test]
    async fn discover_mid_chain_side_header_is_revalidated() {
        let mut provider = FakeProvider::default();
        let (shared, shared_hashes) = linear_chain(0, 96, B256::ZERO, 0xC);
        for h in &shared {
            provider.insert_canonical(h.clone());
        }
        let ancestor_hash = shared_hashes[95];

        // Peer fork Y: 96Y..=99Y (4 blocks).
        let (peer_y, peer_y_hashes) = linear_chain(96, 4, ancestor_hash, 0xB);
        // Register 97Y as an already-known side-chain block.
        provider.insert_side(peer_y[1].clone());

        // Hop 1: [99Y, 98Y, 97Y, 96Y].
        let hop1: Vec<RangeBlock> = peer_y.iter().cloned().rev().map(make_block).collect();
        let fetcher = ScriptedFetcher::new(vec![Ok(hop1)]);

        let out = discover_fork_blocks(
            fake_peer(),
            peer_y_hashes[3],
            99,
            &provider,
            fetcher.as_ref(),
            &(),
        )
        .await
        .unwrap();

        assert!(matches!(out.outcome, DiscoveryOutcome::AncestorFound));
        let nums: Vec<u64> = out.fork_blocks.iter().map(|b| b.header.number).collect();
        assert_eq!(nums, vec![99, 98, 97, 96], "side headers still require Engine validation");
        assert_eq!(fetcher.calls().len(), 1);
    }

    // ---- SRC-2598: the first walk binds every block to the cursor ----
    #[tokio::test]
    async fn discover_rejects_spliced_ranges_on_the_first_walk() {
        let mut provider = FakeProvider::default();
        let (local, local_hashes) = linear_chain(0, 201, B256::ZERO, 0xC);
        for h in &local {
            provider.insert_canonical(h.clone());
        }
        // Declares a near-tip height but points at old canonical block 128.
        let crafted = make_header(10_001, local_hashes[128], 0xD);
        let crafted_hash = crafted.hash_slow();

        let splices = [
            // The reported splice: the old parent ends discovery on block 128.
            vec![make_block(crafted.clone()), make_block(local[128].clone())],
            // A response that does not start at the requested hash.
            vec![make_block(local[200].clone())],
        ];
        for resp in splices {
            let fetcher = ScriptedFetcher::new(vec![Ok(resp)]);
            let err = discover_fork_blocks(
                fake_peer(),
                crafted_hash,
                10_001,
                &provider,
                fetcher.as_ref(),
                &(),
            )
            .await
            .unwrap_err();
            assert!(matches!(err, ForkRecoverError::RecoveryAncestryMismatch { .. }), "{err}");
        }
    }

    // ---- SRC-2598: a linked fork below finality never reaches Phase 2 ----
    #[test]
    fn fork_base_below_finalized_is_rejected() {
        // Fork blocks newest -> oldest: [130', 129'] on canonical block 128.
        let fork = |oldest: u64| {
            vec![
                make_block(make_header(oldest + 1, B256::ZERO, 0xD)),
                make_block(make_header(oldest, B256::ZERO, 0xD)),
            ]
        };

        let err = ensure_fork_above_finalized(&fork(129), 9_900).unwrap_err();
        assert!(
            matches!(err, ForkRecoverError::BelowFinalized { base: 128, finalized: 9_900 }),
            "{err}"
        );
        ensure_fork_above_finalized(&fork(129), 128).expect("a fork may start at finality");
        ensure_fork_above_finalized(&[], 9_900).expect("nothing to import");
    }

    // ---- RecoverTarget constructor tests ----
    //
    // Trivial field mapping, pinned to catch future swaps of `parent_*` ↔
    // `target_*` (would type-check but reintroduce the race).

    #[test]
    fn recover_target_single_pair_collapses_fetch_and_fcu() {
        let h = B256::repeat_byte(0xAB);
        let n = 42;
        let t = super::RecoverTarget::single_pair(h, n);
        assert_eq!(t.fetch_start_hash, h);
        assert_eq!(t.fetch_start_num, n);
        assert_eq!(t.fcu_target_hash, h);
        assert_eq!(t.fcu_target_num, n);
        assert!(t.fcu_target_header.is_none());
    }

    #[test]
    fn recover_target_from_parent_keeps_pairs_distinct() {
        let parent_hash = B256::repeat_byte(0x11);
        let parent_num = 99;
        let target_hash = B256::repeat_byte(0x22);
        let target_num = 100;
        let target_header = make_header(target_num, parent_hash, 0x1);
        let target_header_hash = target_header.hash_slow();

        let t = super::RecoverTarget::from_parent(
            parent_hash,
            parent_num,
            target_hash,
            target_num,
            target_header,
        );
        assert_eq!(t.fetch_start_hash, parent_hash);
        assert_eq!(t.fetch_start_num, parent_num);
        assert_eq!(t.fcu_target_hash, target_hash);
        assert_eq!(t.fcu_target_num, target_num);
        let stored = t.fcu_target_header.expect("from_parent must populate the header");
        assert_eq!(stored.hash_slow(), target_header_hash);
        assert_eq!(stored.number, target_num);
    }

    // ---- Phase-3 head-header resolver tests ----
    //
    // These pin the qanet livelock fix: Phase 2 imports the peer's head via
    // `engine.new_payload` (Valid), but the DB-backed provider does not see
    // that block until engine-tree persists it. The resolver must use the
    // Phase-2 tail, not the provider, on the AncestorFound path.

    #[test]
    fn resolve_fcu_head_header_uses_phase2_tail_when_provider_misses() {
        // Provider has the shared ancestor but not the peer's head (simulates
        // the just-imported-but-not-persisted engine-tree state that caused
        // the two-validator fork livelock).
        let mut provider = FakeProvider::default();
        let (shared, shared_hashes) = linear_chain(0, 1, B256::ZERO, 0xC);
        for h in &shared {
            provider.insert_canonical(h.clone());
        }

        // Peer fork: one block on top of the ancestor.
        let head = make_header(1, shared_hashes[0], 0xB);
        let head_hash = head.hash_slow();
        let tail_block = make_block(head.clone());

        // Sanity: provider can't see the head (neither canonical nor side).
        assert!(
            BlockHashReader::block_hash(&provider, 1).unwrap() != Some(head_hash),
            "precondition: head not canonical in provider",
        );
        assert!(
            HeaderProvider::header(&provider, head_hash).unwrap().is_none(),
            "precondition: head not as side-chain in provider",
        );

        // Legacy single-pair path: fcu_target_header = None, phase_2_tail.hash == fcu_target_hash.
        let resolved =
            super::resolve_fcu_head_header(&provider, head_hash, None, Some(&tail_block.header))
                .unwrap();
        assert_eq!(
            resolved.hash_slow(),
            head_hash,
            "must return the Phase-2 tail header verbatim, never consult provider",
        );
        assert_eq!(resolved.number, 1);
    }

    #[test]
    fn resolve_fcu_head_header_shortcircuit_falls_back_to_provider() {
        // Shortcircuit: fork_blocks empty, head already known locally
        // (side-chain block the provider can serve).
        let mut provider = FakeProvider::default();
        let (shared, shared_hashes) = linear_chain(0, 1, B256::ZERO, 0xC);
        for h in &shared {
            provider.insert_canonical(h.clone());
        }
        let side = make_header(1, shared_hashes[0], 0xB);
        let side_hash = side.hash_slow();
        provider.insert_side(side);

        let resolved = super::resolve_fcu_head_header(&provider, side_hash, None, None).unwrap();
        assert_eq!(resolved.hash_slow(), side_hash);
    }

    #[test]
    fn resolve_fcu_head_header_shortcircuit_missing_yields_error() {
        // Defensive path: if Shortcircuit somehow fires but the provider no
        // longer has the head (pruning race / DB corruption), surface
        // `HeadHeaderMissing` rather than forging an FCU target.
        let provider = FakeProvider::default();
        let head_hash = B256::repeat_byte(0xAB);

        let err = super::resolve_fcu_head_header(&provider, head_hash, None, None).unwrap_err();
        match err {
            ForkRecoverError::HeadHeaderMissing { hash } => assert_eq!(hash, head_hash),
            other => panic!("expected HeadHeaderMissing, got {other:?}"),
        }
    }

    // ---- Override / parent-start path tests ----

    #[test]
    fn resolve_fcu_head_header_explicit_override_wins_over_phase2_tail() {
        // Override (priority 1) wins over phase-2 tail (priority 2), even
        // when both are present.
        let provider = FakeProvider::default();

        let target = make_header(10, B256::repeat_byte(0xAA), 0x1);
        let target_hash = target.hash_slow();

        // Phase-2 tail is N-1 in the parent-start path; its hash differs.
        let tail_header = make_header(9, B256::repeat_byte(0xBB), 0x2);
        let tail_block = make_block(tail_header);

        let resolved = super::resolve_fcu_head_header(
            &provider,
            target_hash,
            Some(&target),
            Some(&tail_block.header),
        )
        .unwrap();
        assert_eq!(resolved.hash_slow(), target_hash);
        assert_eq!(resolved.number, 10);
    }

    #[test]
    fn resolve_fcu_head_header_mismatched_override_yields_error() {
        // Hash mismatch must surface as error, not silently flip canonical
        // to a forged head.
        let provider = FakeProvider::default();
        let supplied = make_header(10, B256::repeat_byte(0xAA), 0x1);
        let supplied_hash = supplied.hash_slow();
        let claimed_target_hash = B256::repeat_byte(0x99); // ≠ supplied_hash

        let err =
            super::resolve_fcu_head_header(&provider, claimed_target_hash, Some(&supplied), None)
                .unwrap_err();
        match err {
            ForkRecoverError::FcuTargetHeaderMismatch { expected, got } => {
                assert_eq!(expected, claimed_target_hash);
                assert_eq!(got, supplied_hash);
            }
            other => panic!("expected FcuTargetHeaderMismatch, got {other:?}"),
        }
    }

    #[test]
    fn resolve_fcu_head_header_parent_start_falls_back_to_provider_when_no_override() {
        // Parent-start: tail.hash (N-1) ≠ fcu_target_hash (N). Tail is
        // skipped, provider answers.
        let mut provider = FakeProvider::default();
        let parent = make_header(9, B256::repeat_byte(0xCC), 0x1);
        let parent_hash = parent.hash_slow();
        provider.insert_canonical(parent.clone());

        let target = make_header(10, parent_hash, 0x1);
        let target_hash = target.hash_slow();
        // Provider DOES know N (canonical) — pretend persistence raced ahead.
        provider.insert_canonical(target.clone());

        let tail_block = make_block(parent);

        let resolved =
            super::resolve_fcu_head_header(&provider, target_hash, None, Some(&tail_block.header))
                .unwrap();
        assert_eq!(resolved.hash_slow(), target_hash);
        assert_eq!(resolved.number, 10);
    }

    #[test]
    fn resolve_fcu_head_header_parent_start_missing_provider_yields_error() {
        // Parent-start with no override and provider also missing N → must
        // surface HeadHeaderMissing rather than forge from the N-1 tail.
        let provider = FakeProvider::default();
        let parent_hash = B256::repeat_byte(0xCC);
        let target_hash = B256::repeat_byte(0xDD);

        let tail_block = make_block(make_header(9, parent_hash, 0x1));

        let err =
            super::resolve_fcu_head_header(&provider, target_hash, None, Some(&tail_block.header))
                .unwrap_err();
        match err {
            ForkRecoverError::HeadHeaderMissing { hash } => assert_eq!(hash, target_hash),
            other => panic!("expected HeadHeaderMissing, got {other:?}"),
        }
    }

    /// Recovery behaviour while the node is behind the tip, where heads are
    /// announced faster than a single ancestor walk can complete. Two
    /// properties must hold, both regressions from bnb-chain/reth-bsc#456:
    ///
    /// 1. Work is not duplicated across concurrently announced heads. They all walk back to the
    ///    same common ancestor, so anything past the first recovery is a replay — the node
    ///    re-imported the same blocks ~2000 times each and fell further behind for it.
    /// 2. A recovery that cannot reach the announced head still commits what it did import.
    ///    Discarding it left the canonical tip parked, so every later attempt replayed the
    ///    identical prefix and never converged.
    ///
    /// Modelled invariant of the real system: `recover_ancestors` imports fork
    /// blocks via `engine.new_payload`, which places them in engine-tree's
    /// **non-canonical in-memory state**. The DB-backed provider that Phase 1
    /// walks does not observe them until an FCU makes them canonical (see
    /// `resolve_fcu_head_header`'s doc comment). The `FakeProvider` here is
    /// therefore never updated by the engine except where a test explicitly
    /// models an FCU landing, matching production.
    mod catching_up {
        use super::*;
        use alloy_rpc_types_engine::PayloadStatus;
        use reth_chainspec::ChainInfo;
        use reth_engine_primitives::{
            BeaconEngineMessage, ConsensusEngineHandle, OnForkChoiceUpdated,
        };
        use reth_payload_primitives::ExecutionPayload;
        use reth_provider::{BlockNumReader, ProviderError};
        use std::sync::Arc;

        use crate::node::{consensus::BscForkChoiceEngine, engine_api::payload::BscPayloadTypes};

        impl BlockNumReader for FakeProvider {
            fn chain_info(&self) -> Result<ChainInfo, ProviderError> {
                let best_number = self.canonical_by_num.keys().copied().max().unwrap_or(0);
                let best_hash =
                    self.canonical_by_num.get(&best_number).copied().unwrap_or_default();
                Ok(ChainInfo { best_hash, best_number })
            }
            fn best_block_number(&self) -> Result<u64, ProviderError> {
                Ok(self.canonical_by_num.keys().copied().max().unwrap_or(0))
            }
            fn last_block_number(&self) -> Result<u64, ProviderError> {
                self.best_block_number()
            }
            fn block_number(&self, hash: B256) -> Result<Option<u64>, ProviderError> {
                Ok(self.headers_by_hash.get(&hash).map(|h| h.number))
            }
        }

        /// Serves `GetBlocksByRange` from a full in-memory chain, walking
        /// `parent_hash` newest -> oldest exactly like the real peer. Records
        /// how many hops and how many block bodies were served so the network
        /// side of the amplification is measurable too.
        #[derive(Default)]
        struct ChainFetcher {
            blocks: HashMap<B256, RangeBlock>,
            hops: Mutex<usize>,
            served_blocks: Mutex<usize>,
        }

        impl ChainFetcher {
            fn hops(&self) -> usize {
                *self.hops.lock().unwrap()
            }
            fn served_blocks(&self) -> usize {
                *self.served_blocks.lock().unwrap()
            }
        }

        impl RangeFetcher for ChainFetcher {
            fn fetch<'a>(
                &'a self,
                _peer: PeerId,
                _start_num: u64,
                start_hash: B256,
                count: u64,
            ) -> BoxFuture<'a, Result<Vec<RangeBlock>, String>> {
                let mut out = Vec::new();
                let mut cursor = start_hash;
                for _ in 0..count {
                    let Some(block) = self.blocks.get(&cursor) else { break };
                    out.push(block.clone());
                    cursor = block.header.parent_hash;
                }
                *self.hops.lock().unwrap() += 1;
                *self.served_blocks.lock().unwrap() += out.len();
                Box::pin(async move { Ok(out) })
            }
        }

        /// Every `(number, hash)` the engine was asked to import, in order.
        type Submissions = Arc<Mutex<Vec<(u64, B256)>>>;
        /// Every `head_block_hash` the engine was asked to make canonical.
        type Fcus = Arc<Mutex<Vec<B256>>>;

        /// Mock engine. Answers `Valid` to every payload except heights in
        /// `syncing_at`, which get `Syncing` — the shape reported in issue #456
        /// §6 (2046 of 2047 recovery failures).
        ///
        /// Resolve TD from persisted fixtures plus payloads accepted by this engine.
        fn recording_engine(
            provider: FakeProvider,
            syncing_at: Vec<u64>,
        ) -> (ConsensusEngineHandle<BscPayloadTypes>, Submissions, Fcus) {
            recording_engine_with_retry(provider, syncing_at, None)
        }

        fn recording_engine_with_retry(
            mut provider: FakeProvider,
            syncing_at: Vec<u64>,
            mut accepted_at: Option<u64>,
        ) -> (ConsensusEngineHandle<BscPayloadTypes>, Submissions, Fcus) {
            let (to_engine, mut from_engine) =
                tokio::sync::mpsc::unbounded_channel::<BeaconEngineMessage<BscPayloadTypes>>();
            let handle = ConsensusEngineHandle::new(to_engine);
            let submissions: Submissions = Arc::new(Mutex::new(Vec::new()));
            let fcus: Fcus = Arc::new(Mutex::new(Vec::new()));
            let (recorder, fcu_recorder) = (submissions.clone(), fcus.clone());

            tokio::spawn(async move {
                while let Some(msg) = from_engine.recv().await {
                    match msg {
                        BeaconEngineMessage::NewPayload { payload, tx, .. } => {
                            let (num, hash) = (payload.block_number(), payload.block_hash());
                            recorder.lock().unwrap().push((num, hash));
                            let status = if accepted_at == Some(num) {
                                accepted_at = None;
                                PayloadStatusEnum::Accepted
                            } else if syncing_at.contains(&num) {
                                PayloadStatusEnum::Syncing
                            } else {
                                PayloadStatusEnum::Valid
                            };
                            if status == PayloadStatusEnum::Valid {
                                provider.headers_by_hash.insert(hash, payload.block.header.clone());
                            }
                            let _ = tx.send(Ok(PayloadStatus::new(status, None)));
                        }
                        BeaconEngineMessage::QueryTd { hash, tx, .. } => {
                            let mut cursor = hash;
                            let mut suffix = alloy_primitives::U256::ZERO;
                            let td = loop {
                                if let Some(td) = provider.td_by_hash.get(&cursor) {
                                    break td.checked_add(suffix);
                                }
                                let Some(header) = provider.headers_by_hash.get(&cursor) else {
                                    break None
                                };
                                suffix = suffix.checked_add(header.difficulty).unwrap();
                                if header.number == 0 {
                                    break Some(suffix);
                                }
                                cursor = header.parent_hash;
                            };
                            let _ = tx.send(Ok(td));
                        }
                        BeaconEngineMessage::ForkchoiceUpdated { state, tx, .. } => {
                            fcu_recorder.lock().unwrap().push(state.head_block_hash);
                            let _ = tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
                                PayloadStatusEnum::Valid,
                                None,
                            ))));
                        }
                        // Dropping any other message drops its responder, which the
                        // handle maps to an error rather than hanging.
                        _ => {}
                    }
                }
            });

            (handle, submissions, fcus)
        }

        /// Local canonical chain `0..=local_tip`, plus a peer-only extension of
        /// `ext_len` blocks on top of it. Returns the provider, a fetcher that
        /// can serve the whole peer chain, and the `(hash, number)` of every
        /// extension block (i.e. every head the peer could announce).
        fn scenario(
            local_tip: u64,
            ext_len: u64,
        ) -> (FakeProvider, Arc<ChainFetcher>, Vec<(B256, u64)>) {
            let mut provider = FakeProvider::default();
            let (local, local_hashes) = linear_chain(0, local_tip + 1, B256::ZERO, 0xC);
            for h in local {
                provider.insert_canonical(h);
            }

            let (ext, ext_hashes) =
                linear_chain(local_tip + 1, ext_len, local_hashes[local_tip as usize], 0xC);

            let mut blocks = HashMap::new();
            for h in &ext {
                blocks.insert(h.hash_slow(), make_block(h.clone()));
            }
            let fetcher = Arc::new(ChainFetcher { blocks, ..Default::default() });

            let heads =
                ext_hashes.iter().copied().zip(ext.iter().map(|h| h.number)).collect::<Vec<_>>();

            (provider, fetcher, heads)
        }

        fn chain_spec() -> Arc<crate::chainspec::BscChainSpec> {
            Arc::new(crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet()))
        }

        struct ScriptedHeaders {
            responses: Mutex<Vec<Result<Vec<Header>, String>>>,
            requests: Mutex<Vec<(PeerId, u64)>>,
        }

        impl ScriptedHeaders {
            fn new(responses: Vec<Result<Vec<Header>, String>>) -> Self {
                Self { responses: Mutex::new(responses), requests: Mutex::new(vec![]) }
            }
        }

        impl HeaderFetcher for ScriptedHeaders {
            fn fetch<'a>(
                &'a self,
                peer: PeerId,
                number: u64,
            ) -> BoxFuture<'a, Result<Vec<Header>, String>> {
                self.requests.lock().unwrap().push((peer, number));
                let response = self.responses.lock().unwrap().remove(0);
                Box::pin(async move { response })
            }
        }

        #[tokio::test]
        async fn recovery_target_is_locally_bounded_and_drops_original_override() {
            let (provider, fetcher, heads) = scenario(100, 2500);
            let intermediate = fetcher.blocks[&heads[1023].0].header.clone();
            let headers = ScriptedHeaders::new(vec![Ok(vec![intermediate.clone()])]);
            let announced = fetcher.blocks[&heads.last().unwrap().0].header.clone();
            let original = RecoverTarget::from_parent(
                announced.parent_hash,
                2599,
                announced.hash_slow(),
                u64::MAX,
                announced,
            );
            let target =
                resolve_recovery_target(original, fake_peer(), &provider, &headers).await.unwrap();
            assert_eq!(*headers.requests.lock().unwrap(), vec![(fake_peer(), 1124)]);
            assert_eq!(target.fetch_start_num, 1124);
            assert_eq!(target.fetch_start_hash, intermediate.hash_slow());
            assert_eq!(target.fcu_target_hash, intermediate.hash_slow());
            assert!(target.fcu_target_header.is_none());
            let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![]);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            recover_ancestors(fake_peer(), target, provider, engine, fce, fetcher.as_ref(), &())
                .await
                .unwrap();
            assert_eq!(submissions.lock().unwrap().len(), 1024);
            assert_eq!(*fcus.lock().unwrap().last().unwrap(), intermediate.hash_slow());
            assert!(!fcus.lock().unwrap().contains(&heads.last().unwrap().0));
        }

        struct PendingHeaders;

        impl HeaderFetcher for PendingHeaders {
            fn fetch<'a>(
                &'a self,
                _peer: PeerId,
                _number: u64,
            ) -> BoxFuture<'a, Result<Vec<Header>, String>> {
                Box::pin(std::future::pending())
            }
        }

        #[tokio::test(start_paused = true)]
        async fn recovery_target_times_out_header_lookup() {
            let (provider, _, _) = scenario(100, 0);
            let lookup = resolve_recovery_target(
                RecoverTarget::single_pair(B256::random(), u64::MAX),
                fake_peer(),
                &provider,
                &PendingHeaders,
            );
            tokio::pin!(lookup);
            assert!(futures::poll!(&mut lookup).is_pending());
            tokio::time::advance(FETCH_TIMEOUT).await;
            assert!(matches!(
                futures::poll!(&mut lookup),
                std::task::Poll::Ready(Err(ForkRecoverError::FetchFailed(_)))
            ));
        }

        #[tokio::test]
        async fn recovery_target_rejects_bad_header_responses_before_import() {
            let (provider, _, _) = scenario(100, 0);
            for response in [
                Ok(vec![]),
                Ok(vec![make_header(1123, B256::ZERO, 0)]),
                Ok(vec![Header::default(), Header::default()]),
                Err("lookup failed".into()),
            ] {
                let headers = ScriptedHeaders::new(vec![response]);
                let target = RecoverTarget::single_pair(B256::random(), u64::MAX);
                assert!(matches!(
                    resolve_recovery_target(target, fake_peer(), &provider, &headers).await,
                    Err(ForkRecoverError::FetchFailed(_))
                ));
                assert_eq!(*headers.requests.lock().unwrap(), vec![(fake_peer(), 1124)]);
            }
        }

        #[tokio::test]
        async fn recovery_target_keeps_near_parent_start_and_known_actual_height() {
            let (mut provider, fetcher, heads) = scenario(100, 1);
            let header = fetcher.blocks[&heads[0].0].header.clone();
            let headers = ScriptedHeaders::new(vec![]);
            let original = RecoverTarget::from_parent(
                header.parent_hash,
                100,
                heads[0].0,
                101,
                header.clone(),
            );
            let target =
                resolve_recovery_target(original.clone(), fake_peer(), &provider, &headers)
                    .await
                    .unwrap();
            assert_eq!(target.fetch_start_hash, original.fetch_start_hash);
            assert_eq!(target.fcu_target_header, original.fcu_target_header);
            let side = make_header(4, B256::ZERO, 0xB);
            provider.insert_side(side.clone());
            let target = resolve_recovery_target(
                RecoverTarget::single_pair(side.hash_slow(), u64::MAX),
                fake_peer(),
                &provider,
                &headers,
            )
            .await
            .unwrap();
            assert_eq!(target.fetch_start_num, 4);
            assert_eq!(target.fcu_target_num, 4);
            assert!(headers.requests.lock().unwrap().is_empty());
            let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![]);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            let result = recover_ancestors(
                fake_peer(),
                target,
                provider.clone(),
                engine,
                fce,
                fetcher.as_ref(),
                &(),
            )
            .await;
            // A side header alone is not an executed ancestor. Empty range recovery
            // must fail without importing or selecting it through forkchoice.
            assert!(matches!(result, Err(ForkRecoverError::EmptyResponse { num: 4, .. })));
            assert!(submissions.lock().unwrap().is_empty());
            assert!(fcus.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn recovery_target_repeated_announcement_catches_up_past_depth_cap() {
            let (mut provider, fetcher, heads) = scenario(100, 2500);
            let intermediate = fetcher.blocks[&heads[1023].0].header.clone();
            let headers = ScriptedHeaders::new(vec![Ok(vec![intermediate.clone()])]);
            let original = RecoverTarget::single_pair(heads.last().unwrap().0, 2600);
            let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![]);
            for expected in [1124, 2600] {
                let target =
                    resolve_recovery_target(original.clone(), fake_peer(), &provider, &headers)
                        .await
                        .unwrap();
                let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
                recover_ancestors(
                    fake_peer(),
                    target,
                    provider.clone(),
                    engine.clone(),
                    fce,
                    fetcher.as_ref(),
                    &(),
                )
                .await
                .unwrap();
                let selected = *fcus.lock().unwrap().last().unwrap();
                assert_eq!(fetcher.blocks[&selected].header.number, expected);
                if expected == 1124 {
                    assert!(!fcus.lock().unwrap().contains(&original.fcu_target_hash));
                }
                // Model the accepted FCU landing in the provider between announcements.
                let mut cursor = selected;
                while !provider.headers_by_hash.contains_key(&cursor) {
                    let header = fetcher.blocks[&cursor].header.clone();
                    cursor = header.parent_hash;
                    provider.insert_canonical(header);
                }
            }
            assert_eq!(provider.best_block_number().unwrap(), 2600);
            let submitted = submissions.lock().unwrap();
            assert_eq!(
                submitted.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
                (101..=2600).collect::<Vec<_>>()
            );
            for hash in fcus.lock().unwrap().iter() {
                assert!(submitted.iter().any(|(_, submitted)| submitted == hash));
            }
            assert_eq!(*headers.requests.lock().unwrap(), vec![(fake_peer(), 1124)]);
        }

        #[derive(Default)]
        struct RecoverySnapshots(Mutex<HashMap<B256, crate::consensus::parlia::Snapshot>>);

        impl crate::consensus::parlia::SnapshotProvider for RecoverySnapshots {
            fn snapshot_by_hash(&self, hash: &B256) -> Option<crate::consensus::parlia::Snapshot> {
                self.0.lock().unwrap().get(hash).cloned()
            }

            fn insert(&self, snapshot: crate::consensus::parlia::Snapshot) {
                self.0.lock().unwrap().insert(snapshot.block_hash, snapshot);
            }
        }

        #[tokio::test]
        async fn ancestor_import_passes_range_attachment_to_engine() {
            let parent = make_header(1, B256::ZERO, 0x74);
            let mut header = make_header(2, parent.hash_slow(), 0x75);
            let raw = alloy_primitives::Bytes::from_static(&[0xc0]);
            header.block_access_list_hash = Some(alloy_primitives::keccak256(&raw));
            let target = RecoverTarget::single_pair(header.hash_slow(), header.number);
            let mut item = make_block(header);
            item.bal = Some(raw.clone());
            let mut provider = FakeProvider::default();
            provider.insert_canonical(parent);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let engine = ConsensusEngineHandle::<BscPayloadTypes>::new(tx);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            let import = import_discovered_header(
                target,
                Discovery { fork_blocks: vec![item], outcome: DiscoveryOutcome::AncestorFound },
                provider,
                engine,
                fce,
                &(),
            );
            tokio::select! {
                result = import => panic!("import returned before submitting payload: {result:?}"),
                msg = rx.recv() => {
                    let Some(BeaconEngineMessage::NewPayload { payload, .. }) = msg else {
                        panic!("expected ancestor payload")
                    };
                    assert_eq!(payload.block_access_list, Some(raw));
                }
            }
        }

        #[tokio::test]
        async fn recovery_waits_for_local_finality_before_submitting_a_fork() {
            use crate::consensus::parlia::{Snapshot, VoteData};

            // A short, post-Plato fixture with a fork off the parent of the local tip.
            let height = 40_000_000;
            let parent = make_header(height - 1, B256::ZERO, 0x75);
            let tip = make_header(height, parent.hash_slow(), 0x75);
            let fork = make_header(height, parent.hash_slow(), 0x76);
            let mut provider = FakeProvider::default();
            provider.insert_canonical(parent);
            provider.insert_canonical(tip.clone());
            let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![]);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            let import = || {
                import_discovered_header(
                    RecoverTarget::single_pair(fork.hash_slow(), height),
                    Discovery {
                        fork_blocks: vec![make_block(fork.clone())],
                        outcome: DiscoveryOutcome::AncestorFound,
                    },
                    provider.clone(),
                    engine.clone(),
                    fce.clone(),
                    &(),
                )
            };

            assert!(
                matches!(import().await, Err(ForkRecoverError::FinalityUnavailable { head }) if head == height)
            );
            assert!(submissions.lock().unwrap().is_empty());
            assert!(fcus.lock().unwrap().is_empty());

            let _ = crate::shared::set_snapshot_provider(Arc::new(RecoverySnapshots::default()));
            let snapshots = crate::shared::get_snapshot_provider().unwrap();
            let set_finalized = |source_number, source_hash| {
                snapshots.insert(Snapshot {
                    block_number: height,
                    block_hash: tip.hash_slow(),
                    vote_data: VoteData { source_number, source_hash, ..Default::default() },
                    ..Default::default()
                })
            };

            set_finalized(height - 1, tip.parent_hash);
            import().await.unwrap();
            assert_eq!(*submissions.lock().unwrap(), vec![(height, fork.hash_slow())]);

            set_finalized(height, tip.hash_slow());
            assert!(
                matches!(import().await, Err(ForkRecoverError::BelowFinalized { base, finalized })
                if base == height - 1 && finalized == height)
            );
            assert_eq!(submissions.lock().unwrap().len(), 1);
        }

        async fn assert_losing_segment_progress(use_justification: bool) {
            use crate::{
                consensus::parlia::{Snapshot, SnapshotProvider, VoteData},
                hardforks::bsc::BscHardfork,
            };
            use reth_chainspec::{ChainSpecBuilder, ForkCondition};

            let (mut provider, _, _) = scenario(100, 0);
            let canonical = provider.header_by_number(100).unwrap().unwrap();
            let ancestor = provider.block_hash(99).unwrap().unwrap();
            let (mut branch, _) =
                linear_chain(100, 2501, ancestor, if use_justification { 0xD } else { 0xE });
            let mut parent_hash = ancestor;
            let hashes: Vec<_> = branch
                .iter_mut()
                .map(|header| {
                    header.parent_hash = parent_hash;
                    header.difficulty = alloy_primitives::U256::from(1);
                    parent_hash = header.hash_slow();
                    parent_hash
                })
                .collect();
            let intermediate = branch[1024].clone();
            let head = branch.last().unwrap().clone();
            let fetcher = ChainFetcher {
                blocks: branch.iter().cloned().map(|h| (h.hash_slow(), make_block(h))).collect(),
                ..Default::default()
            };
            let headers = ScriptedHeaders::new(vec![
                Ok(vec![intermediate.clone()]),
                Ok(vec![intermediate.clone()]),
            ]);
            let spec = if use_justification {
                Arc::new(crate::chainspec::BscChainSpec::from(
                    ChainSpecBuilder::mainnet()
                        .with_fork(BscHardfork::Luban, ForkCondition::Block(0))
                        .with_fork(BscHardfork::Plato, ForkCondition::Block(0))
                        .build(),
                ))
            } else {
                chain_spec()
            };
            if use_justification {
                let snapshots: Arc<dyn SnapshotProvider + Send + Sync> =
                    crate::shared::get_snapshot_provider().cloned().unwrap_or_else(|| {
                        let snapshots: Arc<dyn SnapshotProvider + Send + Sync> =
                            Arc::new(RecoverySnapshots::default());
                        assert!(crate::shared::set_snapshot_provider(snapshots.clone()).is_ok());
                        snapshots
                    });
                for header in std::iter::once(&canonical).chain(branch.iter()) {
                    let target_number: u64 = if header.hash_slow() == canonical.hash_slow() {
                        99
                    } else if header.number == 2600 {
                        2599
                    } else {
                        98
                    };
                    snapshots.insert(Snapshot {
                        block_number: header.number,
                        block_hash: header.hash_slow(),
                        vote_data: VoteData {
                            source_number: target_number.saturating_sub(1),
                            source_hash: ancestor,
                            target_number,
                            target_hash: ancestor,
                        },
                        ..Default::default()
                    });
                }
            }
            let canonical_hash = canonical.hash_slow();
            // The longer branch ties the heavier canonical chain at 1124, then wins.
            provider.td_by_hash.insert(ancestor, alloy_primitives::U256::from(99));
            provider.td_by_hash.insert(
                canonical_hash,
                alloy_primitives::U256::from(if use_justification { 100 } else { 1124 }),
            );
            let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![]);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), spec);
            // The engine retains validated ancestry across recovery segments.
            let original = RecoverTarget::single_pair(*hashes.last().unwrap(), 2600);
            let checkpoints = RecoveryCheckpoints::new(100);
            let target = resolve_recovery_target(
                checkpoints.resume(original.clone()),
                fake_peer(),
                &provider,
                &headers,
            )
            .await
            .unwrap();
            assert_eq!(target.fcu_target_num, 1124);
            let result = recover_ancestors(
                fake_peer(),
                target,
                provider.clone(),
                engine.clone(),
                fce.clone(),
                &fetcher,
                &(),
            )
            .await;
            checkpoints.finish(original.fcu_target_hash, result).unwrap();
            assert_eq!(submissions.lock().unwrap().len(), 1025);
            assert!(fcus.lock().unwrap().iter().all(|h| *h == canonical_hash));
            // Keep the provider unchanged: Valid payloads need not become canonical
            // or appear in the DB-backed provider at all.
            assert_eq!(provider.best_block_number().unwrap(), 100);
            assert!(provider.header(intermediate.hash_slow()).unwrap().is_none());
            let target = resolve_recovery_target(
                checkpoints.resume(original.clone()),
                fake_peer(),
                &provider,
                &headers,
            )
            .await
            .unwrap();
            assert_eq!(
                target.fcu_target_num, 2600,
                "validated losing segment must advance recovery"
            );
            let failed_fetcher = ScriptedFetcher::new(vec![Err("temporary disconnect".into())]);
            let result = recover_ancestors(
                fake_peer(),
                target.clone(),
                provider.clone(),
                engine.clone(),
                fce.clone(),
                failed_fetcher.as_ref(),
                &(),
            )
            .await;
            assert!(checkpoints.finish(original.fcu_target_hash, result).is_err());
            assert_eq!(
                checkpoints.resume(original.clone()).validated_ancestor,
                Some(intermediate),
                "a network failure must retain previously validated progress",
            );
            checkpoints
                .recover(fake_peer(), original.clone(), fce, &headers, &fetcher, &())
                .await
                .unwrap();
            assert!(checkpoints.resume(original).validated_ancestor.is_none());
            assert_eq!(*fcus.lock().unwrap().last().unwrap(), head.hash_slow());
            assert_eq!(
                submissions.lock().unwrap().iter().map(|(n, _)| *n).collect::<Vec<_>>(),
                (100..=2600).collect::<Vec<_>>(),
                "continue after the validated checkpoint without replaying its segment",
            );
        }

        /// Diagnostic regression: an Engine-VALID prefix can still lose Parlia forkchoice.
        #[tokio::test]
        async fn recovery_must_not_select_lower_td_prefix_after_cache_eviction() {
            use alloy_primitives::U256;
            let mut provider = FakeProvider::default();
            let mut parent = B256::ZERO;
            let mut ancestor = B256::ZERO;
            // Canonical height 200 has TD 400; its height-100 ancestor has TD 200.
            for number in 0..=200 {
                let mut header = make_header(number, parent, 0x41);
                header.difficulty = U256::from(if number == 0 { 0 } else { 2 });
                parent = header.hash_slow();
                if number == 100 {
                    ancestor = parent;
                }
                provider.td_by_hash.insert(parent, U256::from(number * 2));
                provider.insert_canonical(header);
            }
            let canonical_hash = parent;
            parent = ancestor;
            let mut branch = Vec::new();
            for number in 101..=356 {
                let mut header = make_header(number, parent, 0x42);
                header.difficulty = U256::from(1);
                parent = header.hash_slow();
                branch.push(header);
            }
            let fetcher = ChainFetcher {
                blocks: branch.iter().cloned().map(|h| (h.hash_slow(), make_block(h))).collect(),
                ..Default::default()
            };
            let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![]);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            recover_ancestors(
                fake_peer(),
                RecoverTarget::single_pair(parent, 356),
                provider,
                engine,
                fce,
                &fetcher,
                &(),
            )
            .await
            .unwrap();
            assert_eq!(submissions.lock().unwrap().len(), 256);
            assert_eq!(*fcus.lock().unwrap().last().unwrap(), parent);
            let losing_selections: Vec<_> = fcus
                .lock()
                .unwrap()
                .iter()
                .filter_map(|hash| {
                    if *hash == canonical_hash {
                        return None;
                    }
                    let header = &fetcher.blocks[hash].header;
                    let td = 200 + (header.number - 100);
                    (td <= 400).then_some((header.number, td))
                })
                .collect();
            assert!(
                losing_selections.is_empty(),
                "FCU selected losing prefixes (height, TD), canonical=(200,400): {losing_selections:?}"
            );
        }

        #[tokio::test]
        async fn recovery_progress_survives_losing_justified_segment() {
            assert_losing_segment_progress(true).await;
        }

        #[tokio::test]
        async fn recovery_progress_survives_losing_td_tie_segment() {
            assert_losing_segment_progress(false).await;
        }

        #[tokio::test]
        async fn recovery_checkpoint_completes_all_segments_without_more_announcements() {
            let (provider, fetcher, heads) = scenario(100, 5000);
            let headers = ScriptedHeaders::new(
                [1124, 2148, 3172]
                    .into_iter()
                    .map(|number| {
                        let hash = heads.iter().find(|(_, n)| *n == number).unwrap().0;
                        Ok(vec![fetcher.blocks[&hash].header.clone()])
                    })
                    .collect(),
            );
            let original = RecoverTarget::single_pair(heads.last().unwrap().0, 5100);
            let checkpoints = RecoveryCheckpoints::new(100);
            let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![]);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine, chain_spec());
            checkpoints
                .recover(fake_peer(), original.clone(), fce, &headers, fetcher.as_ref(), &())
                .await
                .unwrap();
            assert_eq!(provider.best_block_number().unwrap(), 100);
            assert_eq!(
                submissions.lock().unwrap().iter().map(|(n, _)| *n).collect::<Vec<_>>(),
                (101..=5100).collect::<Vec<_>>(),
            );
            assert_eq!(*fcus.lock().unwrap().last().unwrap(), original.fcu_target_hash);
            assert_eq!(
                *headers.requests.lock().unwrap(),
                [1124, 2148, 3172].map(|n| (fake_peer(), n)),
            );
            assert!(checkpoints.resume(original).validated_ancestor.is_none());
        }

        #[test]
        fn recovery_checkpoints_are_bounded_isolated_and_monotonic() {
            let checkpoints = RecoveryCheckpoints::new(2);
            let first = RecoverTarget::single_pair(B256::repeat_byte(0x71), 5000);
            let second = RecoverTarget::single_pair(B256::repeat_byte(0x72), 5000);
            let third = RecoverTarget::single_pair(B256::repeat_byte(0x73), 5000);
            let checkpoint = make_header(1124, B256::ZERO, 0x71);
            checkpoints.finish(first.fcu_target_hash, Ok(checkpoint.clone())).unwrap();
            assert!(checkpoints.resume(second.clone()).validated_ancestor.is_none());
            let clone = checkpoints.clone();
            assert_eq!(clone.resume(first.clone()).validated_ancestor, Some(checkpoint.clone()));
            checkpoints
                .finish(first.fcu_target_hash, Ok(make_header(1000, B256::ZERO, 0x71)))
                .unwrap();
            assert_eq!(clone.resume(first.clone()).validated_ancestor, Some(checkpoint.clone()));
            checkpoints.finish(second.fcu_target_hash, Ok(checkpoint.clone())).unwrap();
            checkpoints.finish(third.fcu_target_hash, Ok(checkpoint)).unwrap();
            assert!(
                checkpoints.resume(first).validated_ancestor.is_none(),
                "old cursor is evicted"
            );
            assert!(checkpoints.resume(second).validated_ancestor.is_some());
            assert!(checkpoints.resume(third).validated_ancestor.is_some());
        }

        #[tokio::test]
        async fn recovery_checkpoint_bounds_the_next_segment_without_canonical_progress() {
            let (provider, _, _) = scenario(100, 0);
            let original = RecoverTarget::single_pair(B256::repeat_byte(0x74), 5000);
            let checkpoints = RecoveryCheckpoints::new(100);
            let checkpoint = make_header(1124, B256::ZERO, 0x74);
            checkpoints.finish(original.fcu_target_hash, Ok(checkpoint.clone())).unwrap();
            let next = make_header(2148, B256::ZERO, 0x74);
            let headers = ScriptedHeaders::new(vec![Ok(vec![next.clone()])]);
            let target = resolve_recovery_target(
                checkpoints.resume(original),
                fake_peer(),
                &provider,
                &headers,
            )
            .await
            .unwrap();
            assert_eq!(target.fcu_target_hash, next.hash_slow());
            assert_eq!(target.fcu_target_num, 2148);
            assert_eq!(target.validated_ancestor, Some(checkpoint));
            assert_eq!(provider.best_block_number().unwrap(), 100);
            assert_eq!(*headers.requests.lock().unwrap(), vec![(fake_peer(), 2148)]);
        }

        #[tokio::test]
        async fn recovery_checkpoint_rejects_a_different_locally_known_ancestry_before_import() {
            let (mut provider, _, _) = scenario(100, 0);
            let checkpoint = make_header(1124, B256::ZERO, 0x75);
            let unrelated = make_header(1124, B256::ZERO, 0x76);
            provider.insert_side(unrelated.clone());
            let (branch, hashes) = linear_chain(1125, 4, unrelated.hash_slow(), 0x76);
            let fetcher = ChainFetcher {
                blocks: branch.into_iter().map(|h| (h.hash_slow(), make_block(h))).collect(),
                ..Default::default()
            };
            let original = RecoverTarget::single_pair(*hashes.last().unwrap(), 1128);
            let checkpoints = RecoveryCheckpoints::new(100);
            checkpoints.finish(original.fcu_target_hash, Ok(checkpoint.clone())).unwrap();
            let target = resolve_recovery_target(
                checkpoints.resume(original.clone()),
                fake_peer(),
                &provider,
                &ScriptedHeaders::new(vec![]),
            )
            .await
            .unwrap();
            let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![]);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            let result =
                recover_ancestors(fake_peer(), target, provider, engine, fce, &fetcher, &()).await;
            assert!(matches!(&result, Err(ForkRecoverError::RecoveryAncestryMismatch {
                number: 1124, expected, got, ..
            }) if *expected == checkpoint.hash_slow() && *got == unrelated.hash_slow()));
            assert!(submissions.lock().unwrap().is_empty());
            assert!(fcus.lock().unwrap().is_empty());
            assert!(checkpoints.finish(original.fcu_target_hash, result).is_err());
            assert!(checkpoints.resume(original).validated_ancestor.is_none());
        }

        #[tokio::test]
        async fn recovery_checkpoint_rejects_malformed_range_links_and_oversized_responses() {
            let (provider, _, _) = scenario(100, 0);
            let checkpoint = make_header(1124, B256::ZERO, 0x77);
            let (branch, hashes) = linear_chain(1125, 2, checkpoint.hash_slow(), 0x77);
            let wrong_parent = make_header(1125, checkpoint.hash_slow(), 0x78);
            let cases = [
                vec![make_block(branch[1].clone()), make_block(wrong_parent)],
                vec![make_block(branch[0].clone())], // Wrong first number/hash.
                vec![make_block(branch[1].clone()); 3], // Requested only two.
            ];
            for response in cases {
                let checkpoints = RecoveryCheckpoints::new(100);
                let original = RecoverTarget::single_pair(hashes[1], 1126);
                checkpoints.finish(original.fcu_target_hash, Ok(checkpoint.clone())).unwrap();
                let target = checkpoints.resume(original);
                let fetcher = ScriptedFetcher::new(vec![Ok(response)]);
                let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![]);
                let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
                let result = recover_ancestors(
                    fake_peer(),
                    target,
                    provider.clone(),
                    engine,
                    fce,
                    fetcher.as_ref(),
                    &(),
                )
                .await;
                assert!(result.is_err());
                assert!(submissions.lock().unwrap().is_empty());
                assert!(fcus.lock().unwrap().is_empty());
            }
        }

        #[tokio::test]
        async fn recovery_checkpoint_is_discarded_when_engine_forgets_the_ancestor() {
            let (provider, _, _) = scenario(100, 0);
            let checkpoint = make_header(1124, B256::ZERO, 0x79);
            let head = make_header(1125, checkpoint.hash_slow(), 0x79);
            let original = RecoverTarget::single_pair(head.hash_slow(), 1125);
            let checkpoints = RecoveryCheckpoints::new(100);
            checkpoints.finish(original.fcu_target_hash, Ok(checkpoint)).unwrap();
            let fetcher = ScriptedFetcher::new(vec![Ok(vec![make_block(head)])]);
            let (engine, submissions, _) = recording_engine(provider.clone(), vec![1125]);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            let result = recover_ancestors(
                fake_peer(),
                checkpoints.resume(original.clone()),
                provider,
                engine,
                fce,
                fetcher.as_ref(),
                &(),
            )
            .await;
            assert!(matches!(result, Err(ForkRecoverError::ImportHalted { committed: None, .. })));
            assert_eq!(submissions.lock().unwrap().len(), 1);
            assert!(checkpoints.finish(original.fcu_target_hash, result).is_err());
            assert!(checkpoints.resume(original).validated_ancestor.is_none());
        }

        /// Admission is what the service does synchronously at announcement
        /// time: acquire the gate, then spawn. Returns one entry per admitted
        /// head, holding its permit for the lifetime of the recovery.
        fn admit(gate: &RecoveryGate, heads: &[(B256, u64)]) -> Vec<((B256, u64), RecoveryPermit)> {
            heads
                .iter()
                .filter_map(|&(hash, num)| {
                    gate.try_acquire(num).ok().map(|permit| ((hash, num), permit))
                })
                .collect()
        }

        /// Unbounded announcements each replayed the whole ancestor range,
        /// because Phase 1's local-known check cannot see what a concurrent
        /// Phase 2 has already imported. Admission now caps that replay at
        /// [`MAX_CONCURRENT_RECOVERIES`], independent of how many heads arrive.
        #[tokio::test]
        async fn overlapping_announcements_are_capped_at_capacity() {
            let (provider, fetcher, heads) = scenario(100, 12);
            let (engine, submissions, _fcus) = recording_engine(provider.clone(), vec![]);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            let gate = new_recovery_gate();

            // Ten heads announced while the node is behind — at ~2 blocks/s this
            // is five seconds of announcements.
            let announced: Vec<_> = heads[2..12].to_vec();
            let admitted = admit(&gate, &announced);
            assert_eq!(
                admitted.len(),
                MAX_CONCURRENT_RECOVERIES,
                "admission is capped regardless of announcement count",
            );

            let recoveries = admitted.iter().map(|&((hash, num), _)| {
                recover_ancestors(
                    fake_peer(),
                    RecoverTarget::single_pair(hash, num),
                    provider.clone(),
                    engine.clone(),
                    fce.clone(),
                    fetcher.as_ref(),
                    &(),
                )
            });
            for result in futures::future::join_all(recoveries).await {
                result.expect("the admitted recovery reaches the common ancestor");
            }

            let submitted = submissions.lock().unwrap().clone();
            let distinct: std::collections::HashSet<B256> =
                submitted.iter().map(|(_, h)| *h).collect();

            // Ten announcements previously meant ten full replays. Now at most
            // MAX_CONCURRENT_RECOVERIES walks run, so every block is imported at
            // most that many times.
            let worst = submitted.iter().filter(|(num, _)| *num == 101).count();
            assert!(
                worst <= MAX_CONCURRENT_RECOVERIES,
                "block 101 imported {worst}x, above the {MAX_CONCURRENT_RECOVERIES} cap",
            );
            assert!(
                submitted.len() <= distinct.len() * MAX_CONCURRENT_RECOVERIES,
                "{} submissions for {} distinct blocks exceeds the cap",
                submitted.len(),
                distinct.len(),
            );

            // Skipping is a deferral, not a drop: once an in-flight recovery
            // ends, the next announcement is admitted.
            drop(admitted);
            assert!(gate.try_acquire(113).is_ok(), "gate releases on permit drop");
        }

        /// The amplification was `O(in_flight * depth)` — what turned a
        /// 1000-block lag into ~1755 payload imports/s against a chain
        /// producing 2.22 blocks/s (issue #456 §1), and measured 15-17x on a
        /// healthy LAN devnet. It must now be bounded by capacity rather than
        /// growing with the number of announced heads.
        #[tokio::test]
        async fn amplification_is_bounded_by_capacity() {
            const DEPTH: u64 = 200;
            const HEADS: usize = 10;

            let (provider, fetcher, heads) = scenario(1_000, DEPTH);
            let (engine, submissions, _fcus) = recording_engine(provider.clone(), vec![]);
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            let gate = new_recovery_gate();

            // The last HEADS blocks of the extension, announced together.
            let admitted = admit(&gate, &heads[heads.len() - HEADS..]);
            let recoveries = admitted.iter().map(|&((hash, num), _)| {
                recover_ancestors(
                    fake_peer(),
                    RecoverTarget::single_pair(hash, num),
                    provider.clone(),
                    engine.clone(),
                    fce.clone(),
                    fetcher.as_ref(),
                    &(),
                )
            });
            for result in futures::future::join_all(recoveries).await {
                result.expect("recovery succeeds");
            }

            let submitted = submissions.lock().unwrap().len();
            let distinct: std::collections::HashSet<B256> =
                submissions.lock().unwrap().iter().map(|(_, h)| *h).collect();
            let amplification = submitted as f64 / distinct.len() as f64;

            eprintln!(
                "issue #456: {HEADS} heads over depth {DEPTH} -> {submitted} payload submissions \
                 for {} distinct blocks ({amplification:.1}x, was 9.8x uncapped), {} peer hops, \
                 {} bodies served",
                distinct.len(),
                fetcher.hops(),
                fetcher.served_blocks(),
            );

            assert!(
                amplification <= MAX_CONCURRENT_RECOVERIES as f64,
                "amplification {amplification:.1}x exceeds the {MAX_CONCURRENT_RECOVERIES}x cap",
            );
        }

        #[tokio::test]
        async fn every_imported_block_gets_its_own_fcu() {
            let (provider, fetcher, heads) = scenario(100, 5);
            let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![]);
            let (head_hash, head_num) = heads[4];

            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            recover_ancestors(
                fake_peer(),
                RecoverTarget::single_pair(head_hash, head_num),
                provider.clone(),
                engine.clone(),
                fce,
                fetcher.as_ref(),
                &(),
            )
            .await
            .unwrap();

            let imported: Vec<u64> = submissions.lock().unwrap().iter().map(|(n, _)| *n).collect();
            assert_eq!(imported, vec![101, 102, 103, 104, 105], "the whole extension imports");

            let mut expected: Vec<B256> = heads.iter().map(|(h, _)| *h).collect();
            // Phase 3 always commits the resolved head; for a single-pair target
            // that repeats the tail's FCU, which is an idempotent no-op.
            expected.push(head_hash);
            assert_eq!(
                fcus.lock().unwrap().as_slice(),
                expected.as_slice(),
                "an FCU per imported block, plus the terminal commit",
            );
        }

        #[tokio::test]
        async fn accepted_ancestor_is_retried_before_descendants_and_forkchoice() {
            let (provider, fetcher, heads) = scenario(100, 3);
            let (engine, submissions, fcus) =
                recording_engine_with_retry(provider.clone(), vec![], Some(102));
            let (head_hash, head_num) = heads[2];
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            recover_ancestors(
                fake_peer(),
                RecoverTarget::single_pair(head_hash, head_num),
                provider,
                engine,
                fce,
                fetcher.as_ref(),
                &(),
            )
            .await
            .unwrap();
            let imported: Vec<_> = submissions.lock().unwrap().iter().map(|(n, _)| *n).collect();
            assert_eq!(imported, vec![101, 102, 102, 103]);
            assert_eq!(*fcus.lock().unwrap(), vec![heads[0].0, heads[1].0, head_hash, head_hash]);
        }

        /// A `Syncing` part-way through Phase 2 used to abort the recovery and
        /// discard every block already imported, so the canonical tip never
        /// moved and the next attempt replayed the identical prefix (issue #456
        /// §6). Now the attempt commits what the engine accepted and the retry
        /// resumes from there.
        #[tokio::test]
        async fn halted_recovery_commits_partial_progress() {
            let (mut provider, fetcher, heads) = scenario(100, 10);
            // Block 105 comes back Syncing; 101-104 are imported Valid first.
            let (engine, submissions, fcus) = recording_engine(provider.clone(), vec![105]);
            let (head_hash, head_num) = heads[9];

            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            let err = recover_ancestors(
                fake_peer(),
                RecoverTarget::single_pair(head_hash, head_num),
                provider.clone(),
                engine.clone(),
                fce,
                fetcher.as_ref(),
                &(),
            )
            .await
            .unwrap_err();

            assert!(
                matches!(err, ForkRecoverError::ImportHalted { num: 105, committed: Some(104) }),
                "expected a halt at 105 with progress committed to 104, got {err:?}",
            );
            let after_first: Vec<u64> =
                submissions.lock().unwrap().iter().map(|(n, _)| *n).collect();
            assert_eq!(after_first, vec![101, 102, 103, 104, 105], "halts at the first Syncing");

            // One FCU per accepted block, then the halt path re-commits 104.
            let block_104_hash = heads[3].0;
            let mut expected_fcus: Vec<B256> = heads[..4].iter().map(|(h, _)| *h).collect();
            expected_fcus.push(block_104_hash);
            assert_eq!(
                fcus.lock().unwrap().as_slice(),
                expected_fcus.as_slice(),
                "an FCU per imported block 101-104, plus the halt-path commit to 104",
            );

            // That FCU is what advances the canonical tip; model its effect.
            for (hash, num) in heads.iter().take(4) {
                let header = fetcher.blocks[hash].header.clone();
                assert_eq!(header.number, *num);
                provider.insert_canonical(header);
            }

            // Retry from the new tip: the committed prefix is not replayed.
            let fce = BscForkChoiceEngine::new(provider.clone(), engine.clone(), chain_spec());
            let err = recover_ancestors(
                fake_peer(),
                RecoverTarget::single_pair(head_hash, head_num),
                provider.clone(),
                engine.clone(),
                fce,
                fetcher.as_ref(),
                &(),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, ForkRecoverError::ImportHalted { num: 105, committed: None }),
                "still halted at 105, but with nothing new to commit, got {err:?}",
            );

            let after_second: Vec<u64> =
                submissions.lock().unwrap().iter().map(|(n, _)| *n).collect();
            assert_eq!(
                after_second,
                vec![101, 102, 103, 104, 105, 105],
                "the retry resumes at 105 instead of replaying 101-104",
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn configured_bsc_hops_depth_timeout_and_attempt_limit_control_real_requests() {
        let spec =
            Arc::new(crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet()));
        let config = BlockSyncArgs {
            recovery_hop_count: 2,
            max_depth: 3,
            near_head_distance: 1,
            recovery_timeout: Duration::from_millis(25),
            recovery_peer_attempts: 2,
            ..Default::default()
        }
        .into_config()
        .unwrap();
        let fetcher = BscRangeFetcher(spec.clone(), config);
        let (headers, hashes) = linear_chain(0, 4, B256::ZERO, 0xA9);
        let blocks = headers.into_iter().map(make_block).collect::<Vec<_>>();
        let first = PeerId::random();
        let second = PeerId::random();
        let (first_tx, mut first_rx) = tokio::sync::mpsc::unbounded_channel();
        let (second_tx, mut second_rx) = tokio::sync::mpsc::unbounded_channel();
        crate::node::network::bsc_protocol::registry::register_peer(first, first_tx, 2);
        crate::node::network::bsc_protocol::registry::register_peer(second, second_tx, 2);
        crate::node::network::bsc_protocol::registry::record_announcer(hashes[3], second);
        let provider = FakeProvider::default();
        let discovery = discover_fork_blocks(first, hashes[3], 3, &provider, &fetcher, &());
        tokio::pin!(discovery);
        let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
        assert!(discovery.as_mut().poll(&mut cx).is_pending());
        let crate::node::network::bsc_protocol::stream::BscCommand::GetBlocksByRange(
            request,
            stalled,
        ) = first_rx.try_recv().unwrap()
        else {
            panic!("first range expected")
        };
        assert_eq!(request.count, 2);
        tokio::time::advance(Duration::from_millis(24)).await;
        assert!(discovery.as_mut().poll(&mut cx).is_pending());
        assert!(second_rx.try_recv().is_err());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(discovery.as_mut().poll(&mut cx).is_pending());
        assert!(stalled.is_closed());
        let crate::node::network::bsc_protocol::stream::BscCommand::GetBlocksByRange(
            request,
            response,
        ) = second_rx.try_recv().unwrap()
        else {
            panic!("configured failover expected")
        };
        response
            .send(Ok(crate::node::network::blocks_by_range::BlocksByRangePacket {
                request_id: request.request_id,
                blocks: vec![blocks[3].clone(), blocks[2].clone()],
            }))
            .unwrap();
        assert!(discovery.as_mut().poll(&mut cx).is_pending());
        let crate::node::network::bsc_protocol::stream::BscCommand::GetBlocksByRange(
            request,
            response,
        ) = first_rx.try_recv().unwrap()
        else {
            panic!("second ancestor hop expected")
        };
        assert_eq!((request.start_block_height, request.count), (1, 1));
        response
            .send(Ok(crate::node::network::blocks_by_range::BlocksByRangePacket {
                request_id: request.request_id,
                blocks: vec![blocks[1].clone()],
            }))
            .unwrap();
        let error = discovery.await.unwrap_err();
        assert!(matches!(error, ForkRecoverError::ForkTooDeep { max_depth: 3 }));
        assert_eq!(error.to_string(), "no common ancestor found within max_depth=3 blocks");

        let config = BlockSyncArgs {
            recovery_peer_attempts: 1,
            recovery_timeout: Duration::from_millis(25),
            ..Default::default()
        }
        .into_config()
        .unwrap();
        let fetcher = BscRangeFetcher(spec, config);
        let request = fetcher.fetch(first, 3, hashes[3], 2);
        tokio::pin!(request);
        assert!(request.as_mut().poll(&mut cx).is_pending());
        let crate::node::network::bsc_protocol::stream::BscCommand::GetBlocksByRange(_, response) =
            first_rx.try_recv().unwrap()
        else {
            panic!("single attempt expected")
        };
        tokio::time::advance(Duration::from_millis(25)).await;
        assert_eq!(request.await.unwrap_err(), "request timed out");
        assert!(response.is_closed());
        assert!(second_rx.try_recv().is_err(), "one configured attempt must not query second peer");
    }
}

#[cfg(test)]
mod recovery_gate_tests {
    use super::{new_recovery_gate, ProgressSink, RecoveryGate, MAX_CONCURRENT_RECOVERIES};
    use std::time::Duration;

    #[test]
    fn admits_up_to_capacity_then_refuses() {
        let gate = new_recovery_gate();
        let mut permits: Vec<_> = (0..MAX_CONCURRENT_RECOVERIES)
            .map(|i| gate.try_acquire(100 + i as u64).expect("within capacity"))
            .collect();

        assert_eq!(
            gate.try_acquire(200).unwrap_err(),
            100,
            "refuses beyond capacity, reporting the oldest in-flight head",
        );

        // Releasing one slot admits exactly one more, not an unbounded burst.
        // `remove(0)` rather than `into_iter().next()`: the latter drops the
        // whole vector, freeing every slot.
        drop(permits.remove(0));
        let _admitted = gate.try_acquire(200).expect("freed slot is reusable");
        assert!(gate.try_acquire(201).is_err(), "still capped");
    }

    #[test]
    fn silent_holders_are_reclaimed() {
        // Recoveries wedged behind an unresponsive peer must not disable
        // recovery for the rest of the process's life — this is the failure
        // mode that makes a capacity of 1 risky in the first place.
        let gate = RecoveryGate::new(MAX_CONCURRENT_RECOVERIES, Duration::ZERO);
        let _wedged: Vec<_> = (0..MAX_CONCURRENT_RECOVERIES)
            .map(|i| gate.try_acquire(100 + i as u64).unwrap())
            .collect();
        assert!(gate.try_acquire(200).is_ok(), "silent holders are reclaimed");
    }

    #[test]
    fn slow_but_progressing_holders_keep_their_slots() {
        // The point of heartbeating: a full-depth walk over slow peers takes a
        // long time but is never quiet. Reclaiming on elapsed time instead of
        // silence would push concurrency past `capacity` exactly when gaps are
        // largest — restoring the amplification this gate exists to bound.
        let gate = RecoveryGate::new(1, Duration::from_millis(30));
        let working = gate.try_acquire(100).unwrap();

        // Outlive the idle timeout several times over, reporting throughout.
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(10));
            working.record_progress();
            assert_eq!(
                gate.try_acquire(101).unwrap_err(),
                100,
                "a reporting recovery must keep its slot however long it runs",
            );
        }

        // Stop reporting and the slot is reclaimed.
        std::thread::sleep(Duration::from_millis(50));
        assert!(gate.try_acquire(101).is_ok(), "slot freed once progress stops");
    }

    #[test]
    fn superseded_permit_does_not_release_a_live_slot() {
        // After the idle valve reclaims a slot and hands it to a new recovery,
        // the old permit dropping must not free the new holder's slot.
        let lenient = RecoveryGate::new(1, Duration::ZERO);
        let stale = lenient.try_acquire(100).unwrap();
        let live = lenient.try_acquire(101).unwrap();
        drop(stale);

        // Same slots, viewed through a gate that hands out no idle reclaims, so
        // the assertion is about ownership rather than timing.
        let strict = lenient.with_idle_timeout(Duration::from_secs(3600));
        assert_eq!(
            strict.try_acquire(102).unwrap_err(),
            101,
            "the live holder still owns its slot"
        );
        drop(live);
        assert!(strict.try_acquire(102).is_ok());
    }
}

#[cfg(test)]
mod cooler_tests {
    use super::{FailedHeadsCooler, FAILED_HEAD_COOLDOWN};
    use alloy_primitives::B256;
    use std::time::Duration;

    #[test]
    fn is_cooling_is_false_before_mark_failed() {
        let cooler = FailedHeadsCooler::new(8, FAILED_HEAD_COOLDOWN);
        assert!(!cooler.is_cooling(&B256::repeat_byte(0x11)));
    }

    #[test]
    fn is_cooling_is_true_right_after_mark_failed() {
        let cooler = FailedHeadsCooler::new(8, FAILED_HEAD_COOLDOWN);
        let h = B256::repeat_byte(0x22);
        cooler.mark_failed(h);
        assert!(cooler.is_cooling(&h));
    }

    #[test]
    fn cooldown_expires_after_duration() {
        // Use a 0-length cooldown so expiry fires immediately.
        let cooler = FailedHeadsCooler::new(8, Duration::from_millis(0));
        let h = B256::repeat_byte(0x33);
        cooler.mark_failed(h);
        // With 0ms cooldown the next check must not consider it cooling.
        std::thread::sleep(Duration::from_millis(5));
        assert!(!cooler.is_cooling(&h));
    }

    #[test]
    fn capacity_evicts_oldest_entries() {
        let cooler = FailedHeadsCooler::new(2, Duration::from_secs(60));
        let a = B256::repeat_byte(0xaa);
        let b = B256::repeat_byte(0xbb);
        let c = B256::repeat_byte(0xcc);
        cooler.mark_failed(a);
        cooler.mark_failed(b);
        cooler.mark_failed(c);
        // `a` must be evicted; `b` and `c` must remain.
        assert!(!cooler.is_cooling(&a));
        assert!(cooler.is_cooling(&b));
        assert!(cooler.is_cooling(&c));
    }
}
