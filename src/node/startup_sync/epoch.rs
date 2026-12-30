//! A single independently polled owner for discovery, proof construction and handoff.
use super::{EthRangeFetcher, HEADER_BATCH, INTERVAL};
use crate::{
    chainspec::BscChainSpec,
    consensus::parlia::epoch_proof::{EpochVerifier, EPOCH, MAX_EXTRA},
    node::{network::block_import::config::EpochSyncMode, startup_recovery},
};
use alloy_consensus::Header;
use alloy_eips::{BlockHashOrNumber, BlockNumHash};
use alloy_primitives::B256;
use eyre::{ensure, eyre, Result};
use reth_engine_tree::engine::{BackfillRequest, BackfillResponse, ControlFlow, EngineApiRequest};
use reth_eth_wire::HeadersDirection;
use reth_network_api::{PeerId, Peers};
use reth_provider::{
    BlockIdReader, BlockNumReader, ChainStateBlockReader, DatabaseProviderFactory, HeaderProvider,
    MetadataProvider, MetadataWriter, StageCheckpointReader,
};
use reth_stages_types::StageId;
use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};
use tokio::{sync::oneshot, time::Instant};

const START_GAP: u64 = 4096;
const HANDOFF_GAP: u64 = 1024;
const BATCH: usize = 256;
const SOURCE_LIMIT: usize = 64;
const EPOCH_LIMIT: usize = 8192;

struct ProofChain {
    floor: BlockNumHash,
    verifier: EpochVerifier,
    samples: Vec<BlockNumHash>,
    certificates: Vec<crate::consensus::parlia::epoch_proof::Proof>,
}

impl ProofChain {
    fn new(spec: Arc<BscChainSpec>, floor: BlockNumHash, h: &Header) -> Result<Self> {
        ensure!(floor.number > 0 && h.number == floor.number / EPOCH * EPOCH, "wrong anchor");
        let mut verifier = EpochVerifier::new(spec, h)?;
        verifier.remember(floor)?;
        Ok(Self { floor, verifier, samples: Vec::new(), certificates: Vec::new() })
    }

    fn request(&self, local: u64, upper: u64) -> Option<BackfillRequest> {
        if local < self.floor.number {
            return None;
        }
        let end = self.samples.partition_point(|p| p.number <= upper);
        let target = *self.samples[..end].last()?;
        if target.number.saturating_sub(local) <= HANDOFF_GAP {
            return None;
        }
        Some(BackfillRequest {
            floor: Some(self.floor),
            target: target.hash.into(),
            samples: self.samples[..end].to_vec(),
        })
    }

    async fn extend<F, Fut>(
        &mut self,
        upper: u64,
        remaining: &mut usize,
        mut fetch: F,
    ) -> Result<bool>
    where
        F: FnMut(u64, u64) -> Fut,
        Fut: Future<Output = Result<Vec<Header>>>,
    {
        while self.certificates.len() < EPOCH_LIMIT {
            let epoch = self.verifier.next();
            if upper.saturating_sub(epoch) < 2 {
                break;
            }
            if *remaining == 0 {
                return Ok(true);
            }
            *remaining -= 1;
            let cap = self.verifier.window().min(upper - epoch + 1);
            let mut size = cap.min(3);
            let mut data = Vec::new();
            let proof = loop {
                // Include the direct parent once. Subsequent requests append only the missing
                // suffix.
                let start = epoch - 1 + data.len() as u64;
                let count = size + 1 - data.len() as u64;
                let part = fetch(start, count).await?;
                ensure!(
                    part.len() as u64 == count &&
                        part.iter().enumerate().all(|(i, h)| h.number == start + i as u64 &&
                            h.extra_data.len() <= MAX_EXTRA),
                    "invalid epoch response"
                );
                data.extend(part);
                metrics::counter!("bsc.epoch.headers").increment(count);
                let (parent, window) = data.split_first().expect("positive count");
                if let Some(proof) = self.verifier.verify_with_parent(Some(parent), window)? {
                    break proof;
                }
                if size == cap {
                    return Ok(false);
                }
                size = (size * 2).min(size + HEADER_BATCH).min(cap);
            };
            tracing::trace!(target:"bsc::epoch",previous=?proof.previous,epoch=?proof.epoch,finalized=?proof.finalized,carriers=?proof.carriers,consumed=proof.consumed,"Accepted proof");
            self.samples.push(proof.epoch);
            if proof.epoch != proof.finalized {
                self.samples.push(proof.finalized)
            }
            self.certificates.push(proof);
        }
        Ok(false)
    }
}

#[derive(Default)]
struct Scheduler {
    chain: Option<ProofChain>,
    retries: HashMap<PeerId, (Instant, Duration)>,
    frozen: Option<BlockNumHash>,
    cursor: usize,
    active: bool,
}

impl Scheduler {
    fn defer(&mut self, id: PeerId) {
        if self.retries.len() >= SOURCE_LIMIT && !self.retries.contains_key(&id) {
            if let Some(oldest) = self.retries.iter().min_by_key(|(_, v)| v.0).map(|(id, _)| *id) {
                self.retries.remove(&oldest);
            }
        }
        let wait = self
            .retries
            .get(&id)
            .map_or(Duration::from_secs(30), |v| (v.1 * 2).min(Duration::from_secs(600)));
        self.retries.insert(id, (Instant::now() + wait, wait));
    }

    fn restore<P>(
        &mut self,
        provider: &P,
        floor: BlockNumHash,
        spec: Arc<BscChainSpec>,
    ) -> Result<BlockNumHash>
    where
        P: HeaderProvider<Header = Header> + Clone + Send + Sync + 'static,
    {
        if self.chain.as_ref().is_none_or(|c| c.floor != floor) {
            // The live floor, epoch header and history may all still be in the tree.
            ensure!(
                floor.number > 0 &&
                    provider
                        .sealed_header(floor.number)?
                        .is_some_and(|h| h.hash() == floor.hash),
                "conflicting local finality"
            );
            check_startup_floor(provider, floor)?;
            let height = floor.number / EPOCH * EPOCH;
            let h = provider
                .sealed_header(height)?
                .ok_or_else(|| eyre!("missing local epoch header"))?;
            let mut cache = ProofChain::new(spec, floor, h.header())?;
            let reader = provider.clone();
            cache.verifier.bind_history(Box::new(move |height| {
                if height > floor.number {
                    return Ok(None);
                }
                Ok(reader.sealed_header(height)?.map(|h| h.hash()))
            }));
            self.chain = Some(cache);
            self.frozen = None;
            self.active = false;
        }
        Ok(floor)
    }

    async fn probe<F: Future<Output = Result<Vec<Header>>>>(
        &mut self,
        mut fetch: impl FnMut(BlockHashOrNumber, u64, HeadersDirection) -> F,
        peer: PeerId,
        hash: B256,
        local: u64,
        budget: &mut usize,
    ) -> Result<Option<BackfillRequest>> {
        let chain = self.chain.as_mut().expect("restored before probe");
        let mut reply = fetch(BlockHashOrNumber::Hash(hash), 1, HeadersDirection::Falling).await?;
        let tip = reply.pop().ok_or_else(|| eyre!("missing advertised hash"))?;
        ensure!(
            tip.extra_data.len() <= MAX_EXTRA && tip.hash_slow() == hash,
            "inconsistent peer head"
        );
        let gap = tip.number.saturating_sub(local);
        if gap <= HANDOFF_GAP || (!self.active && gap < START_GAP) {
            return Ok(None);
        }
        self.active = true;
        let before = chain.certificates.len();
        let work = chain.extend(tip.number, budget, |n, count| {
            fetch(BlockHashOrNumber::Number(n), count, HeadersDirection::Rising)
        });
        match tokio::time::timeout(Duration::from_secs(15), work).await {
            Ok(Ok(true)) => return Ok(None),
            Err(_) if chain.certificates.len() > before => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(Err(e)) => {
                // A missing suffix grants no authority beyond the last verified X.
                let Some(prefix) = chain.request(local, tip.number) else { return Err(e) };
                tracing::debug!(target:"bsc::epoch",%peer,%e,"Retaining authenticated prefix");
                return Ok(Some(prefix));
            }
            Ok(Ok(false)) => {}
        }
        Ok(chain.request(local, tip.number))
    }

    async fn handoff<F: Future<Output = Result<Outcome>>>(
        &mut self,
        mode: EpochSyncMode,
        request: BackfillRequest,
        submit: impl FnOnce(BackfillRequest) -> F,
    ) {
        let target = request.verified_target();
        let floor = request.floor;
        tracing::info!(target:"bsc::epoch",?target,?floor,"Verified staged target");
        if mode != EpochSyncMode::Enabled {
            return;
        }
        match submit(request).await {
            Ok(Outcome::Complete) => self.active = false,
            Ok(Outcome::Retry | Outcome::Reauthorize) => {}
            Ok(Outcome::Stop) => {
                tracing::error!(target:"bsc::epoch",?floor,?target,"Suspending conflicting proof chain");
                self.frozen = floor;
            }
            Err(error) => {
                tracing::warn!(target:"bsc::epoch",%error,"Backfill handoff deferred")
            }
        }
    }
}

fn durable_checkpoint(
    db: &(impl ChainStateBlockReader + HeaderProvider + StageCheckpointReader),
) -> Result<(BlockNumHash, u64)> {
    let finish = db.get_stage_checkpoint(StageId::Finish)?.unwrap_or_default().block_number;
    let number = db.last_finalized_block_number()?.unwrap_or_default();
    ensure!(number > 0 && number <= finish, "unavailable durable finality");
    let floor = startup_recovery::read_checkpoint(db, number)?;
    check_startup_floor(db, floor)?;
    Ok((floor, finish))
}

fn check_startup_floor(provider: &impl HeaderProvider, floor: BlockNumHash) -> Result<()> {
    if let Some(saved) = startup_recovery::finalized_checkpoint() {
        ensure!(
            saved.number <= floor.number &&
                provider.sealed_header(saved.number)?.is_some_and(|h| h.hash() == saved.hash),
            "startup marker conflict"
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Complete,
    Retry,
    Reauthorize,
    Stop,
}

fn classify(answer: BackfillResponse, floor: u64, target: u64) -> Outcome {
    match answer {
        Ok(ControlFlow::Continue { block_number }) if block_number == target => Outcome::Complete,
        // Only a committed detached-head unwind is returned as a clean unwind.
        // The pipeline saw the actual local tip after pending persistence drained.
        Ok(ControlFlow::Unwind { target: height, bad_block: None })
            if (floor..target).contains(&height) =>
        {
            Outcome::Reauthorize
        }
        Err("engine busy" | "stale floor" | "invalid target" | "header download stalled") => {
            Outcome::Retry
        }
        _ => Outcome::Stop,
    }
}

async fn submit<P>(provider: &P, request: BackfillRequest) -> Result<Outcome>
where
    P: BlockIdReader
        + BlockNumReader
        + DatabaseProviderFactory<
            Provider: ChainStateBlockReader + HeaderProvider + StageCheckpointReader,
            ProviderRW: MetadataProvider + MetadataWriter + ChainStateBlockReader + HeaderProvider,
        >,
{
    let floor = request.floor.ok_or_else(|| eyre!("missing local finality"))?;
    let target = request.verified_target().ok_or_else(|| eyre!("missing proof target"))?;
    let head = provider.chain_info()?;
    if target.number.saturating_sub(head.best_number) <= HANDOFF_GAP {
        return Ok(Outcome::Retry);
    }
    let engine = crate::shared::get_engine_api_tx().ok_or_else(|| eyre!("engine unavailable"))?;
    let (tx, rx) = oneshot::channel();
    engine.send(EngineApiRequest::Backfill { request, tx }).map_err(|_| eyre!("engine closed"))?;
    // The tree responds only after reconciling the committed pipeline result.
    let answer = rx.await?;
    tracing::info!(target:"bsc::epoch",?answer,?target,?floor,"Backfill returned");
    let result = classify(answer, floor.number, target.number);
    // Engine commits ChainState before dispatch. If we restart before the reply,
    // capture_checkpoint reads it and Pipeline checks its own journal.
    if matches!(result, Outcome::Complete | Outcome::Reauthorize) {
        startup_recovery::persist_guard(provider, floor)?;
    }
    if result == Outcome::Complete {
        let db = provider.database_provider_ro()?;
        let (confirmed, finish) = durable_checkpoint(&db)?;
        ensure!(
            confirmed == floor &&
                finish >= target.number &&
                db.sealed_header(target.number)?.is_some_and(|h| h.hash() == target.hash) &&
                provider.chain_info()?.best_number >= target.number &&
                provider.finalized_block_num_hash()? == Some(floor),
            "unconfirmed completion"
        );
    }
    Ok(result)
}

pub(super) async fn drive<P>(provider: &P, fetcher: &EthRangeFetcher)
where
    P: Clone
        + Send
        + Sync
        + 'static
        + BlockIdReader
        + HeaderProvider<Header = Header>
        + BlockNumReader
        + DatabaseProviderFactory<
            Provider: ChainStateBlockReader
                          + HeaderProvider<Header = Header>
                          + StageCheckpointReader,
            ProviderRW: MetadataProvider + MetadataWriter + ChainStateBlockReader + HeaderProvider,
        >,
{
    let mut state = Scheduler::default();
    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        if !startup_recovery::finality_restored() {
            continue;
        }
        let Ok(Some(live)) = provider.finalized_block_num_hash() else { continue };
        let Ok(info) = provider.chain_info() else { continue };
        let Ok(mut peers) = fetcher.network.get_all_peers().await else { continue };
        if peers.is_empty() {
            continue;
        }
        match state.restore(provider, live, fetcher.chain_spec.clone()) {
            Ok(floor) if state.frozen == Some(floor) => continue,
            Ok(_) => {}
            Err(error) => {
                tracing::debug!(target:"bsc::epoch",%error,"Waiting for local checkpoint");
                continue;
            }
        };
        peers.sort_by_key(|p| (std::cmp::Reverse(p.best_td), p.remote_id));
        let offset = state.cursor % peers.len();
        peers.rotate_left(offset);
        let mut probes = 0;
        let mut remaining = BATCH;
        for peer in peers.into_iter().take(SOURCE_LIMIT) {
            state.cursor = state.cursor.wrapping_add(1);
            let id = peer.remote_id;
            if state.retries.get(&id).is_some_and(|r| r.0 > Instant::now()) {
                continue;
            }
            let hint = fetcher.config.take_hint(id);
            let height = hint.map(|p| p.number).or(peer.best_number);
            let hash = hint.map_or(peer.status.blockhash, |p| p.hash);
            if height.is_some_and(|h| {
                h.saturating_sub(info.best_number) <
                    if state.active { HANDOFF_GAP + 1 } else { START_GAP }
            }) {
                continue;
            }
            probes += 1;
            let fetch = |start, count, direction| fetcher.headers(id, start, count, direction);
            match state.probe(fetch, id, hash, info.best_number, &mut remaining).await {
                Ok(Some(request)) => {
                    state.retries.remove(&id);
                    state
                        .handoff(fetcher.config.args.epoch_sync, request, |req| {
                            submit(provider, req)
                        })
                        .await;
                    break;
                }
                Ok(None) => {
                    state.retries.remove(&id);
                }
                Err(error) => {
                    tracing::debug!(target:"bsc::epoch",%error,peer=%id,"Proof unavailable");
                    state.defer(id);
                }
            }
            if remaining == 0 || probes == 2 {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn epoch_result_requires_an_exact_finish_and_no_bad_block() {
        assert_eq!(
            classify(Ok(ControlFlow::Continue { block_number: 140 }), 100, 140),
            Outcome::Complete
        );
        assert_eq!(
            classify(Ok(ControlFlow::Continue { block_number: 139 }), 100, 140),
            Outcome::Stop
        );
        assert_eq!(
            classify(Ok(ControlFlow::NoProgress { block_number: Some(140) }), 100, 140),
            Outcome::Stop
        );
        assert_eq!(classify(Err("stale floor"), 100, 140), Outcome::Retry);
        assert_eq!(classify(Err("engine busy"), 100, 140), Outcome::Retry);
        assert_eq!(classify(Err("cannot attach at finalized block"), 100, 140), Outcome::Stop);
        assert_eq!(
            classify(Ok(ControlFlow::Unwind { target: 100, bad_block: None }), 100, 140),
            Outcome::Reauthorize
        );
        assert_eq!(
            classify(Ok(ControlFlow::Unwind { target: 99, bad_block: None }), 100, 140),
            Outcome::Stop
        );
        assert_eq!(
            classify(
                Ok(ControlFlow::Unwind {
                    target: 101,
                    bad_block: Some(Box::new(alloy_eips::eip1898::BlockWithParent {
                        parent: B256::ZERO,
                        block: BlockNumHash::new(102, B256::repeat_byte(3))
                    }))
                }),
                100,
                140
            ),
            Outcome::Stop
        );
    }

    #[test]
    fn epoch_handles_a_committed_unwind_above_the_pre_dispatch_tip() {
        // Persistence advanced Headers from 146 to 162 before attachment.
        let reply = Ok(ControlFlow::Unwind { target: 159, bad_block: None });
        assert_eq!(classify(reply, 100, 10000), Outcome::Reauthorize);
        assert_eq!(classify(Err("non-attachment unwind"), 100, 10000), Outcome::Stop);
    }

    #[test]
    fn epoch_retries_remain_bounded_and_admit_new_peers() {
        let mut scheduler = Scheduler::default();
        for _ in 0..SOURCE_LIMIT {
            scheduler.defer(PeerId::random());
        }
        let id = PeerId::random();
        scheduler.defer(id);
        assert_eq!(scheduler.retries.len(), SOURCE_LIMIT);
        assert!(scheduler.retries.contains_key(&id));
    }

    use super::*;
    use crate::chainspec::bsc::bsc_mainnet;
    use std::{collections::BTreeMap, fs, path::PathBuf};

    fn decode(value: serde_json::Value) -> Header {
        let hash: B256 = serde_json::from_value(value["hash"].clone()).unwrap();
        let header: Header = serde_json::from_value(value).unwrap();
        assert_eq!(header.hash_slow(), hash);
        header
    }

    fn chain(anchor: &Header) -> ProofChain {
        ProofChain::new(
            Arc::new(BscChainSpec { inner: bsc_mainnet() }),
            BlockNumHash::new(anchor.number, anchor.hash_slow()),
            anchor,
        )
        .unwrap()
    }

    #[test]
    fn epoch_scheduler_uses_live_headers_without_a_database_checkpoint() {
        use reth_provider::test_utils::MockEthProvider;
        let raw: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../consensus/parlia/epoch_proof/mainnet.json"))
                .unwrap();
        let mut rows = raw.into_iter().map(decode);
        let spec = Arc::new(BscChainSpec { inner: bsc_mainnet() });
        let provider =
            MockEthProvider::<crate::BscPrimitives, _>::new().with_chain_spec((*spec).clone());
        let mut scheduler = Scheduler::default();
        for h in [rows.next().unwrap(), rows.nth(1).unwrap()] {
            let live = BlockNumHash::new(h.number, h.hash_slow());
            provider.add_header(live.hash, h);
            assert_eq!(scheduler.restore(&provider, live, spec.clone()).unwrap(), live);
            assert_eq!(scheduler.chain.as_ref().unwrap().floor, live);
            let conflict = BlockNumHash::new(live.number, B256::ZERO);
            assert!(scheduler.restore(&provider, conflict, spec.clone()).is_err());
            assert_eq!(scheduler.chain.as_ref().unwrap().floor, live);
        }
    }

    #[tokio::test]
    async fn epoch_target_excludes_unproven_tail() {
        let raw: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../consensus/parlia/epoch_proof/mainnet.json"))
                .unwrap();
        let mut rows = raw.into_iter().map(decode);
        let anchor = rows.next().unwrap();
        let mut chain = chain(&anchor);
        let headers: Vec<_> = rows.collect();
        let epoch = headers[1].number;
        let mut remaining = 1;
        let error = chain
            .extend(epoch + 237, &mut remaining, |_, _| {
                std::future::ready(Ok(headers[..2].to_vec()))
            })
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "invalid epoch response");
        assert_eq!(chain.verifier.next(), epoch);
        assert!(chain.samples.is_empty());
        assert_eq!(remaining, 0);
        remaining = 1;
        assert!(!chain
            .extend(epoch + 237, &mut remaining, |start, count| {
                assert_eq!((start, count), (epoch - 1, 4));
                std::future::ready(Ok(headers.clone()))
            })
            .await
            .unwrap());
        assert!(chain.request(anchor.number, epoch + 237).is_none());
        assert!(chain.request(epoch - START_GAP, epoch + 237).is_none());
        let target = BlockNumHash::new(epoch + EPOCH, B256::repeat_byte(9));
        chain.samples.push(target);
        let req = chain.request(anchor.number, target.number + 237).unwrap();
        assert_eq!(req.verified_target(), Some(target));
        assert_eq!(req.samples, vec![BlockNumHash::new(epoch, headers[1].hash_slow()), target]);
        assert!(chain.request(epoch - START_GAP, epoch - 1).is_none());
    }

    #[tokio::test]
    async fn epoch_scheduler_defers_only_terminal_conflicts() {
        let floor = BlockNumHash::new(100, B256::repeat_byte(1));
        let target = BlockNumHash::new(10000, B256::repeat_byte(2));
        let request = BackfillRequest {
            floor: Some(floor),
            target: target.hash.into(),
            samples: vec![target],
        };
        let mut scheduler = Scheduler { active: true, ..Default::default() };
        for mode in [EpochSyncMode::Off, EpochSyncMode::Observe] {
            scheduler
                .handoff(mode, request.clone(), |_| async {
                    panic!("observation must not submit a backfill")
                })
                .await;
        }
        for answer in [
            Err("engine busy"),
            Err("header download stalled"),
            Err("stale floor"),
            Ok(ControlFlow::Unwind { target: 159, bad_block: None }),
            Ok(ControlFlow::Unwind { target: 100, bad_block: None }),
            Err("cannot attach at finalized block"),
        ] {
            let terminal = answer == Err("cannot attach at finalized block");
            scheduler
                .handoff(EpochSyncMode::Enabled, request.clone(), |req| async move {
                    assert_eq!(req.floor, Some(floor));
                    assert_eq!(req.verified_target(), Some(target));
                    Ok(classify(answer, floor.number, target.number))
                })
                .await;
            assert_eq!(scheduler.frozen, terminal.then_some(floor));
        }
    }

    // Exercise the production scheduler with captured mainnet responses. Script only the
    // engine replies here. The real pipeline commit/reopen cases live in Reth's restart tests.
    async fn scheduler_replay(anchor: &Header, rows: &BTreeMap<u64, Header>) {
        let floor = BlockNumHash::new(anchor.number, anchor.hash_slow());
        let target = floor.number + 5 * EPOCH;
        let tip = &rows[&(target + 2)];
        let peer = PeerId::random();
        let cold = || Scheduler { chain: Some(chain(anchor)), ..Default::default() };
        let fetch = |start, count, direction: HeadersDirection| {
            std::future::ready(Ok(match start {
                BlockHashOrNumber::Hash(hash) => {
                    assert_eq!(
                        (hash, count, direction),
                        (tip.hash_slow(), 1, HeadersDirection::Falling)
                    );
                    vec![tip.clone()]
                }
                BlockHashOrNumber::Number(n) => {
                    assert!(direction.is_rising());
                    (n..n + count).map(|i| rows[&i].clone()).collect()
                }
            }))
        };
        for restart in [false, true] {
            let mut scheduler = cold();
            let mut local = floor.number + 4;
            let mut submitted = Vec::new();
            for (pass, reply) in [
                Err("header download stalled"),
                Ok(ControlFlow::Unwind { target: floor.number + 1, bad_block: None }),
                Ok(ControlFlow::Unwind { target: floor.number, bad_block: None }),
                Ok(ControlFlow::Continue { block_number: target }),
            ]
            .into_iter()
            .enumerate()
            {
                if restart && pass == 2 {
                    scheduler = cold();
                }
                assert_eq!(scheduler.frozen, None);
                let mut budget = BATCH;
                let req = scheduler
                    .probe(fetch, peer, tip.hash_slow(), local, &mut budget)
                    .await
                    .unwrap()
                    .expect("scheduler must issue another request");
                assert_eq!(
                    budget,
                    if pass == 0 || (restart && pass == 2) { BATCH - 5 } else { BATCH }
                );
                scheduler
                    .handoff(EpochSyncMode::Enabled, req, |req| {
                        assert_eq!(req.floor, Some(floor));
                        assert_eq!(
                            req.verified_target(),
                            Some(BlockNumHash::new(target, rows[&target].hash_slow()))
                        );
                        submitted.push(local);
                        match &reply {
                            Ok(ControlFlow::Unwind { target, .. }) => local = *target,
                            Ok(ControlFlow::Continue { block_number }) => local = *block_number,
                            _ => {}
                        }
                        std::future::ready(Ok(classify(reply, floor.number, target)))
                    })
                    .await;
                assert_eq!(scheduler.active, pass != 3);
            }
            assert_eq!(
                submitted,
                [floor.number + 4, floor.number + 4, floor.number + 1, floor.number]
            );
            assert_eq!(local, target);
            let mut budget = BATCH;
            assert!(scheduler
                .probe(fetch, peer, tip.hash_slow(), local, &mut budget)
                .await
                .unwrap()
                .is_none());
            println!("scheduler cold_restart={restart} submitted={submitted:?} completed={target}");
        }
    }

    #[tokio::test]
    #[ignore = "requires BSC_EPOCH_REPLAY data and parents from fetch_parents.py"]
    async fn epoch_production_replay() {
        let root =
            PathBuf::from(std::env::var_os("BSC_EPOCH_REPLAY").expect("missing replay data"));
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("data/manifest.json")).unwrap()).unwrap();
        let anchor = decode(manifest["anchor"].clone());
        let tip = decode(manifest["tip"].clone());
        let mut rows = BTreeMap::new();
        for entry in fs::read_dir(root.join("data"))
            .unwrap()
            .chain(fs::read_dir(root.join("parents")).unwrap())
        {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            if name.starts_with("batch-") || name.starts_with("parents-") || name == "extra.json" {
                let raw: Vec<serde_json::Value> =
                    serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                for header in raw.into_iter().map(decode) {
                    assert!(rows.insert(header.number, header).is_none());
                }
            }
        }
        scheduler_replay(&anchor, &rows).await;
        let mut chain = chain(&anchor);
        let mut batches = 0;
        let mut fetched = 0;
        loop {
            let mut remaining = BATCH;
            batches += 1;
            let more = chain
                .extend(tip.number, &mut remaining, |n, count| {
                    fetched += count;
                    std::future::ready(Ok((n..n + count).map(|i| rows[&i].clone()).collect()))
                })
                .await
                .unwrap();
            if !more {
                break;
            }
        }
        let request = chain.request(anchor.number, tip.number).unwrap();
        let mut samples = request.samples.iter();
        for line in fs::read_to_string(root.join("results/epochs.csv")).unwrap().lines().skip(1) {
            let fields: Vec<_> = line.split(',').collect();
            let e = fields[0].parse().unwrap();
            let x = fields[4].parse().unwrap();
            assert_eq!(samples.next(), Some(&BlockNumHash::new(e, fields[2].parse().unwrap())));
            if x > e {
                assert_eq!(samples.next(), Some(&BlockNumHash::new(x, rows[&x].hash_slow())));
            }
        }
        assert_eq!(samples.next(), None);
        assert_eq!((chain.certificates.len(), batches, fetched), (5754, 23, 23019));
        assert_eq!(
            request.verified_target(),
            Some(BlockNumHash::new(141954000, rows[&141954000].hash_slow()))
        );
        assert_ne!(request.target.sync_target(), Some(tip.hash_slow()));
        println!(
            "epochs={} batches={batches} headers={fetched} samples={} target={:?} peer={}",
            chain.certificates.len(),
            request.samples.len(),
            request.target,
            tip.number
        );
    }
}
