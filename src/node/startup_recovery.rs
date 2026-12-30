//! Preserve persisted finality across Reth's destructive startup consistency recovery.
//!
//! This protects the finalized checkpoint already committed by Reth, not a newer in-memory
//! checkpoint awaiting its next persistence batch. The marker survives successful recovery:
//! otherwise another restart could lose it before the Engine persists restored finality.

use crate::{
    chainspec::BscChainSpec,
    consensus::parlia::{
        provider::DbSnapshotProvider,
        snapshot::{
            next_epoch_length, DEFAULT_EPOCH_LENGTH, LORENTZ_EPOCH_LENGTH, MAXWELL_EPOCH_LENGTH,
        },
        BscForkChoiceRule, HeaderForForkchoice, Parlia, SnapshotProvider, EXTRA_SEAL_LEN,
        EXTRA_VANITY_LEN,
    },
    hardforks::BscHardforks,
    node::engine_api::payload::BscPayloadTypes,
};
use alloy_consensus::Header;
use alloy_eips::BlockNumHash;
use alloy_primitives::U256;
use alloy_rpc_types_engine::{ForkchoiceState, PayloadStatusEnum};
use reth_chainspec::ChainSpecProvider;
use reth_engine_primitives::ConsensusEngineHandle;
use reth_node_builder::sync::{BackfillContext, BackfillSyncBuilder, PipelineBackfill};
use reth_provider::{
    providers::ProviderNodeTypes, BlockIdReader, BlockNumReader, ChainStateBlockReader, DBProvider,
    DatabaseProviderFactory, HeaderProvider, MetadataProvider, MetadataWriter, ProviderError,
    ProviderFactory, StaticFileProviderFactory, StaticFileSegment,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    time::Duration,
};

pub(super) fn finality_restored() -> bool {
    RECOVERY.get().is_some_and(StartupRecovery::is_ready)
}

/// Re-read both markers while holding the sole writer. Never lower or rebind finality.
pub(super) fn persist_guard<P>(provider: &P, point: BlockNumHash) -> eyre::Result<()>
where
    P: DatabaseProviderFactory<
        ProviderRW: ChainStateBlockReader + MetadataWriter + MetadataProvider + HeaderProvider,
    >,
{
    let tx = provider.database_provider_rw()?;
    eyre::ensure!(
        point.number != 0 &&
            tx.last_finalized_block_number()? == Some(point.number) &&
            read_checkpoint(&tx, point.number)? == point,
        "stale guarded floor"
    );
    if let Some(data) = tx.get_metadata(METADATA_KEY)? {
        let prior: BlockNumHash = serde_json::from_slice(&data)?;
        if prior == point {
            return Ok(());
        }
        eyre::ensure!(
            prior.number < point.number && read_checkpoint(&tx, prior.number)? == prior,
            "conflicting startup finality marker"
        );
    }
    tx.write_metadata(METADATA_KEY, serde_json::to_vec(&point)?)?;
    tx.commit()?;
    Ok(())
}

const METADATA_KEY: &str = "bsc_startup_finalized";
const RETRY_INTERVAL: Duration = Duration::from_secs(3);
const ENGINE_TIMEOUT: Duration = Duration::from_secs(10);
static RECOVERY: OnceLock<StartupRecovery> = OnceLock::new();
static NETWORK_READY: AtomicBool = AtomicBool::new(false);

/// Delegates ordinary staged sync, capturing finality before consistency checks can unwind it.
#[derive(Debug, Default)]
pub struct BscRecoveryBackfill;

impl<N, C> BackfillSyncBuilder<N, C> for BscRecoveryBackfill
where
    N: ProviderNodeTypes<ChainSpec = BscChainSpec, Primitives = crate::BscPrimitives>,
{
    type Backfill = <PipelineBackfill as BackfillSyncBuilder<N, C>>::Backfill;

    fn recover(&mut self, factory: &ProviderFactory<N>) -> eyre::Result<()> {
        let checkpoint = capture_checkpoint(factory)?;
        // Finish tracks committed executed blocks, unlike the header/static-file tip.
        let provider = factory.database_provider_ro()?;
        let head = provider.chain_info()?;
        let mut recovery = StartupRecovery::new(checkpoint);
        recovery.head = (head.best_number > 0)
            .then_some(BlockNumHash { number: head.best_number, hash: head.best_hash });
        recovery.head_resolved.store(recovery.head.is_none(), Ordering::Release);
        if let Some(head) = recovery.head {
            let header = provider
                .sealed_header(head.number)?
                .ok_or_else(|| eyre::eyre!("missing persisted executed head"))?;
            let snapshots = DbSnapshotProvider::new(factory.db_ref().clone(), 2048);
            recovery.head_score = Some(PersistedHead {
                header: header.header().clone(),
                td: provider.header_td(&head.hash)?,
                justified: capture_justified(
                    &provider,
                    header.header().clone(),
                    &snapshots,
                    factory.chain_spec(),
                )?,
            });
        }
        recovery.ready.store(checkpoint.is_none() && recovery.head.is_none(), Ordering::Release);
        RECOVERY
            .set(recovery)
            .map_err(|_| eyre::eyre!("BSC startup recovery already initialized"))?;
        Ok(())
    }

    fn build(self, ctx: BackfillContext<N, C>) -> eyre::Result<Self::Backfill> {
        PipelineBackfill.build(ctx)
    }
}

struct StartupRecovery {
    checkpoint: Option<BlockNumHash>,
    head: Option<BlockNumHash>,
    head_score: Option<PersistedHead>,
    head_resolved: AtomicBool,
    restore_lock: tokio::sync::Mutex<()>,
    ready: AtomicBool,
}

impl StartupRecovery {
    fn new(checkpoint: Option<BlockNumHash>) -> Self {
        Self {
            checkpoint,
            head: None,
            head_score: None,
            head_resolved: AtomicBool::new(true),
            restore_lock: tokio::sync::Mutex::new(()),
            ready: AtomicBool::new(checkpoint.is_none()),
        }
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Header tables can be ahead of execution after restart. Check the executed canonical head
    /// first, then its checkpoint hash and the Engine's restored finalized marker.
    fn recovery_target<P>(&self, provider: &P) -> eyre::Result<Option<ForkchoiceState>>
    where
        P: BlockNumReader + HeaderProvider + BlockIdReader,
    {
        if self.checkpoint.is_none() && self.head.is_none() {
            return Ok(None);
        }
        let head = provider.chain_info()?;
        let Some(checkpoint) = self.checkpoint else { return Ok(None) };
        let head_hash = if head.best_number < checkpoint.number {
            checkpoint.hash
        } else {
            let header = provider.sealed_header(checkpoint.number)?.ok_or_else(|| {
                eyre::eyre!(
                    "BSC startup recovery: missing canonical header at finalized #{} ({})",
                    checkpoint.number,
                    checkpoint.hash,
                )
            })?;
            eyre::ensure!(
                header.hash() == checkpoint.hash,
                "BSC startup recovery: finalized hash conflict at #{}: expected {}, got {}",
                checkpoint.number,
                checkpoint.hash,
                header.hash(),
            );
            if let Some(finalized) = provider.finalized_block_num_hash()?.filter(|finalized| {
                finalized.number >= checkpoint.number && finalized.number <= head.best_number
            }) {
                let canonical = provider.sealed_header(finalized.number)?.ok_or_else(|| {
                    eyre::eyre!(
                        "BSC startup recovery: missing canonical header at Engine finalized #{} ({})",
                        finalized.number,
                        finalized.hash,
                    )
                })?;
                eyre::ensure!(
                    canonical.hash() == finalized.hash,
                    "BSC startup recovery: Engine finalized hash conflict at #{}: canonical {}, marker {}",
                    finalized.number,
                    canonical.hash(),
                    finalized.hash,
                );
                return Ok(None);
            }
            head.best_hash
        };
        Ok(Some(ForkchoiceState {
            head_block_hash: head_hash,
            safe_block_hash: checkpoint.hash,
            finalized_block_hash: checkpoint.hash,
        }))
    }

    async fn run<P>(
        &self,
        provider: P,
        engine: ConsensusEngineHandle<BscPayloadTypes>,
    ) -> eyre::Result<()>
    where
        P: BlockNumReader + HeaderProvider + BlockIdReader,
    {
        loop {
            let guard = self.restore_lock.lock().await;
            let Some(target) = self.recovery_target(&provider)? else {
                self.ready.store(true, Ordering::Release);
                tracing::info!(target: "bsc::startup_recovery", checkpoint = ?self.checkpoint,
                    "Persisted finalized history restored; waiting for startup head assessment");
                return Ok(());
            };
            tracing::warn!(target: "bsc::startup_recovery", checkpoint = ?self.checkpoint,
                "Waiting to restore persisted finalized history; mining and voting disabled");
            match tokio::time::timeout(ENGINE_TIMEOUT, engine.fork_choice_updated(target, None))
                .await
            {
                Ok(Ok(response)) => match response.payload_status.status {
                    PayloadStatusEnum::Invalid { validation_error } => {
                        eyre::bail!(
                            "BSC startup recovery: Engine rejected finalized recovery: {validation_error}"
                        );
                    }
                    // VALID acknowledges an FCU. Re-read execution and finality before signing.
                    PayloadStatusEnum::Valid if self.recovery_target(&provider)?.is_none() => {
                        continue
                    }
                    _ => {}
                },
                Ok(Err(error)) => {
                    eyre::bail!("BSC startup recovery: Engine request failed: {error}");
                }
                Err(_) => tracing::warn!(target: "bsc::startup_recovery",
                    "Finalized recovery request timed out; mining and voting remain disabled"),
            }
            drop(guard);
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
    }
    async fn supersede_head(
        &self,
        header: &Header,
        td: Option<U256>,
        justified: u64,
        spec: std::sync::Arc<BscChainSpec>,
    ) -> eyre::Result<()> {
        let _guard = self.restore_lock.lock().await;
        if self.head.is_none_or(|head| head.hash == header.hash_slow()) {
            self.head_resolved.store(true, Ordering::Release);
            return Ok(());
        }
        let Some(saved) = &self.head_score else { return Ok(()) };
        let saved_justified = saved.justified.or_else(|| {
            crate::shared::get_snapshot_provider()
                .and_then(|snapshots| snapshots.snapshot_by_hash(&saved.header.hash_slow()))
                .map(|snapshot| snapshot.vote_data.target_number)
        });
        let Some(saved_justified) = saved_justified else { return Ok(()) };
        let rule = BscForkChoiceRule::new(spec);
        if rule.is_need_reorg(
            &HeaderForForkchoice::new(header, td, justified),
            &HeaderForForkchoice::new(&saved.header, saved.td, saved_justified),
        )? {
            self.head_resolved.store(true, Ordering::Release);
        }
        Ok(())
    }
}

/// Shared signing gate. The launcher installs it before any BSC components can start.
pub(crate) fn is_ready() -> bool {
    RECOVERY.get().is_none_or(|recovery| {
        recovery.is_ready() &&
            recovery.head_resolved.load(Ordering::Acquire) &&
            NETWORK_READY.load(Ordering::Acquire)
    })
}

/// Restore the saved checkpoint through the running Engine before enabling local signing.
/// Returns after recovery; the caller runs this as a critical task so conflicts stop the node.
pub async fn run<P>(provider: P, engine: ConsensusEngineHandle<BscPayloadTypes>) -> eyre::Result<()>
where
    P: BlockNumReader + HeaderProvider + BlockIdReader,
{
    let recovery = RECOVERY
        .get()
        .ok_or_else(|| eyre::eyre!("BSC startup recovery was not initialized by the launcher"))?;
    if !recovery.is_ready() {
        recovery.run(provider, engine).await?;
    }
    Ok(())
}

fn capture_checkpoint<N: ProviderNodeTypes>(
    factory: &ProviderFactory<N>,
) -> eyre::Result<Option<BlockNumHash>> {
    let provider = factory.database_provider_ro()?;
    let saved = provider
        .get_metadata(METADATA_KEY)?
        .map(|bytes| serde_json::from_slice::<BlockNumHash>(&bytes))
        .transpose()
        .map_err(|error| {
            eyre::eyre!("BSC startup recovery: invalid finalized metadata: {error}")
        })?;
    if let Some(checkpoint) = saved {
        eyre::ensure!(
            checkpoint.number > 0 && !checkpoint.hash.is_zero(),
            "BSC startup recovery: invalid finalized checkpoint"
        );
    }
    let finalized = provider.last_finalized_block_number()?.filter(|number| *number > 0);
    let checkpoint = match (saved, finalized) {
        (Some(saved), Some(number)) if number >= saved.number => {
            match provider.sealed_header(saved.number) {
                Ok(Some(previous)) => {
                    eyre::ensure!(
                        previous.hash() == saved.hash,
                        "BSC startup recovery: finalized hash conflict at #{}: expected {}, got {}",
                        saved.number,
                        saved.hash,
                        previous.hash(),
                    );
                }
                Ok(None) | Err(ProviderError::BlockExpired { .. }) => {
                    // With `--minimal` (`prune.segments.header_history`), the previous startup's
                    // finalized header ages out of the bottom of `StaticFileSegment::Headers`
                    // while finality advances past it. Distinguish bottom-pruned header history
                    // (`saved.number < earliest_header`) from a top-down unwind or stale
                    // `ChainState` pointer (`earliest_header <= saved.number`).
                    let earliest_header = factory
                        .static_file_provider()
                        .get_lowest_range_start(StaticFileSegment::Headers);
                    let pruned_past_saved =
                        earliest_header.is_some_and(|earliest| saved.number < earliest);

                    // Storage healing may not have lowered ChainState yet. The saved hash is
                    // enough to recover this checkpoint, but not to authenticate a newer one
                    // unless the old header was pruned from the bottom by header-history pruning.
                    eyre::ensure!(
                        number == saved.number || pruned_past_saved,
                        "BSC startup recovery: missing saved finalized header #{}",
                        saved.number
                    );
                    if number > saved.number && pruned_past_saved {
                        tracing::info!(
                            target: "bsc::startup_recovery",
                            saved = saved.number,
                            finalized = number,
                            earliest_header,
                            "Saved startup finalized header was pruned by header history; advancing checkpoint"
                        );
                    }
                }
                Err(error) => return Err(error.into()),
            }
            if number == saved.number {
                Some(saved)
            } else {
                Some(read_checkpoint(&provider, number)?)
            }
        }
        (Some(saved), _) => Some(saved),
        (None, Some(number)) => Some(read_checkpoint(&provider, number)?),
        (None, None) => None,
    };
    drop(provider);
    if checkpoint != saved {
        let provider = factory.database_provider_rw()?;
        provider.write_metadata(
            METADATA_KEY,
            serde_json::to_vec(&checkpoint.expect("new checkpoint exists"))?,
        )?;
        provider.commit()?;
    }
    Ok(checkpoint)
}

pub(super) fn read_checkpoint(
    provider: &impl HeaderProvider,
    number: u64,
) -> eyre::Result<BlockNumHash> {
    let header = provider.sealed_header(number)?.ok_or_else(|| {
        eyre::eyre!("BSC startup recovery: missing persisted finalized header #{number}")
    })?;
    Ok(BlockNumHash { number, hash: header.hash() })
}

/// Complete one successful network-head assessment before either signer can run.
pub(crate) fn network_ready(head: alloy_eips::BlockNumHash) {
    if !NETWORK_READY.swap(true, Ordering::AcqRel) {
        tracing::info!(target: "bsc::startup_sync", number = head.number, hash = %head.hash,
            "Network head assessed; startup network signing gate released");
    }
}

/// The captured checkpoint remains a safety floor even before Engine restores its marker.
pub(crate) fn finalized_checkpoint() -> Option<BlockNumHash> {
    RECOVERY.get().and_then(|recovery| recovery.checkpoint)
}

/// Snapshot checkpoints are sparse and headers may live only in static files. The latest
/// applicable attestation determines justified height; use the same parser/target rule as
/// Snapshot::update_attestation while walking the already executed canonical history.
fn capture_justified<P>(
    provider: &P,
    mut header: Header,
    snapshots: &dyn SnapshotProvider,
    spec: std::sync::Arc<BscChainSpec>,
) -> eyre::Result<Option<u64>>
where
    P: HeaderProvider<Header = Header>,
{
    let parlia = Parlia::new(spec.clone(), DEFAULT_EPOCH_LENGTH);
    let mut pending = Vec::new();
    for _ in 0..crate::node::network::block_import::fork_recover::MAX_FORK_DEPTH {
        let anchor = if let Some(snapshot) = snapshots.snapshot_by_hash(&header.hash_slow()) {
            let justified = if snapshot.vote_data.target_hash.is_zero() {
                0
            } else {
                snapshot.vote_data.target_number
            };
            Some((snapshot.epoch_num, justified))
        } else if header.number == 0 {
            Some((DEFAULT_EPOCH_LENGTH, 0))
        } else {
            None
        };
        if let Some((epoch, justified)) = anchor {
            return justified_from_anchor(&parlia, &pending, epoch, justified).map(Some);
        }

        if pending.is_empty() && !spec.is_luban_active_at_block(header.number) {
            return Ok(Some(0));
        }
        // Defer decoding only when the epoch can change the layout of the vote bytes. Once
        // deferred, keep the intervening ancestry to replay the epoch transitions from an anchor.
        let defer = !pending.is_empty() || vote_layout_depends_on_epoch(&header);
        if !defer {
            if let Some(target) = justified_from_header(&parlia, &header, DEFAULT_EPOCH_LENGTH)? {
                return Ok(Some(target));
            }
        }
        let Some(parent) = provider.sealed_header(header.number - 1)? else { return Ok(None) };
        eyre::ensure!(
            parent.hash() == header.parent_hash,
            "persisted executed head ancestry conflict"
        );
        if defer {
            pending.push(header);
        }
        header = parent.header().clone();
    }
    Ok(None)
}

fn vote_layout_depends_on_epoch(header: &Header) -> bool {
    if header.extra_data.len() <= EXTRA_VANITY_LEN + EXTRA_SEAL_LEN {
        return false;
    }
    let default_boundary = header.number.is_multiple_of(DEFAULT_EPOCH_LENGTH);
    [LORENTZ_EPOCH_LENGTH, MAXWELL_EPOCH_LENGTH]
        .into_iter()
        .any(|epoch| header.number.is_multiple_of(epoch) != default_boundary)
}

/// The anchor's epoch already applies to its child. Advance epochs oldest first, then inspect
/// votes newest first so older votes cannot override the first applicable vote or error.
fn justified_from_anchor(
    parlia: &Parlia<BscChainSpec>,
    headers: &[Header],
    mut epoch: u64,
    anchor_justified: u64,
) -> eyre::Result<u64> {
    if headers.is_empty() {
        return Ok(anchor_justified);
    }
    eyre::ensure!(epoch != 0, "invalid zero epoch length in persisted Parlia snapshot");
    let mut epochs = Vec::with_capacity(headers.len());
    epochs.push(epoch);
    for pair in headers.windows(2).rev() {
        let parent = &pair[1];
        epoch = next_epoch_length(
            epoch,
            pair[0].number,
            parlia.spec.is_lorentz_active_at_timestamp(parent.number, parent.timestamp),
            parlia.spec.is_maxwell_active_at_timestamp(parent.number, parent.timestamp),
        );
        epochs.push(epoch);
    }
    for (header, epoch) in headers.iter().zip(epochs.into_iter().rev()) {
        if let Some(target) = justified_from_header(parlia, header, epoch)? {
            return Ok(target);
        }
    }
    Ok(anchor_justified)
}

fn justified_from_header(
    parlia: &Parlia<BscChainSpec>,
    header: &Header,
    epoch: u64,
) -> eyre::Result<Option<u64>> {
    let Some(attestation) = parlia.get_vote_attestation_from_header(header, epoch)? else {
        return Ok(None);
    };
    let data = attestation.data;
    if parlia.spec.is_fermi_active_at_timestamp(header.number, header.timestamp) ||
        (data.target_number.checked_add(1) == Some(header.number) &&
            data.target_hash == header.parent_hash)
    {
        return Ok(Some(if data.target_hash.is_zero() { 0 } else { data.target_number }));
    }
    Ok(None)
}

struct PersistedHead {
    header: Header,
    td: Option<U256>,
    justified: Option<u64>,
}

/// Only an executed head selected by the normal Parlia rule may supersede an unfinalized
/// persisted tip. Coordinate this decision with restoration of the finalized checkpoint.
pub(crate) async fn supersede_persisted_head(
    header: &Header,
    td: Option<U256>,
    justified: u64,
    spec: std::sync::Arc<BscChainSpec>,
) -> eyre::Result<()> {
    let Some(recovery) = RECOVERY.get() else { return Ok(()) };
    recovery.supersede_head(header, td, justified, spec).await
}

/// An unfinalized durable head is a recovery candidate, never an Engine sync target by itself.
pub(crate) fn unresolved_persisted_head() -> Option<BlockNumHash> {
    RECOVERY
        .get()
        .filter(|recovery| !recovery.head_resolved.load(Ordering::Acquire))
        .and_then(|recovery| recovery.head)
}

/// Executed canonical ancestry is sufficient to recover the durable tip without a peer claim.
pub(crate) fn confirm_persisted_ancestor<P>(provider: &P) -> eyre::Result<()>
where
    P: reth_provider::BlockHashReader + BlockNumReader,
{
    let Some(recovery) = RECOVERY.get() else { return Ok(()) };
    if let Some(saved) = recovery.head {
        if provider.chain_info()?.best_number >= saved.number &&
            provider.block_hash(saved.number)? == Some(saved.hash)
        {
            recovery.head_resolved.store(true, Ordering::Release);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use alloy_primitives::B256;
    use alloy_rpc_types_engine::PayloadStatus;
    use reth_engine_primitives::{BeaconEngineMessage, OnForkChoiceUpdated};
    use reth_primitives_traits::SealedHeader;
    use reth_provider::{
        providers::BlockchainProvider,
        test_utils::{create_test_provider_factory, insert_headers, MockNodeTypesWithDB},
        CanonChainTracker, ChainStateBlockWriter, StaticFileWriter,
    };
    use tokio::sync::mpsc;

    fn header(number: u64) -> SealedHeader<Header> {
        let mut parent = B256::ZERO;
        for number in 0..number {
            parent = Header { number, parent_hash: parent, ..Default::default() }.hash_slow();
        }
        SealedHeader::seal_slow(Header { number, parent_hash: parent, ..Default::default() })
    }

    fn checkpoint(number: u64) -> BlockNumHash {
        BlockNumHash { number, hash: header(number).hash() }
    }

    fn write_header(factory: &ProviderFactory<MockNodeTypesWithDB>, header: &SealedHeader<Header>) {
        let files = factory.static_file_provider();
        let mut start = files
            .get_highest_static_file_block(StaticFileSegment::Headers)
            .map_or(0, |number| number + 1);
        if start > header.number {
            let mut writer = files.latest_writer(StaticFileSegment::Headers).unwrap();
            writer.prune_headers(start - header.number).unwrap();
            writer.commit().unwrap();
            start = header.number;
        }
        let mut headers = (start..header.number).map(self::header).collect::<Vec<_>>();
        headers.push(header.clone());
        insert_headers(factory, &headers);
    }

    fn write_finalized(factory: &ProviderFactory<MockNodeTypesWithDB>, number: u64) {
        let provider = factory.database_provider_rw().unwrap();
        provider.save_finalized_block_number(number).unwrap();
        provider.commit().unwrap();
    }

    #[test]
    fn captures_before_unwind_and_survives_repeated_restart() {
        let factory = create_test_provider_factory();
        // The persisted block tip is ahead of finality, which is ahead of the partial trie.
        write_header(&factory, &header(64));
        write_finalized(&factory, 21);
        assert_eq!(capture_checkpoint(&factory).unwrap(), Some(checkpoint(21)));

        // Reth's startup unwind lowers finalized and removes the original finalized header.
        let provider = factory.database_provider_rw().unwrap();
        provider.save_finalized_block_number(16).unwrap();
        provider.commit().unwrap();
        let files = factory.static_file_provider();
        let mut writer = files.latest_writer(StaticFileSegment::Headers).unwrap();
        writer.prune_headers(64 - 16).unwrap();
        writer.commit().unwrap();
        drop(writer);
        assert_eq!(capture_checkpoint(&factory).unwrap(), Some(checkpoint(21)));
        assert_eq!(capture_checkpoint(&factory).unwrap(), Some(checkpoint(21)));

        // A stale ChainState pointer can outlive its static-file header before storage healing.
        write_finalized(&factory, 21);
        assert_eq!(capture_checkpoint(&factory).unwrap(), Some(checkpoint(21)));
        write_finalized(&factory, 22);
        assert_eq!(
            capture_checkpoint(&factory).unwrap_err().to_string(),
            "BSC startup recovery: missing saved finalized header #21"
        );
        write_finalized(&factory, 16);

        // The executed head, rather than stale persisted headers, determines recovery readiness.
        let provider = BlockchainProvider::with_latest(factory, header(16)).unwrap();
        let recovery = StartupRecovery::new(Some(checkpoint(21)));
        let target = recovery.recovery_target(&provider).unwrap().unwrap();
        assert_eq!(target.head_block_hash, checkpoint(21).hash);
        assert_eq!(target.finalized_block_hash, checkpoint(21).hash);
        assert!(!recovery.is_ready());
    }

    #[tokio::test]
    async fn verified_lower_head_can_supersede_unfinalized_tip() {
        let factory = create_test_provider_factory();
        write_header(&factory, &header(30));
        let provider = BlockchainProvider::with_latest(factory, header(28)).unwrap();
        provider.set_finalized(header(21));
        let mut recovery = StartupRecovery::new(Some(checkpoint(21)));
        recovery.head = Some(checkpoint(30));
        recovery.head_score = Some(PersistedHead {
            header: header(30).header().clone(),
            td: Some(U256::from(60)),
            justified: Some(22),
        });
        recovery.head_resolved.store(false, Ordering::Release);
        // Merely receiving a lower peer head cannot discard the durable tip.
        assert!(!recovery.head_resolved.load(Ordering::Acquire));
        recovery
            .supersede_head(
                header(28).header(),
                Some(U256::from(56)),
                27,
                std::sync::Arc::new(BscChainSpec::from(crate::chainspec::bsc_rialto::bsc_qanet())),
            )
            .await
            .unwrap();
        assert!(recovery.head_resolved.load(Ordering::Acquire));
        assert!(recovery.recovery_target(&provider).unwrap().is_none());
        assert_eq!(provider.finalized_block_num_hash().unwrap(), Some(checkpoint(21)));
    }

    #[test]
    fn captures_justified_from_static_headers_without_a_snapshot_at_the_tip() {
        let factory = create_test_provider_factory();
        let mut parent = B256::ZERO;
        let mut headers = Vec::<SealedHeader<Header>>::new();
        for number in 0..=30 {
            let mut header = Header { number, parent_hash: parent, ..Default::default() };
            if number == 23 {
                let attestation = crate::consensus::parlia::VoteAttestation {
                    vote_address_set: 0,
                    agg_signature: Default::default(),
                    data: crate::consensus::parlia::VoteData {
                        source_number: 21,
                        source_hash: headers[21].hash(),
                        target_number: 22,
                        target_hash: parent,
                    },
                    extra: Default::default(),
                };
                let mut extra = vec![0; crate::consensus::parlia::EXTRA_VANITY_LEN];
                extra.extend(alloy_rlp::encode(attestation));
                extra.extend([0; crate::consensus::parlia::EXTRA_SEAL_LEN]);
                header.extra_data = extra.into();
            }
            let header = SealedHeader::seal_slow(header);
            parent = header.hash();
            headers.push(header);
        }
        insert_headers(&factory, &headers);
        let snapshots = DbSnapshotProvider::new(factory.db_ref().clone(), 2048);
        let provider = factory.database_provider_ro().unwrap();
        assert_eq!(
            capture_justified(
                &provider,
                headers[30].header().clone(),
                &snapshots,
                std::sync::Arc::new(BscChainSpec::from(crate::chainspec::bsc_rialto::bsc_qanet()))
            )
            .unwrap(),
            Some(22)
        );
    }

    // Headers live in static files. A fresh provider for each call has no warm snapshot cache.
    fn restart_result(
        tip: u64,
        checkpoint: Option<(u64, u64)>,
        mut configure: impl FnMut(&mut Header),
    ) -> eyre::Result<Option<u64>> {
        let factory = create_test_provider_factory();
        let spec =
            std::sync::Arc::new(BscChainSpec::from(crate::chainspec::bsc_rialto::bsc_qanet()));
        let mut headers = Vec::new();
        let mut parent_hash = B256::ZERO;
        for number in 0..=tip {
            let mut header = Header {
                number,
                parent_hash,
                timestamp: 1_754_967_101 + number,
                ..Default::default()
            };
            configure(&mut header);
            let sealed = SealedHeader::seal_slow(header);
            parent_hash = sealed.hash();
            headers.push(sealed);
        }
        if let Some((number, epoch)) = checkpoint {
            let writer = DbSnapshotProvider::new(factory.db_ref().clone(), 8);
            let mut snapshot = crate::consensus::parlia::Snapshot::new(
                vec![],
                number,
                headers[number as usize].hash(),
                epoch,
                None,
            );
            snapshot.vote_data.target_number = number - 1;
            snapshot.vote_data.target_hash = headers[number as usize - 1].hash();
            writer.insert(snapshot);
        }
        insert_headers(&factory, &headers);
        let snapshots = DbSnapshotProvider::new(factory.db_ref().clone(), 8);
        let provider = factory.database_provider_ro()?;
        capture_justified(&provider, headers.last().unwrap().header().clone(), &snapshots, spec)
    }

    fn vote_for_parent(header: &Header) -> Vec<u8> {
        use crate::consensus::parlia::{VoteAttestation, VoteData};
        alloy_rlp::encode(VoteAttestation::new_with_vote_data(VoteData {
            target_number: header.number - 1,
            target_hash: header.parent_hash,
            ..Default::default()
        }))
    }

    fn set_vote_bytes(header: &mut Header, rotation: bool, vote: &[u8]) {
        let mut extra = vec![0; EXTRA_VANITY_LEN];
        if rotation {
            extra.push(1); // one address and its BLS vote key
            extra.extend([0x42; crate::consensus::parlia::VALIDATOR_BYTES_LEN_AFTER_LUBAN]);
            extra.push(1); // Bohr turn length
        }
        extra.extend_from_slice(vote);
        extra.extend([0; EXTRA_SEAL_LEN]);
        header.extra_data = extra.into();
    }

    #[test]
    fn restart_at_215_recovers_the_latest_vote_across_rotation_200() {
        for (with_vote, expected) in [(false, 190), (true, 199)] {
            let result = restart_result(215, None, |header| match header.number {
                191 => set_vote_bytes(header, false, &vote_for_parent(header)),
                200 => {
                    let vote = if with_vote { vote_for_parent(header) } else { Vec::new() };
                    set_vote_bytes(header, true, &vote);
                }
                _ => {}
            });
            assert_eq!(result.unwrap(), Some(expected));
        }
    }

    #[test]
    fn restart_applies_epoch_changes_at_500_and_1000() {
        // #600 ceases to be a rotation after the Lorentz transition; #1500 after Maxwell.
        for (number, rotation) in [(500, true), (600, false), (1000, true), (1500, false)] {
            let result = restart_result(number, None, |header| {
                if header.number == number {
                    set_vote_bytes(header, rotation, &vote_for_parent(header));
                }
            });
            assert_eq!(result.unwrap(), Some(number - 1), "block #{number}");
        }
    }

    #[test]
    fn restart_uses_a_persisted_parent_epoch_after_maxwell_activation() {
        // Lorentz was active at #499, but Maxwell activates after #1024. #1500 still uses 500.
        for (with_vote, expected) in [(false, 1023), (true, 1499)] {
            let result = restart_result(1500, Some((1024, LORENTZ_EPOCH_LENGTH)), |header| {
                header.timestamp =
                    if header.number <= 1024 { 1_754_967_081 } else { 1_754_967_101 };
                if header.number == 1500 {
                    let vote = if with_vote { vote_for_parent(header) } else { Vec::new() };
                    set_vote_bytes(header, true, &vote);
                }
            });
            assert_eq!(result.unwrap(), Some(expected));
        }
    }

    #[test]
    fn restart_propagates_invalid_votes_and_conflicting_ancestry() {
        let invalid = restart_result(215, None, |header| {
            if header.number == 200 {
                set_vote_bytes(header, true, &[0xff]);
            }
        });
        assert_eq!(invalid.unwrap_err().to_string(), "invalid attestation");

        let conflict = restart_result(215, None, |header| {
            if header.number == 200 {
                set_vote_bytes(header, true, &[]);
            }
            if header.number == 199 {
                header.parent_hash = B256::ZERO;
            }
        });
        assert_eq!(conflict.unwrap_err().to_string(), "persisted executed head ancestry conflict");
    }

    #[test]
    fn epoch_guard_persists_advances_and_rejects_regression() {
        let factory = create_test_provider_factory();
        for number in [21, 30] {
            write_header(&factory, &header(number));
            write_finalized(&factory, number);
            persist_guard(&factory, checkpoint(number)).unwrap();
            assert_eq!(capture_checkpoint(&factory).unwrap(), Some(checkpoint(number)));
        }
        assert_eq!(
            persist_guard(&factory, checkpoint(21)).unwrap_err().to_string(),
            "stale guarded floor"
        );
        write_finalized(&factory, 21);
        assert_eq!(
            persist_guard(&factory, checkpoint(21)).unwrap_err().to_string(),
            "conflicting startup finality marker"
        );
        assert_eq!(capture_checkpoint(&factory).unwrap(), Some(checkpoint(30)));
    }

    #[test]
    fn advances_saved_checkpoint_only_on_matching_history() {
        let factory = create_test_provider_factory();
        write_header(&factory, &header(21));
        write_finalized(&factory, 21);
        capture_checkpoint(&factory).unwrap();
        write_header(&factory, &header(30));
        write_finalized(&factory, 30);
        assert_eq!(capture_checkpoint(&factory).unwrap(), Some(checkpoint(30)));

        let conflicting =
            SealedHeader::seal_slow(Header { number: 30, timestamp: 1, ..Default::default() });
        write_header(&factory, &conflicting);
        assert_eq!(
            capture_checkpoint(&factory).unwrap_err().to_string(),
            format!(
                "BSC startup recovery: finalized hash conflict at #30: expected {}, got {}",
                checkpoint(30).hash,
                conflicting.hash(),
            )
        );
        let saved =
            factory.database_provider_ro().unwrap().get_metadata(METADATA_KEY).unwrap().unwrap();
        assert_eq!(serde_json::from_slice::<BlockNumHash>(&saved).unwrap(), checkpoint(30));
    }

    #[test]
    fn first_start_and_genesis_finality_need_no_marker_or_sync() {
        let factory = create_test_provider_factory();
        assert_eq!(capture_checkpoint(&factory).unwrap(), None);
        write_finalized(&factory, 0);
        assert_eq!(capture_checkpoint(&factory).unwrap(), None);
        assert!(factory
            .database_provider_ro()
            .unwrap()
            .get_metadata(METADATA_KEY)
            .unwrap()
            .is_none());
        assert!(StartupRecovery::new(None).is_ready());
    }

    #[test]
    fn refuses_missing_finalized_header_and_invalid_metadata() {
        let factory = create_test_provider_factory();
        write_finalized(&factory, 21);
        assert_eq!(
            capture_checkpoint(&factory).unwrap_err().to_string(),
            "BSC startup recovery: missing persisted finalized header #21"
        );
        let provider = factory.database_provider_rw().unwrap();
        provider.write_metadata(METADATA_KEY, b"{".to_vec()).unwrap();
        provider.commit().unwrap();
        assert_eq!(
            capture_checkpoint(&factory).unwrap_err().to_string(),
            "BSC startup recovery: invalid finalized metadata: EOF while parsing an object at line 1 column 1"
        );
        let provider = factory.database_provider_rw().unwrap();
        provider
            .write_metadata(
                METADATA_KEY,
                serde_json::to_vec(&BlockNumHash { number: 21, hash: B256::ZERO }).unwrap(),
            )
            .unwrap();
        provider.commit().unwrap();
        assert_eq!(
            capture_checkpoint(&factory).unwrap_err().to_string(),
            "BSC startup recovery: invalid finalized checkpoint"
        );
    }

    #[test]
    fn header_presence_and_height_do_not_prove_executed_recovery() {
        let factory = create_test_provider_factory();
        write_header(&factory, &header(21));
        let provider = BlockchainProvider::with_latest(factory, header(16)).unwrap();
        let recovery = StartupRecovery::new(Some(checkpoint(21)));
        assert!(recovery.recovery_target(&provider).unwrap().is_some());
        assert!(!recovery.is_ready());

        provider.set_canonical_head(header(21));
        assert!(
            recovery.recovery_target(&provider).unwrap().is_some(),
            "finality still needs restoring"
        );
        provider.set_finalized(header(21));
        assert!(recovery.recovery_target(&provider).unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn syncing_valid_and_connected_engine_cannot_bypass_recovery() {
        let factory = create_test_provider_factory();
        write_header(&factory, &header(21));
        let provider = BlockchainProvider::with_latest(factory, header(16)).unwrap();
        let recovery = StartupRecovery::new(Some(checkpoint(21)));
        let (sender, mut requests) = mpsc::unbounded_channel();
        let work = recovery.run(provider.clone(), ConsensusEngineHandle::new(sender));
        tokio::pin!(work);

        for status in [PayloadStatusEnum::Syncing, PayloadStatusEnum::Valid] {
            let request = tokio::select! {
                request = requests.recv() => request.unwrap(),
                result = &mut work => panic!("recovery completed early: {result:?}"),
            };
            let BeaconEngineMessage::ForkchoiceUpdated { state, tx, .. } = request else {
                panic!("expected FCU")
            };
            assert_eq!(state.head_block_hash, checkpoint(21).hash);
            assert_eq!(state.safe_block_hash, checkpoint(21).hash);
            assert_eq!(state.finalized_block_hash, checkpoint(21).hash);
            tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(status, None)))).unwrap();
            assert!(futures::poll!(&mut work).is_pending());
            assert!(!recovery.is_ready());
            tokio::time::advance(RETRY_INTERVAL).await;
        }

        // Replaying the correct history and restoring Engine finality releases signing.
        provider.set_canonical_head(header(21));
        provider.set_finalized(header(21));
        work.await.unwrap();
        assert!(recovery.is_ready());
    }

    #[tokio::test]
    async fn wrong_hash_at_finalized_height_fails_closed() {
        let factory = create_test_provider_factory();
        let conflicting =
            SealedHeader::seal_slow(Header { number: 21, timestamp: 1, ..Default::default() });
        write_header(&factory, &conflicting);
        let provider = BlockchainProvider::with_latest(factory, conflicting.clone()).unwrap();
        provider.set_finalized(conflicting.clone());
        let recovery = StartupRecovery::new(Some(checkpoint(21)));
        let (sender, mut requests) = mpsc::unbounded_channel();
        assert_eq!(
            recovery
                .run(provider, ConsensusEngineHandle::new(sender))
                .await
                .unwrap_err()
                .to_string(),
            format!(
                "BSC startup recovery: finalized hash conflict at #21: expected {}, got {}",
                checkpoint(21).hash,
                conflicting.hash(),
            )
        );
        assert!(!recovery.is_ready());
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn higher_conflicting_engine_finality_cannot_release_signing() {
        let factory = create_test_provider_factory();
        write_header(&factory, &header(24));
        let provider = BlockchainProvider::with_latest(factory, header(24)).unwrap();
        let conflicting =
            SealedHeader::seal_slow(Header { number: 22, timestamp: 1, ..Default::default() });
        provider.set_finalized(conflicting.clone());
        let recovery = StartupRecovery::new(Some(checkpoint(21)));
        let (sender, mut requests) = mpsc::unbounded_channel();
        let error = recovery.run(provider, ConsensusEngineHandle::new(sender)).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "BSC startup recovery: Engine finalized hash conflict at #22: canonical {}, marker {}",
                header(22).hash(),
                conflicting.hash(),
            )
        );
        assert!(!recovery.is_ready());
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn higher_canonical_engine_finality_releases_signing() {
        let factory = create_test_provider_factory();
        write_header(&factory, &header(24));
        let provider = BlockchainProvider::with_latest(factory, header(24)).unwrap();
        provider.set_finalized(header(22));
        let recovery = StartupRecovery::new(Some(checkpoint(21)));
        let (sender, mut requests) = mpsc::unbounded_channel();
        recovery.run(provider, ConsensusEngineHandle::new(sender)).await.unwrap();
        assert!(recovery.is_ready());
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn missing_higher_engine_finality_header_keeps_signing_gated() {
        let factory = create_test_provider_factory();
        write_header(&factory, &header(21));
        let provider = BlockchainProvider::with_latest(factory, header(24)).unwrap();
        provider.set_finalized(header(22));
        let recovery = StartupRecovery::new(Some(checkpoint(21)));
        let (sender, mut requests) = mpsc::unbounded_channel();
        let error = recovery.run(provider, ConsensusEngineHandle::new(sender)).await.unwrap_err();
        assert!(error.to_string().contains("missing canonical header at Engine finalized #22"));
        assert!(!recovery.is_ready());
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn already_restored_startup_needs_no_engine_request_or_runtime_write() {
        let factory = create_test_provider_factory();
        write_header(&factory, &header(21));
        write_finalized(&factory, 21);
        let saved = capture_checkpoint(&factory).unwrap();
        let provider = BlockchainProvider::with_latest(factory.clone(), header(64)).unwrap();
        let recovery = StartupRecovery::new(saved);
        let (sender, mut requests) = mpsc::unbounded_channel();
        recovery.run(provider.clone(), ConsensusEngineHandle::new(sender)).await.unwrap();
        assert!(recovery.is_ready());
        assert!(requests.try_recv().is_err());

        // Readiness remains an atomic load as the ordinary executed head advances.
        for number in 65..=100 {
            provider.set_canonical_head(header(number));
            assert!(recovery.is_ready());
        }
        assert_eq!(
            factory.database_provider_ro().unwrap().last_finalized_block_number().unwrap(),
            Some(21)
        );
        assert_eq!(capture_checkpoint(&factory).unwrap(), saved);
    }

    #[tokio::test]
    async fn engine_rejection_keeps_signing_disabled() {
        let provider =
            BlockchainProvider::with_latest(create_test_provider_factory(), header(16)).unwrap();
        let recovery = StartupRecovery::new(Some(checkpoint(21)));
        let (sender, mut requests) = mpsc::unbounded_channel();
        let work = recovery.run(provider, ConsensusEngineHandle::new(sender));
        tokio::pin!(work);
        let request = tokio::select! {
            request = requests.recv() => request.unwrap(),
            result = &mut work => panic!("premature recovery: {result:?}"),
        };
        let BeaconEngineMessage::ForkchoiceUpdated { tx, .. } = request else {
            panic!("expected FCU")
        };
        tx.send(Ok(OnForkChoiceUpdated::valid(PayloadStatus::new(
            PayloadStatusEnum::Invalid { validation_error: "checkpoint execution failed".into() },
            None,
        ))))
        .unwrap();
        assert_eq!(
            work.await.unwrap_err().to_string(),
            "BSC startup recovery: Engine rejected finalized recovery: checkpoint execution failed"
        );
        assert!(!recovery.is_ready());
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_retries_the_same_checkpoint_without_enabling_signing() {
        let provider =
            BlockchainProvider::with_latest(create_test_provider_factory(), header(16)).unwrap();
        let recovery = StartupRecovery::new(Some(checkpoint(21)));
        let (sender, mut requests) = mpsc::unbounded_channel();
        let work = recovery.run(provider, ConsensusEngineHandle::new(sender));
        tokio::pin!(work);
        let request = tokio::select! {
            request = requests.recv() => request.unwrap(),
            result = &mut work => panic!("premature recovery: {result:?}"),
        };
        let BeaconEngineMessage::ForkchoiceUpdated { tx: unanswered, .. } = request else {
            panic!("expected FCU")
        };
        tokio::time::advance(ENGINE_TIMEOUT).await;
        assert!(futures::poll!(&mut work).is_pending());
        assert!(!recovery.is_ready());
        tokio::time::advance(RETRY_INTERVAL).await;
        let retry = tokio::select! {
            request = requests.recv() => request.unwrap(),
            result = &mut work => panic!("timeout bypassed recovery: {result:?}"),
        };
        assert!(matches!(retry, BeaconEngineMessage::ForkchoiceUpdated { state, .. }
            if state.head_block_hash == checkpoint(21).hash && state.finalized_block_hash == checkpoint(21).hash));
        assert!(!recovery.is_ready());
        drop(unanswered);
    }

    #[tokio::test]
    async fn cold_start_does_not_need_a_head_or_engine() {
        let provider = reth_provider::test_utils::MockEthProvider::default();
        let recovery = StartupRecovery::new(None);
        let (sender, mut requests) = mpsc::unbounded_channel();
        recovery.run(provider, ConsensusEngineHandle::new(sender)).await.unwrap();
        assert!(recovery.is_ready());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn advances_saved_checkpoint_when_header_history_pruned_past_saved() {
        let base = create_test_provider_factory();
        let static_dir = base.db_ref().path().join("pruned_headers_static_files");
        std::fs::create_dir_all(&static_dir).unwrap();
        let static_files =
            reth_provider::providers::StaticFileProviderBuilder::read_write(&static_dir)
                .with_blocks_per_file_for_segment(StaticFileSegment::Headers, 10)
                .build()
                .unwrap();
        let factory = ProviderFactory::<MockNodeTypesWithDB>::new(
            base.db_ref().clone(),
            base.chain_spec(),
            static_files,
            reth_provider::RocksDBProviderFactory::rocksdb_provider(&base),
            reth_tasks::Runtime::test(),
        )
        .unwrap();

        // Populate three 10-block header jars: 0..=9, 10..=19, 20..=29.
        let headers = (0..=29).map(header).collect::<Vec<_>>();
        insert_headers(&factory, &headers);
        write_finalized(&factory, 5);
        assert_eq!(capture_checkpoint(&factory).unwrap(), Some(checkpoint(5)));

        // Simulate `--minimal` header-history pruning deleting jars below block 20.
        factory
            .static_file_provider()
            .delete_segment_below_block(StaticFileSegment::Headers, 20)
            .unwrap();
        assert_eq!(
            factory.static_file_provider().get_lowest_range_start(StaticFileSegment::Headers),
            Some(20)
        );
        assert!(factory.database_provider_ro().unwrap().sealed_header(5).unwrap().is_none());

        // 1) A stale ChainState pointer past the retained header tip still fails closed, even when
        //    the saved checkpoint itself was bottom-pruned.
        write_finalized(&factory, 35);
        assert_eq!(
            capture_checkpoint(&factory).unwrap_err().to_string(),
            "BSC startup recovery: missing persisted finalized header #35"
        );

        // 2) Once finality points to a retained header, capture_checkpoint advances past the
        //    bottom-pruned saved header and persists the new checkpoint.
        write_finalized(&factory, 25);
        assert_eq!(capture_checkpoint(&factory).unwrap(), Some(checkpoint(25)));
        let saved =
            factory.database_provider_ro().unwrap().get_metadata(METADATA_KEY).unwrap().unwrap();
        assert_eq!(serde_json::from_slice::<BlockNumHash>(&saved).unwrap(), checkpoint(25));

        // 3) A top-down unwind removing a header within the retained window (earliest <= saved)
        //    must still fail closed when ChainState points past the unwound checkpoint.
        let files = factory.static_file_provider();
        let mut writer = files.latest_writer(StaticFileSegment::Headers).unwrap();
        writer.prune_headers(29 - 22).unwrap();
        writer.commit().unwrap();
        drop(writer);
        write_finalized(&factory, 26);
        assert_eq!(
            capture_checkpoint(&factory).unwrap_err().to_string(),
            "BSC startup recovery: missing saved finalized header #25"
        );
    }
}
