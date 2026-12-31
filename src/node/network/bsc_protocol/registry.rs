use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock},
};

use crate::consensus::parlia::vote::VoteEnvelope;
use once_cell::sync::{Lazy, OnceCell};
use parking_lot::Mutex as ParkingMutex;
use tokio::sync::{mpsc, mpsc::UnboundedSender, oneshot, Semaphore};

use reth_network_api::PeerId;

use super::stream::BscCommand;
use crate::node::network::blocks_by_range::{
    BlocksByRangePacket, GetBlocksByRangePacket, MAX_REQUEST_RANGE_BLOCKS_COUNT,
};
use alloy_primitives::{B256, U256};
use reth_network::Peers;
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::time::timeout;

/// Per-peer entry in [`REGISTRY`]. Tracks the negotiated `bsc/n` version so
/// callers can avoid sending v2-only messages (e.g. `GetBlocksByRange`) to a
/// peer that only speaks `bsc/1`.
struct PeerEntry {
    node_id: B256,
    tx: UnboundedSender<BscCommand>,
    /// Negotiated bsc subprotocol version (1 or 2).
    version: u8,
    is_evn: bool,
    relay: Arc<OnceCell<SessionVotes>>,
    /// Last TD reported by this session, for vote filtering only.
    relay_td: Option<U256>,
}

const RELAY_BACKLOG: usize = 128;

/// A fresh handshake resets both known votes and outstanding send capacity.
struct SessionVotes {
    known: ParkingMutex<lru::LruCache<B256, ()>>,
    slots: Arc<Semaphore>,
}

impl Default for SessionVotes {
    fn default() -> Self {
        Self {
            known: ParkingMutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(4096).expect("positive capacity"),
            )),
            slots: Arc::new(Semaphore::new(RELAY_BACKLOG)),
        }
    }
}

impl SessionVotes {
    fn send(
        &self,
        tx: &UnboundedSender<BscCommand>,
        hash: B256,
        votes: Arc<Vec<VoteEnvelope>>,
        timing: Option<(Instant, VoteClass)>,
    ) -> bool {
        let mut known = self.known.lock();
        if known.contains(&hash) {
            return true;
        }
        let Ok(permit) = self.slots.clone().try_acquire_owned() else {
            metrics::counter!("bsc.network.vote_relay.dropped_total", "reason" => "peer")
                .increment(1);
            return true;
        };
        if tx.send(BscCommand::Relay(votes, permit)).is_err() {
            return false;
        }
        known.put(hash, ());
        drop(known);
        if let Some((started, class)) = timing {
            metrics::histogram!("bsc.network.sentry.vote_enqueue_seconds", "class" => class.label())
                .record(started.elapsed().as_secs_f64());
        }
        metrics::counter!("bsc.network.vote_relay.queued_total").increment(1);
        true
    }
}

static VOTE_RELAY: OnceCell<mpsc::Sender<(PeerId, VoteEnvelope, Instant)>> = OnceCell::new();

pub(crate) fn relay_enabled() -> bool {
    VOTE_RELAY.get().is_some()
}

pub(crate) fn start_vote_relay() {
    let (tx, rx) = mpsc::channel(1024);
    if VOTE_RELAY.set(tx).is_ok() {
        spawn_vote_relay(rx, seed_relay_td);
    }
}

fn spawn_vote_relay(
    mut rx: mpsc::Receiver<(PeerId, VoteEnvelope, Instant)>,
    seed: impl Fn(PeerId, UnboundedSender<BscCommand>, bool) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    let seed_missing = move |retry| {
        let Ok(registry) = REGISTRY.read() else { return };
        let missing: Vec<_> = registry
            .peers
            .iter()
            .filter(|(_, e)| e.relay_td.is_none() && !e.tx.is_closed())
            .map(|(&peer, e)| (peer, e.tx.clone()))
            .collect();
        drop(registry);
        metrics::gauge!("bsc.network.vote_relay.td_unknown").set(missing.len() as f64);
        for (peer, tx) in missing {
            seed(peer, tx, retry);
        }
    };

    // Schedule lookups for existing sessions before consuming the first vote.
    seed_missing(true);
    tokio::spawn(async move {
        // A hash-only peer may never send a NewBlock. Revisit missing TDs after fast retries.
        let period = Duration::from_secs(30);
        let mut sweep = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                vote = rx.recv() => {
                    let Some((source, vote, queued)) = vote else { break };
                    metrics::histogram!("bsc.network.vote_relay.worker_wait_seconds")
                        .record(queued.elapsed().as_secs_f64());
                    broadcast(vec![vote], VoteOrigin::Relay(source));
                }
                _ = sweep.tick() => seed_missing(false),
            }
        }
    })
}

pub(crate) fn relay_vote(source: PeerId, vote: VoteEnvelope) {
    if let Some(tx) = VOTE_RELAY.get() {
        if tx.try_send((source, vote, Instant::now())).is_err() {
            metrics::counter!("bsc.network.vote_relay.dropped_total", "reason" => "worker")
                .increment(1);
        }
    }
}

pub(crate) fn note_received(peer: PeerId, hash: B256) {
    if let Ok(registry) = REGISTRY.read() {
        if let Some(entry) = registry.peers.get(&peer) {
            entry.relay.get_or_init(SessionVotes::default).known.lock().put(hash, ());
        }
    }
}

/// A failed send only invalidates the channel used for that send.
fn remove_peer_if_same_channel(
    registry: &mut HashMap<PeerId, PeerEntry>,
    peer: PeerId,
    failed_tx: &UnboundedSender<BscCommand>,
) -> bool {
    if registry.get(&peer).is_some_and(|entry| entry.tx.same_channel(failed_tx)) {
        registry.remove(&peer);
        return true;
    }
    false
}

/// Registering a session and publishing a membership refresh take the same
/// write lock so a reconnect cannot install a flag from an older snapshot.
#[derive(Default)]
struct PeerRegistry {
    peers: HashMap<PeerId, PeerEntry>,
    canonical_members: HashSet<[u8; 32]>,
}

static REGISTRY: Lazy<RwLock<PeerRegistry>> = Lazy::new(Default::default);

pub(crate) fn refresh_evn_membership(members: HashSet<[u8; 32]>) {
    let mut registry = REGISTRY.write().expect("peer registry poisoned");
    for (&peer, entry) in &mut registry.peers {
        entry.is_evn = crate::node::network::evn_peers::matches_evn_membership(peer, &members);
    }
    registry.canonical_members = members;
}

#[cfg(test)]
pub(crate) fn live_evn_mark(peer: PeerId) -> Option<bool> {
    let registry = REGISTRY.read().unwrap();
    registry.peers.get(&peer).filter(|entry| !entry.tx.is_closed()).map(|entry| entry.is_evn)
}

/// Global map of proxyed peer IDs for BSC protocol.
/// This mirrors the same functionality in the main peer manager.
static PROXYED_PEER_IDS_MAP: Lazy<RwLock<HashSet<PeerId>>> =
    Lazy::new(|| RwLock::new(HashSet::new()));

/// Register a new peer's sender channel along with its negotiated bsc/n
/// version (1 or 2). Re-registering the same `peer` overwrites the previous
/// entry — used by reconnects that may negotiate a different version.
pub fn register_peer(peer: PeerId, tx: UnboundedSender<BscCommand>, version: u8) {
    let node_id = alloy_primitives::keccak256(peer);
    let tx_for_sync = tx.clone();
    let mut inserted = false;
    let guard = REGISTRY.write();
    match guard {
        Ok(mut g) => {
            // A disconnected peer must not keep a known-votes cache indefinitely.
            g.peers.retain(|_, entry| !entry.tx.is_closed());
            let is_evn =
                crate::node::network::evn_peers::matches_evn_membership(peer, &g.canonical_members);
            g.peers.insert(
                peer,
                PeerEntry {
                    node_id,
                    relay_td: None,
                    relay: Default::default(),
                    tx,
                    version,
                    is_evn,
                },
            );
            inserted = true;
        }
        Err(e) => {
            tracing::error!(target: "bsc::registry", error=%e, "Registry lock poisoned (register)");
        }
    }
    if inserted {
        if relay_enabled() {
            seed_relay_td(peer, tx_for_sync.clone(), true);
        }
        sync_pending_votes_to_peer(peer, tx_for_sync);
    }
}

fn seed_relay_td(peer: PeerId, tx: UnboundedSender<BscCommand>, retry: bool) {
    tokio::spawn(lookup_relay_td(peer, tx, retry, async move || {
        let net = crate::shared::get_network_handle()?;
        net.get_peer_by_id(peer).await.ok()??.best_td
    }));
}

async fn lookup_relay_td(
    peer: PeerId,
    tx: UnboundedSender<BscCommand>,
    retry: bool,
    mut lookup: impl AsyncFnMut() -> Option<U256>,
) {
    for delay in [0, 100, 500, 2000] {
        if delay > 0 {
            tokio::select! {
                _ = tx.closed() => return,
                _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
            }
        }
        if tx.is_closed()
            || !REGISTRY.read().is_ok_and(|registry| {
                registry
                    .peers
                    .get(&peer)
                    .is_some_and(|e| e.tx.same_channel(&tx) && e.relay_td.is_none())
            })
        {
            return;
        }
        if let Ok(Some(td)) = timeout(Duration::from_secs(1), lookup()).await {
            // Recheck the session after await. A newer NewBlock always wins.
            set_relay_td(peer, td, Some(&tx));
            return;
        }
        metrics::counter!("bsc.network.vote_relay.td_lookup_failed_total").increment(1);
        if !retry {
            return;
        }
    }
}

pub(crate) fn note_block_td(peer: PeerId, td: U256) {
    if relay_enabled() {
        set_relay_td(peer, td, None);
    }
}

fn set_relay_td(peer: PeerId, td: U256, seed: Option<&UnboundedSender<BscCommand>>) {
    let Ok(mut registry) = REGISTRY.write() else { return };
    let Some(entry) = registry.peers.get_mut(&peer) else { return };
    if entry.tx.is_closed()
        || seed.is_some_and(|tx| !entry.tx.same_channel(tx) || entry.relay_td.is_some())
    {
        return;
    }
    entry.relay_td = Some(td);
    drop(registry);
    metrics::counter!("bsc.network.vote_relay.td_updates", "source" => if seed.is_some() { "session" } else { "block" }).increment(1);
}

/// Defensive ceiling on votes sent in a single sync packet. At ~250 B per
/// envelope this caps the encoded `VotesPacket` near 8 MiB, well under RLPx's
/// 16 MiB frame limit. The pool is kept bounded by lazy prune in
/// [`crate::consensus::parlia::vote_pool::put_vote`], so this cap should not
/// trigger in steady state; it exists so a regression in pruning cannot again
/// produce frames that the local p2p stack refuses to send.
pub(super) const MAX_SYNC_VOTES: usize = 32 * 1024;

fn sync_pending_votes_to_peer(peer: PeerId, tx: UnboundedSender<BscCommand>) {
    // TODO: coordinate multi-vote sync with Go-BSC. Both receivers currently admit
    // only the first vote. Keep that wire behavior separate from live relay.
    let mut votes = crate::consensus::parlia::vote_pool::get_votes();
    if votes.is_empty() {
        return;
    }
    if votes.len() > MAX_SYNC_VOTES {
        tracing::warn!(
            target: "bsc::registry",
            peer = %peer,
            total = votes.len(),
            kept = MAX_SYNC_VOTES,
            "vote_pool oversized; truncating sync packet"
        );
        votes.truncate(MAX_SYNC_VOTES);
    }
    if let Some(first) = votes.first().filter(|_| relay_enabled()) {
        note_received(peer, first.hash());
    }
    if tx.send(BscCommand::Votes(Arc::new(votes))).is_err() {
        tracing::trace!(
            target: "bsc::registry",
            peer = %peer,
            "failed to sync pending votes to newly registered peer"
        );
    }
}

/// Returns true if `peer` negotiated bsc/2 — required for `GetBlocksByRange`.
pub fn is_v2_peer(peer: PeerId) -> bool {
    match REGISTRY.read() {
        Ok(guard) => guard.peers.get(&peer).is_some_and(|e| e.version >= 2),
        Err(_) => false,
    }
}

/// Snapshot of peers that negotiated bsc/2 (i.e. support `GetBlocksByRange`).
#[cfg(test)]
fn list_v2_peers() -> Vec<PeerId> {
    match REGISTRY.read() {
        Ok(guard) => {
            guard.peers.iter().filter_map(|(p, e)| (e.version >= 2).then_some(*p)).collect()
        }
        Err(_) => Vec::new(),
    }
}

/// Distinct hashes tracked for announcers. ~6 minutes of mainnet announce
/// traffic at typical rates.
const ANNOUNCER_LRU_CAP: u32 = 256;

/// Per-hash announcer cap. Defensive ceiling; once full, further announcers
/// are dropped FIFO (earlier announcers more likely to have already
/// committed the block).
const MAX_ANNOUNCERS_PER_HASH: usize = 16;

/// Per-hash announcers, used by `request_blocks_by_range_with_failover` to
/// route requests to peers known to have the block. These are the only
/// failover candidates besides the walked peer itself; see
/// [`plan_v2_failover_peers`] for why there is no generic v2 fallback.
static ANNOUNCERS: Lazy<ParkingMutex<schnellru::LruMap<B256, Vec<PeerId>, schnellru::ByLength>>> =
    Lazy::new(|| {
        ParkingMutex::new(schnellru::LruMap::new(schnellru::ByLength::new(ANNOUNCER_LRU_CAP)))
    });

/// Record `peer` as having announced `hash`. Idempotent on `peer`; bounded
/// by [`MAX_ANNOUNCERS_PER_HASH`] (further announcers dropped FIFO).
pub fn record_announcer(hash: B256, peer: PeerId) {
    let mut g = ANNOUNCERS.lock();
    let list = g.get_or_insert(hash, Vec::new).expect("ByLength limiter never rejects");
    if list.contains(&peer) || list.len() >= MAX_ANNOUNCERS_PER_HASH {
        return;
    }
    list.push(peer);
}

/// Snapshot of peers that announced `hash` and currently negotiate bsc/2.
pub fn list_announcers_for(hash: B256) -> Vec<PeerId> {
    let raw = list_eth_announcers_for(hash);
    let v2: Vec<PeerId> = raw.into_iter().filter(|p| is_v2_peer(*p)).collect();
    if v2.is_empty() {
        tracing::trace!(
            target: "bsc::registry",
            %hash,
            "announcer LRU hit but all entries are non-v2 or disconnected"
        );
    }
    v2
}

/// Snapshot of all announcers, including peers without the bsc/2 capability.
/// Standard ETH header/body requests do not require bsc/2.
pub(crate) fn list_eth_announcers_for(hash: B256) -> Vec<PeerId> {
    ANNOUNCERS.lock().get(&hash).cloned().unwrap_or_default()
}

/// Live bsc/2 announcers eligible for fetching an announced head's parents.
/// A closed subprotocol sender cannot service a range even if its registry entry remains.
pub(crate) fn list_live_v2_announcers_for(hash: B256) -> Vec<PeerId> {
    let mut peers = list_announcers_for(hash);
    match REGISTRY.read() {
        Ok(registry) => {
            peers.retain(|peer| registry.peers.get(peer).is_some_and(|entry| !entry.tx.is_closed()))
        }
        Err(_) => peers.clear(),
    }
    peers
}

/// Initialize the proxyed peer IDs map from a list of peer IDs.
/// This should be called during network initialization with the same list from config.
pub fn initialize_proxyed_peers(peer_ids: Vec<PeerId>) {
    match PROXYED_PEER_IDS_MAP.write() {
        Ok(mut guard) => {
            guard.clear();
            for peer_id in peer_ids {
                guard.insert(peer_id);
            }
            tracing::info!(
                target: "bsc::registry",
                count = guard.len(),
                "Initialized BSC protocol proxyed peer IDs map"
            );
        }
        Err(e) => {
            tracing::error!(
                target: "bsc::registry",
                error=%e,
                "Failed to initialize proxyed peer IDs map (lock poisoned)"
            );
        }
    }
}

/// Check if a peer is in the proxyed peers list.
/// Returns true if the peer is a proxyed peer.
pub fn is_proxyed_peer(peer_id: &PeerId) -> bool {
    match PROXYED_PEER_IDS_MAP.read() {
        Ok(guard) => guard.contains(peer_id),
        Err(_) => false,
    }
}

/// Simple request id generator for GetBlocksByRange
static REQ_COUNTER: Lazy<AtomicU64> = Lazy::new(|| AtomicU64::new(1));

/// Request blocks by range from a specific peer. Returns response or timeout error.
///
/// Defensive: rejects peers that did not negotiate bsc/2. `GetBlocksByRange`
/// (msg 0x02) is unknown to bsc/1 peers — sending it gets us kicked with
/// `SubprotocolSpecific`. Callers must select a bsc/2 peer known to have the requested
/// block; this guard catches protocol-version mismatches.
pub async fn request_blocks_by_range(
    peer: PeerId,
    start_height: u64,
    start_hash: B256,
    count: u64,
    timeout_dur: Duration,
) -> Result<BlocksByRangePacket, String> {
    if count == 0 || count > MAX_REQUEST_RANGE_BLOCKS_COUNT {
        return Err(format!("invalid count {}", count));
    }

    let tx = {
        let guard = REGISTRY.read();
        match guard {
            Ok(g) => match g.peers.get(&peer) {
                Some(entry) if entry.version >= 2 => Some(entry.tx.clone()),
                Some(_) => return Err("peer does not support bsc/2 GetBlocksByRange".to_string()),
                None => None,
            },
            Err(_) => None,
        }
    }
    .ok_or_else(|| "peer not registered for bsc protocol".to_string())?;

    let request_id = REQ_COUNTER.fetch_add(1, Ordering::Relaxed);
    let (resp_tx, resp_rx) = oneshot::channel();
    let packet = GetBlocksByRangePacket {
        request_id,
        start_block_height: start_height,
        start_block_hash: start_hash,
        count,
    };
    if tx.send(BscCommand::GetBlocksByRange(packet, resp_tx)).is_err() {
        // Send fails iff the bsc/n stream's receiver has been dropped (handshake
        // timeout, sub-protocol stream closed, version mismatch). The eth/68
        // session may still be alive, so the peer-manager has no reason to
        // recycle this connection on its own — without an explicit kick the
        // stale entry would linger and every future GetBlocksByRange to this
        // peer would fail instantly. Evict the dead entry (guarded by
        // `same_channel` so we don't clobber a fresh reconnect) and force an
        // RLPx disconnect; the resulting reconnect re-runs `into_connection`
        // and re-registers a live tx via `register_peer`.
        let evicted = match REGISTRY.write() {
            Ok(mut g) => remove_peer_if_same_channel(&mut g.peers, peer, &tx),
            Err(e) => {
                tracing::error!(
                    target: "bsc::registry",
                    error = %e,
                    "Registry lock poisoned (range-request cleanup)"
                );
                false
            }
        };
        if evicted {
            tracing::warn!(
                target: "bsc::registry",
                %peer,
                "Evicted stale bsc/2 registry entry after send failure; disconnecting peer to force reconnect"
            );
            if let Some(net) = crate::shared::get_network_handle() {
                net.disconnect_peer(peer);
            }
        }
        return Err("failed to send GetBlocksByRange command".to_string());
    }

    match timeout(timeout_dur, resp_rx).await {
        Ok(Ok(Ok(res))) => Ok(res),
        Ok(Ok(Err(e))) => Err(e),
        Ok(Err(_canceled)) => Err("request canceled".to_string()),
        Err(_elapsed) => Err("request timed out".to_string()),
    }
}

/// Locally signed votes retain the validator's network lookup. Full node relaying
/// uses only the TD stored alongside the live BSC sender.
pub fn broadcast_votes(votes: Vec<VoteEnvelope>) {
    tokio::spawn(async move {
        let mut peers = HashMap::new();
        if let Some(net) = crate::shared::get_network_handle() {
            match net.get_all_peers().await {
                Ok(list) => peers.extend(
                    list.into_iter().filter_map(|info| Some((info.remote_id, info.best_td?))),
                ),
                Err(e) => {
                    tracing::warn!(target: "bsc::registry", error=%e, "Failed to get_all_peers; broadcasting votes to all")
                }
            }
        }
        broadcast(votes, VoteOrigin::Local(&peers));
    });
}

enum VoteOrigin<'a> {
    Relay(PeerId),
    Local(&'a HashMap<PeerId, U256>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoteClass {
    Proxy,
    Evn,
    Ordinary,
}

impl VoteClass {
    fn classify(proxy: bool, ready_evn: bool) -> Self {
        match (proxy, ready_evn) {
            (true, _) => Self::Proxy,
            (false, true) => Self::Evn,
            _ => Self::Ordinary,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Proxy => "proxy",
            Self::Evn => "evn",
            Self::Ordinary => "ordinary",
        }
    }
}

// One synchronous pass over the session snapshot. No waits between classes and no
// second queue. Local votes and ordinary full nodes retain registry iteration order.
fn vote_groups<T>(
    peers: impl Iterator<Item = (VoteClass, T)>,
    prioritize: bool,
) -> [Vec<(VoteClass, T)>; 3] {
    let mut groups = [Vec::new(), Vec::new(), Vec::new()];
    for (class, peer) in peers {
        let index = if prioritize { class as usize } else { 0 };
        groups[index].push((class, peer));
    }
    groups
}

fn broadcast(votes: Vec<VoteEnvelope>, origin: VoteOrigin<'_>) {
    use crate::node::network::evn::NetworkRole;
    let started = (matches!(origin, VoteOrigin::Relay(_))
        && NetworkRole::current() == NetworkRole::Sentry)
        .then(Instant::now);
    let relay_hash = match origin {
        VoteOrigin::Relay(_) => votes.first().map(VoteEnvelope::hash),
        VoteOrigin::Local(_) => None,
    };
    let votes_arc = Arc::new(votes);
    let local_best_td = crate::shared::get_best_canonical_td();
    // Matches go-bsc eth/handler.go: deltaTdThreshold = 1000
    let delta_td_threshold: u128 = 1000;

    let evn_ready = crate::node::network::evn::is_evn_ready();
    let reg_snapshot = match REGISTRY.read() {
        Ok(guard) => {
            let proxies = PROXYED_PEER_IDS_MAP.read().ok();
            vote_groups(
                guard.peers.iter().map(|(peer, e)| {
                    let proxy = proxies.as_ref().is_some_and(|ids| ids.contains(peer));
                    let class = VoteClass::classify(proxy, evn_ready && e.is_evn);
                    (class, (*peer, e.tx.clone(), e.relay.clone(), e.relay_td))
                }),
                started.is_some(),
            )
        }
        Err(e) => {
            tracing::error!(target: "bsc::registry", error=%e, "Registry lock poisoned (broadcast snapshot)");
            return;
        }
    };

    let mut failed_senders = Vec::new();
    for (class, (peer, tx, relay, relay_td)) in reg_snapshot.into_iter().flatten() {
        let peer_best_td = match origin {
            VoteOrigin::Relay(source) if source == peer => continue,
            VoteOrigin::Relay(_) => relay_td,
            VoteOrigin::Local(peers) => peers.get(&peer).copied(),
        };
        let allow = should_allow_vote_broadcast(
            class != VoteClass::Ordinary,
            local_best_td,
            peer_best_td,
            delta_td_threshold,
        );

        tracing::trace!(target: "bsc::vote", %peer, ?local_best_td, ?peer_best_td, allow, "Checking vote broadcast");
        if !allow {
            continue;
        }
        let sent = match relay_hash {
            Some(hash) => {
                relay.get_or_init(SessionVotes::default).send(
                    &tx, hash, Arc::clone(&votes_arc), started.map(|t| (t, class)),
                )
            }
            None => tx.send(BscCommand::Votes(Arc::clone(&votes_arc))).is_ok(),
        };
        if !sent {
            tracing::trace!(target: "bsc::vote", peer=%peer, "failed to send votes to peer");
            failed_senders.push((peer, tx));
        }
    }

    if !failed_senders.is_empty() {
        match REGISTRY.write() {
            Ok(mut guard) => {
                for (peer, failed_tx) in failed_senders {
                    remove_peer_if_same_channel(&mut guard.peers, peer, &failed_tx);
                }
            }
            Err(e) => {
                tracing::error!(target: "bsc::registry", error=%e, "Registry lock poisoned (cleanup)");
            }
        }
    }
}

fn should_allow_vote_broadcast(
    is_evn_or_proxyed: bool,
    local_best_td: Option<u128>,
    peer_best_td: Option<alloy_primitives::U256>,
    delta_td_threshold: u128,
) -> bool {
    if is_evn_or_proxyed {
        return true;
    }
    let Some(local_td) = local_best_td else {
        // Keep previous permissive behavior when local TD is temporarily unavailable.
        return true;
    };
    let Some(peer_td) = peer_best_td.and_then(u256_to_u128) else {
        // Keep previous permissive behavior when peer metadata is temporarily unavailable.
        return true;
    };
    local_td.abs_diff(peer_td) <= delta_td_threshold
}

fn u256_to_u128(v: alloy_primitives::U256) -> Option<u128> {
    // Convert big-endian 32-byte array to u128 if it fits
    let be: [u8; 32] = v.to_be_bytes::<32>();
    let high = u128::from_be_bytes(be[0..16].try_into().unwrap());
    let low = u128::from_be_bytes(be[16..32].try_into().unwrap());
    if high == 0 {
        Some(low)
    } else {
        None
    }
}

/// Session marks and the canonical set are rotated under the same lock.
pub(crate) fn is_evn_member(peer: PeerId) -> bool {
    let registry = REGISTRY.read().expect("peer registry poisoned");
    if let Some(entry) = registry.peers.get(&peer) {
        return entry.is_evn;
    }
    crate::node::network::evn_peers::matches_evn_membership(peer, &registry.canonical_members)
}

/// Explicit NodeIDs, including non-EVN links. Never echo to the sending session.
pub(crate) fn early_targets(
    source: PeerId,
    targets: &alloy_primitives::map::B256Set,
) -> Vec<PeerId> {
    let Ok(registry) = REGISTRY.read() else { return Vec::new() };
    registry
        .peers
        .iter()
        .filter_map(|(&peer, entry)| {
            (peer != source && !entry.tx.is_closed() && targets.contains(&entry.node_id))
                .then_some(peer)
        })
        .collect()
}

/// Proxy connections are independent of the producer and EVN sync readiness.
pub(crate) fn priority_block_peers(include_evn: bool) -> Vec<PeerId> {
    let registry = REGISTRY.read().expect("peer registry poisoned");
    let evn_ready = include_evn && crate::node::network::evn::is_evn_ready();
    registry
        .peers
        .iter()
        .filter_map(|(peer, entry)| {
            (!entry.tx.is_closed() && ((evn_ready && entry.is_evn) || is_proxyed_peer(peer)))
                .then_some(*peer)
        })
        .collect()
}

/// Failover plan for `GetBlocksByRange` — only peers with a reason to have
/// the block are eligible: `preferred` (the peer the caller is walking, if
/// bsc/2) followed by `announcers` of the requested hash. Duplicates are
/// removed and the result is truncated to `max_attempts`.
///
/// `announcers` should already be v2-filtered (see [`list_announcers_for`]).
///
/// Deliberately NOT a fallback to the general v2 peer list: a peer that
/// never announced the hash has no reason to have the block, and geth
/// answers `GetBlocksByRange` for an unknown start block with an error
/// followed by a `DiscSubprotocolError` disconnect — misrouting the request
/// converts a routine gap-fill into losing a peer. An empty plan is the
/// correct outcome; the caller's cooldown and the far-behind pipeline
/// trigger cover the gap.
pub(crate) fn plan_v2_failover_peers(
    preferred: PeerId,
    announcers: Vec<PeerId>,
    v2_peers: Vec<PeerId>,
    max_attempts: usize,
) -> Vec<PeerId> {
    if max_attempts == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(max_attempts);
    if v2_peers.contains(&preferred) {
        out.push(preferred);
    }
    for p in announcers {
        if out.len() >= max_attempts {
            break;
        }
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Fetch from the walked peer and live hash announcers with bounded hedged requests.
/// Re-read candidates while waiting: a newly received announcement may provide a faster peer.
/// Each request has its own timeout; the hop ends by `timeout + delay * (attempts - 1)`.
/// Dropping the winning hop cancels all remaining waiters (late packets are ignored).
pub async fn request_blocks_by_range_with_failover(
    preferred: PeerId,
    target: reth_eth_wire::BlockHashNumber,
    count: u64,
    timeout_dur: Duration,
    max_attempts: usize,
    fallback_delay: Duration,
    chain_spec: &crate::chainspec::BscChainSpec,
) -> Result<BlocksByRangePacket, String> {
    use futures::{stream::FuturesUnordered, StreamExt};
    let reth_eth_wire::BlockHashNumber { number: start_height, hash: start_hash } = target;
    let mut attempted = HashSet::new();
    let mut pending = FuturesUnordered::new();
    let started = tokio::time::Instant::now();
    let deadline = started + timeout_dur + fallback_delay * max_attempts.saturating_sub(1) as u32;
    let mut next_launch = started;
    let mut last = Err("no bsc/2 peers available for range request".to_string());
    loop {
        let now = tokio::time::Instant::now();
        if attempted.len() < max_attempts && now >= next_launch {
            let live = REGISTRY
                .read()
                .map(|registry| {
                    registry
                        .peers
                        .iter()
                        .filter_map(|(peer, entry)| {
                            (entry.version >= 2 && !entry.tx.is_closed()).then_some(*peer)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let peers = plan_v2_failover_peers(
                preferred,
                list_live_v2_announcers_for(start_hash),
                live,
                max_attempts,
            );
            if let Some(peer) = peers.into_iter().find(|peer| !attempted.contains(peer)) {
                attempted.insert(peer);
                if attempted.len() > 1 {
                    tracing::debug!(target: "bsc::fork_recover", start_height, %start_hash, %peer,
                        attempt = attempted.len(), elapsed_ms = started.elapsed().as_millis() as u64,
                        "Starting ancestor hedge");
                }
                pending.push(async move {
                    let mut response =
                        request_blocks_by_range(peer, start_height, start_hash, count, timeout_dur)
                            .await?;
                    // Validate the full backward hash walk before letting a peer win the race.
                    if response.blocks.len() as u64 > count {
                        return Err("range response exceeds requested count".to_string());
                    }
                    let (mut hash, mut height) = (start_hash, start_height);
                    for block in &mut response.blocks {
                        if block.header.number != height || block.header.hash_slow() != hash {
                            return Err(
                                "range response does not match requested ancestry".to_string()
                            );
                        }
                        super::super::block_import::head_fetch::validate_block(
                            block,
                            &reth_eth_wire::BlockHashNumber { hash, number: height },
                            chain_spec,
                        )
                        .map_err(|error| format!("{error:#}"))?;
                        hash = block.header.parent_hash;
                        height = height.saturating_sub(1);
                    }
                    Ok((response, peer))
                });
                next_launch = now + fallback_delay;
            }
        }
        if attempted.len() >= max_attempts && pending.is_empty() {
            return last;
        }
        tokio::select! {
            biased;
            response = pending.next(), if !pending.is_empty() => {
                match response.expect("nonempty requests") {
                    Ok((response, peer)) if !response.blocks.is_empty() => {
                        if started.elapsed() >= Duration::from_millis(500) || attempted.len() > 1 {
                            tracing::info!(target: "bsc::fork_recover", start_height, %start_hash,
                                preferred = %preferred, winner = %peer, attempts = attempted.len(),
                                elapsed_ms = started.elapsed().as_millis() as u64,
                                "Ancestor range completed");
                        }
                        return Ok(response);
                    }
                    Ok((response, _)) => last = Ok(response),
                    Err(error) => last = Err(error),
                }
                // Errors/empty results permit immediate failover, retaining pending hedges.
                next_launch = tokio::time::Instant::now();
            }
            _ = tokio::time::sleep_until(deadline) => {
                tracing::warn!(target: "bsc::fork_recover", start_height, %start_hash,
                    %preferred, attempts = attempted.len(), elapsed_ms = started.elapsed().as_millis() as u64,
                    error = ?last.as_ref().err(), "Ancestor range exhausted its hop deadline");
                return last;
            },
            // Poll only local registry state; network probes remain asynchronous.
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
}

#[cfg(test)]
mod version_tests {
    //! Unit tests for the bsc/n version-aware registry. Each test uses a
    //! locally-unique `PeerId` byte to avoid cross-test interference in the
    //! shared global `REGISTRY`.

    use super::*;
    use alloy_primitives::B512;

    fn pid(byte: u8) -> PeerId {
        B512::repeat_byte(byte)
    }

    #[test]
    fn early_targets_exclude_source_unlisted_and_closed_sessions() {
        let peers = [pid(191), pid(192), pid(193), pid(194)];
        let _guards = peers.map(TestPeerGuard);
        let mut sessions = peers.map(|peer| {
            let (tx, rx) = mpsc::unbounded_channel();
            register_peer(peer, tx, 2);
            rx
        });
        sessions[2].close();
        let ids = peers[..3].iter().map(alloy_primitives::keccak256).collect();
        assert_eq!(early_targets(peers[0], &ids), [peers[1]]);
    }

    #[test]
    fn sentry_vote_order_is_exclusive_and_preserves_td_filter() {
        let peers = [(false, false), (false, true), (true, true), (true, false)];
        let plan = |priority, td| {
            let classified = peers
                .iter()
                .enumerate()
                .map(|(id, &(proxy, evn))| (VoteClass::classify(proxy, evn), id));
            vote_groups(classified, priority)
                .into_iter()
                .flatten()
                .filter(|(class, _)| {
                    should_allow_vote_broadcast(*class != VoteClass::Ordinary, Some(2000), td, 1000)
                })
                .map(|(_, id)| id)
                .collect::<Vec<_>>()
        };
        assert_eq!(plan(true, Some(U256::from(1000))), [2, 3, 1, 0]);
        assert_eq!(plan(true, Some(U256::from(999))), [2, 3, 1]);
        assert_eq!(plan(false, None), [0, 1, 2, 3]);
        assert_eq!(VoteClass::classify(false, false), VoteClass::Ordinary);
    }

    #[test]
    fn relay_td_follows_the_session_and_cannot_be_rolled_back_by_a_late_lookup() {
        let peer = pid(220);
        let _guard = TestPeerGuard(peer);
        let connect = || {
            let (tx, rx) = mpsc::unbounded_channel();
            register_peer(peer, tx.clone(), 2);
            (tx, rx)
        };
        let current = || REGISTRY.read().unwrap().peers[&peer].relay_td;
        let (old, old_rx) = connect();
        set_relay_td(peer, U256::from(9000), Some(&old));
        assert!(should_allow_vote_broadcast(false, Some(10000), current(), 1000));
        set_relay_td(peer, U256::from(8999), None);
        set_relay_td(peer, U256::from(9000), Some(&old));
        assert!(!should_allow_vote_broadcast(false, Some(10000), current(), 1000));
        assert!(should_allow_vote_broadcast(true, Some(10000), current(), 1000));
        drop(old_rx);
        let (new, _rx) = connect();
        set_relay_td(peer, U256::from(8999), Some(&old));
        assert_eq!(current(), None);
        set_relay_td(peer, U256::from(10001), Some(&new));
        assert_eq!(current(), Some(U256::from(10001)));
    }

    #[tokio::test(start_paused = true)]
    async fn relay_startup_seeds_existing_sessions_and_revisits_missing_td() {
        let peer = pid(224);
        let _guard = TestPeerGuard(peer);
        let (tx, _rx) = mpsc::unbounded_channel();
        register_peer(peer, tx.clone(), 2);
        // Use a local relay so the process-wide OnceCell stays unset for other tests.
        let (votes, rx) = mpsc::channel(1);
        let (requests, mut lookups) = mpsc::unbounded_channel();
        let relay = spawn_vote_relay(rx, move |id, session, retry| {
            if id == peer {
                requests.send((session, retry)).unwrap();
            }
        });
        let (session, retry) = lookups.try_recv().unwrap();
        assert!(session.same_channel(&tx) && retry);
        let mut attempts = 0;
        lookup_relay_td(peer, session, retry, async || {
            attempts += 1;
            None
        })
        .await;
        assert_eq!(attempts, 4);
        let (session, retry) =
            timeout(Duration::from_secs(31), lookups.recv()).await.unwrap().unwrap();
        assert!(!retry);
        lookup_relay_td(peer, session, retry, async || Some(U256::from(8999))).await;
        let td = REGISTRY.read().unwrap().peers[&peer].relay_td;
        assert!(!should_allow_vote_broadcast(false, Some(10000), td, 1000));
        drop(votes);
        relay.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn relay_td_retries_stop_on_success_block_disconnect_or_reconnect() {
        let peer = pid(225);
        let _guard = TestPeerGuard(peer);
        let current = || REGISTRY.read().unwrap().peers[&peer].relay_td;
        for case in ["success", "block", "disconnect", "reconnect"] {
            let (tx, rx) = mpsc::unbounded_channel();
            let mut rx = Some(rx);
            register_peer(peer, tx.clone(), 2);
            let (next, _next_rx) = mpsc::unbounded_channel();
            let mut attempts = 0;
            lookup_relay_td(peer, tx, true, async || {
                attempts += 1;
                if attempts > 1 {
                    return Some(U256::from(9000));
                }
                match case {
                    "block" => set_relay_td(peer, U256::from(9001), None),
                    "disconnect" => drop(rx.take()),
                    "reconnect" => register_peer(peer, next.clone(), 2),
                    _ => {}
                }
                None
            })
            .await;
            let expected = match case {
                "success" => Some(U256::from(9000)),
                "block" => Some(U256::from(9001)),
                _ => None,
            };
            assert_eq!(current(), expected, "{case}");
            assert_eq!(attempts, if case == "success" { 2 } else { 1 }, "{case}");
        }
    }

    #[tokio::test]
    async fn relay_skips_source_and_other_peers_that_already_know_the_vote() {
        let source = pid(221);
        let seen = pid(222);
        let fresh = pid(223);
        let guards = [source, seen, fresh].map(TestPeerGuard);
        let [mut a, mut b, mut c] = [source, seen, fresh].map(|id| {
            let (tx, rx) = mpsc::unbounded_channel();
            REGISTRY.write().unwrap().peers.insert(
                id,
                PeerEntry {
                    node_id: alloy_primitives::keccak256(id),
                    relay_td: None,
                    relay: Default::default(),
                    tx,
                    version: 2,
                    is_evn: false,
                },
            );
            rx
        });
        let vote = VoteEnvelope {
            vote_address: Default::default(),
            signature: Default::default(),
            data: Default::default(),
        };
        note_received(seen, vote.hash());
        for _ in 0..2 {
            broadcast(vec![vote.clone()], VoteOrigin::Relay(source));
        }
        assert!(a.try_recv().is_err());
        assert!(b.try_recv().is_err());
        assert!(
            matches!(c.try_recv(), Ok(BscCommand::Relay(votes, _)) if votes.as_slice()==[vote])
        );
        assert!(c.try_recv().is_err());
        drop(guards);
    }

    #[test]
    fn slow_vote_peer_is_bounded_and_reconnect_resets_deduplication() {
        let slow = SessionVotes::default();
        let fresh = SessionVotes::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        for i in 0..RELAY_BACKLOG {
            let hash = B256::repeat_byte(i as u8);
            assert!(slow.send(&tx, hash, Arc::default(), None));
            assert!(slow.send(&tx, hash, Arc::default(), None));
        }
        assert_eq!(rx.len(), RELAY_BACKLOG);
        let next = B256::repeat_byte(233);
        assert!(slow.send(&tx, next, Arc::default(), None));
        assert_eq!(rx.len(), RELAY_BACKLOG);
        assert!(fresh.send(&tx, B256::ZERO, Arc::default(), None));
        assert_eq!(rx.len(), RELAY_BACKLOG + 1);
        drop(rx.try_recv().unwrap());
        assert!(slow.send(&tx, next, Arc::default(), None));
        assert_eq!(rx.len(), RELAY_BACKLOG + 1);
    }

    #[test]
    fn failed_send_cleanup_preserves_reconnected_sender() {
        let peer = pid(1);
        let (old_tx, old_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut registry = HashMap::from([(
            peer,
            PeerEntry {
                node_id: alloy_primitives::keccak256(peer),
                relay_td: None,
                relay: Default::default(),
                tx: old_tx,
                version: 2,
                is_evn: false,
            },
        )]);
        let snapshot_tx = registry[&peer].tx.clone();
        drop(old_rx);

        let (new_tx, mut new_rx) = tokio::sync::mpsc::unbounded_channel();
        registry.insert(
            peer,
            PeerEntry {
                node_id: alloy_primitives::keccak256(peer),
                relay_td: None,
                relay: Default::default(),
                tx: new_tx,
                version: 2,
                is_evn: false,
            },
        );
        assert!(!remove_peer_if_same_channel(&mut registry, peer, &snapshot_tx));

        registry[&peer].tx.send(BscCommand::Votes(Arc::default())).unwrap();
        assert!(matches!(new_rx.try_recv(), Ok(BscCommand::Votes(_))));
    }

    #[test]
    fn failed_send_cleanup_removes_current_sender() {
        let peer = pid(1);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut registry = HashMap::from([(
            peer,
            PeerEntry {
                node_id: alloy_primitives::keccak256(peer),
                relay_td: None,
                relay: Default::default(),
                tx,
                version: 2,
                is_evn: false,
            },
        )]);
        let snapshot_tx = registry[&peer].tx.clone();
        drop(rx);

        assert!(remove_peer_if_same_channel(&mut registry, peer, &snapshot_tx));
        assert!(!registry.contains_key(&peer));
    }

    /// Drops the test peer from the global registry on test exit so that
    /// subsequent tests (or repeated runs) start clean.
    struct TestPeerGuard(PeerId);
    impl Drop for TestPeerGuard {
        fn drop(&mut self) {
            if let Ok(mut g) = REGISTRY.write() {
                g.peers.remove(&self.0);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hedged_range_discovers_new_announcers_rejects_bad_walk_and_cancels_losers() {
        use std::future::Future;
        let spec = crate::chainspec::BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet());
        let block = crate::BscBlock {
            header: alloy_consensus::Header {
                number: 100,
                extra_data: B256::random().to_vec().into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let hash = block.header.hash_slow();
        let _hash_guard = TestHashGuard(hash);
        let peers = [
            PeerId::random(),
            PeerId::random(),
            PeerId::random(),
            PeerId::random(),
            PeerId::random(),
        ];
        let _guards = peers.map(TestPeerGuard);
        let mut receivers = Vec::new();
        for (index, peer) in peers.iter().enumerate() {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            register_peer(*peer, tx, if index == 4 { 1 } else { 2 });
            receivers.push(rx);
        }
        record_announcer(hash, peers[4]); // v1 is ineligible even though it announced.
        let request = request_blocks_by_range_with_failover(
            peers[0],
            reth_eth_wire::BlockHashNumber { number: 100, hash },
            4,
            Duration::from_secs(5),
            3,
            Duration::from_millis(200),
            &spec,
        );
        tokio::pin!(request);
        let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
        assert!(request.as_mut().poll(&mut cx).is_pending());
        let BscCommand::GetBlocksByRange(_, stalled) = receivers[0].try_recv().unwrap() else {
            panic!("first request")
        };
        tokio::time::advance(Duration::from_millis(200)).await;
        assert!(request.as_mut().poll(&mut cx).is_pending());
        assert!(
            receivers.iter_mut().skip(1).all(|rx| rx.try_recv().is_err()),
            "unannounced v2 and announced v1 peers must not be queried"
        );
        record_announcer(hash, peers[1]); // Arrived after the request began.
        tokio::time::advance(Duration::from_millis(25)).await;
        assert!(request.as_mut().poll(&mut cx).is_pending());
        let BscCommand::GetBlocksByRange(req, reply) = receivers[1].try_recv().unwrap() else {
            panic!("dynamic hedge")
        };
        let mut wrong = block.clone();
        wrong.header.number -= 1;
        reply
            .send(Ok(BlocksByRangePacket { request_id: req.request_id, blocks: vec![wrong] }))
            .unwrap();
        record_announcer(hash, peers[2]);
        assert!(request.as_mut().poll(&mut cx).is_pending());
        let BscCommand::GetBlocksByRange(req, reply) = receivers[2].try_recv().unwrap() else {
            panic!("bad reply must permit immediate next candidate")
        };
        reply
            .send(Ok(BlocksByRangePacket {
                request_id: req.request_id,
                blocks: vec![block.clone()],
            }))
            .unwrap();
        assert_eq!(request.await.unwrap().blocks, vec![block]);
        assert!(stalled.is_closed(), "winning hedge drops the original slow waiter");
        assert!(stalled.send(Err("late response".into())).is_err());
        assert!(receivers[3].try_recv().is_err());
        assert!(receivers[4].try_recv().is_err());
    }

    #[tokio::test]
    async fn range_failover_retries_missing_sidecars_from_another_announcer() {
        use crate::node::network::data_availability::tests::blob_block;
        let spec = crate::chainspec::BscChainSpec::from(
            reth_chainspec::ChainSpecBuilder::mainnet().cancun_activated().build(),
        );
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        use reth_primitives_traits::BlockBody;
        let mut block = blob_block(now);
        block.header.transactions_root = block.body.calculate_tx_root();
        let hash = block.header.hash_slow();
        for sidecar in block.body.sidecars.as_mut().unwrap() {
            sidecar.block_hash = hash;
        }
        let _hash_guard = TestHashGuard(hash);
        let peers = [PeerId::random(), PeerId::random()];
        let _guards = peers.map(TestPeerGuard);
        let mut tasks = Vec::new();
        for (index, peer) in peers.into_iter().enumerate() {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            register_peer(peer, tx, 2);
            record_announcer(hash, peer);
            let mut reply = block.clone();
            if index == 0 {
                reply.body.sidecars = None;
            }
            tasks.push(tokio::spawn(async move {
                while let Some(command) = rx.recv().await {
                    if let BscCommand::GetBlocksByRange(request, responder) = command {
                        responder
                            .send(Ok(BlocksByRangePacket {
                                request_id: request.request_id,
                                blocks: vec![reply],
                            }))
                            .unwrap();
                        return;
                    }
                }
                panic!("peer was never requested");
            }));
        }
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            request_blocks_by_range_with_failover(
                peers[0],
                reth_eth_wire::BlockHashNumber { number: block.header.number, hash },
                1,
                Duration::from_secs(1),
                2,
                Duration::from_millis(200),
                &spec,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.blocks, vec![block]);
        for task in tasks {
            tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
        }
    }

    #[test]
    fn v1_peer_is_not_v2() {
        let p = pid(0xA1);
        let _g = TestPeerGuard(p);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        register_peer(p, tx, 1);

        assert!(!is_v2_peer(p));
        assert!(!list_v2_peers().contains(&p));
    }

    #[test]
    fn v2_peer_is_v2() {
        let p = pid(0xA2);
        let _g = TestPeerGuard(p);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        register_peer(p, tx, 2);

        assert!(is_v2_peer(p));
        assert!(list_v2_peers().contains(&p));
    }

    #[test]
    fn upgrade_v1_to_v2_takes_effect() {
        // Same peer reconnects negotiating a higher version → registry
        // overwrites the entry, version gets upgraded.
        let p = pid(0xA3);
        let _g = TestPeerGuard(p);
        let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
        register_peer(p, tx1, 1);
        assert!(!is_v2_peer(p));

        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        register_peer(p, tx2, 2);
        assert!(is_v2_peer(p));
    }

    #[test]
    fn downgrade_v2_to_v1_takes_effect() {
        let p = pid(0xA4);
        let _g = TestPeerGuard(p);
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        register_peer(p, tx2, 2);
        assert!(is_v2_peer(p));

        let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
        register_peer(p, tx1, 1);
        assert!(!is_v2_peer(p));
        assert!(!list_v2_peers().contains(&p));
    }

    #[tokio::test]
    async fn request_blocks_by_range_rejects_v1_peer() {
        // The defensive guard inside `request_blocks_by_range`: even if a
        // caller bypasses `with_failover` and dials a v1 peer directly, the
        // function returns Err instead of emitting a 0x02 frame.
        let p = pid(0xA5);
        let _g = TestPeerGuard(p);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        register_peer(p, tx, 1);

        let err = request_blocks_by_range(p, 1, B256::ZERO, 1, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(err.contains("bsc/2"), "expected bsc/2 rejection, got: {err}");
    }

    // ---- announcer LRU tests ----

    /// Drops a hash from the announcer LRU on test exit.
    struct TestHashGuard(B256);
    impl Drop for TestHashGuard {
        fn drop(&mut self) {
            ANNOUNCERS.lock().remove(&self.0);
        }
    }

    fn hash(byte: u8) -> B256 {
        B256::repeat_byte(byte)
    }

    #[test]
    fn record_announcer_preserves_insertion_order() {
        let h = hash(0xB1);
        let _g = TestHashGuard(h);
        let p1 = pid(0xB1);
        let p2 = pid(0xB2);
        let _gp1 = TestPeerGuard(p1);
        let _gp2 = TestPeerGuard(p2);
        let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        register_peer(p1, tx1, 2);
        register_peer(p2, tx2, 2);

        record_announcer(h, p1);
        record_announcer(h, p2);

        // p1 announced first → must come first in the list.
        assert_eq!(list_announcers_for(h), vec![p1, p2]);
    }

    #[test]
    fn record_announcer_dedups_repeat_record() {
        let h = hash(0xB3);
        let _g = TestHashGuard(h);
        let p = pid(0xB3);
        let _gp = TestPeerGuard(p);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        register_peer(p, tx, 2);

        record_announcer(h, p);
        record_announcer(h, p);
        record_announcer(h, p);

        assert_eq!(list_announcers_for(h), vec![p]);
    }

    #[test]
    fn record_announcer_drops_after_cap() {
        let h = hash(0xB4);
        let _g = TestHashGuard(h);
        // Register MAX_ANNOUNCERS_PER_HASH + 2 peers (all v2).
        let mut peers = Vec::with_capacity(MAX_ANNOUNCERS_PER_HASH + 2);
        // Keep the sessions connected: registration now discards closed senders.
        let mut receivers = Vec::new();
        let mut guards: Vec<TestPeerGuard> = Vec::with_capacity(MAX_ANNOUNCERS_PER_HASH + 2);
        for i in 0..(MAX_ANNOUNCERS_PER_HASH + 2) {
            let p = pid(0xC0 + i as u8);
            guards.push(TestPeerGuard(p));
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            receivers.push(rx);
            register_peer(p, tx, 2);
            record_announcer(h, p);
            peers.push(p);
        }

        let listed = list_announcers_for(h);
        assert_eq!(listed.len(), MAX_ANNOUNCERS_PER_HASH);
        // FIFO: the first `MAX_ANNOUNCERS_PER_HASH` peers are kept; later ones dropped.
        assert_eq!(listed, peers[..MAX_ANNOUNCERS_PER_HASH]);
    }

    #[test]
    fn list_announcers_for_filters_v1_and_disconnected() {
        let h = hash(0xB5);
        let _g = TestHashGuard(h);
        let v2_peer = pid(0xB6);
        let v1_peer = pid(0xB7);
        let _gp_v2 = TestPeerGuard(v2_peer);
        let _gp_v1 = TestPeerGuard(v1_peer);
        let (tx_v2, _rx_v2) = tokio::sync::mpsc::unbounded_channel();
        let (tx_v1, _rx_v1) = tokio::sync::mpsc::unbounded_channel();
        register_peer(v2_peer, tx_v2, 2);
        register_peer(v1_peer, tx_v1, 1);

        record_announcer(h, v2_peer);
        record_announcer(h, v1_peer);

        // Disconnected peer simulated by a peer that was never registered.
        let ghost_peer = pid(0xB8);
        record_announcer(h, ghost_peer);

        // Only the v2-and-still-registered peer survives the filter.
        assert_eq!(list_announcers_for(h), vec![v2_peer]);
        assert_eq!(list_eth_announcers_for(h), vec![v2_peer, v1_peer, ghost_peer]);
    }

    #[test]
    fn list_announcers_for_returns_empty_on_lru_miss() {
        // A hash never recorded: list returns empty (no panic, no error).
        let h = hash(0xB9);
        // No record_announcer call.
        assert!(list_announcers_for(h).is_empty());
    }
}

#[cfg(test)]
mod failover_tests {
    use super::*;
    use alloy_primitives::B512;

    fn pid(byte: u8) -> PeerId {
        B512::repeat_byte(byte)
    }

    #[test]
    fn plan_v2_zero_attempts_returns_empty() {
        let plan = plan_v2_failover_peers(pid(1), vec![], vec![pid(1), pid(2)], 0);
        assert!(plan.is_empty());
    }

    // ---- plan_v2_failover_peers: no-announcer tests ----

    #[test]
    fn plan_v2_preferred_alone_when_no_announcers() {
        // No announcers recorded: the walked peer is the only candidate.
        // Other v2 peers never announced the hash and must not be asked.
        let plan = plan_v2_failover_peers(pid(1), vec![], vec![pid(1), pid(2), pid(3)], 3);
        assert_eq!(plan, vec![pid(1)]);
    }

    #[test]
    fn plan_v2_non_v2_preferred_and_no_announcers_yields_empty_plan() {
        // preferred (v1) is NOT in the v2 list and nobody announced the
        // hash → nobody is known to have the block → empty plan, no blind
        // fallback to unrelated v2 peers.
        let plan = plan_v2_failover_peers(pid(9), vec![], vec![pid(2), pid(3), pid(4)], 3);
        assert!(plan.is_empty());
    }

    #[test]
    fn plan_v2_empty_v2_list_yields_empty_plan() {
        let plan = plan_v2_failover_peers(pid(1), vec![], vec![], 3);
        assert!(plan.is_empty());
    }

    #[test]
    fn plan_v2_respects_max_attempts_on_announcer_path() {
        let plan = plan_v2_failover_peers(
            pid(9),
            vec![pid(2), pid(3), pid(4)],
            vec![pid(2), pid(3), pid(4)],
            2,
        );
        assert_eq!(plan, vec![pid(2), pid(3)]);
    }

    // ---- plan_v2_failover_peers: announcer-aware tests ----

    #[test]
    fn plan_v2_candidates_are_preferred_then_announcers_only() {
        // Order: preferred → announcers. v2 peers that never announced the
        // hash (pid 2, pid 4) are not candidates.
        let plan = plan_v2_failover_peers(
            pid(1),
            vec![pid(3)],                         // announcer
            vec![pid(1), pid(2), pid(3), pid(4)], // full v2 list
            4,
        );
        assert_eq!(plan, vec![pid(1), pid(3)]);
    }

    #[test]
    fn plan_v2_preferred_takes_precedence_over_announcers() {
        // Even if `preferred` is not the first announcer, when it's in the
        // v2 list it leads.
        let plan =
            plan_v2_failover_peers(pid(1), vec![pid(2), pid(3)], vec![pid(1), pid(2), pid(3)], 3);
        assert_eq!(plan, vec![pid(1), pid(2), pid(3)]);
    }

    #[test]
    fn plan_v2_dedups_preferred_across_announcers() {
        // A peer appearing as both preferred and announcer shows up once.
        let plan =
            plan_v2_failover_peers(pid(1), vec![pid(1), pid(2)], vec![pid(1), pid(2), pid(3)], 3);
        assert_eq!(plan, vec![pid(1), pid(2)]);
    }

    #[test]
    fn plan_v2_truncates_to_max_attempts() {
        let plan = plan_v2_failover_peers(
            pid(1),
            vec![pid(2), pid(3)],
            vec![pid(1), pid(2), pid(3), pid(4)],
            2,
        );
        assert_eq!(plan, vec![pid(1), pid(2)]);
    }

    #[test]
    fn plan_v2_announcers_only_when_preferred_not_v2() {
        // Non-v2 preferred is dropped; announcers (v2) form the whole plan.
        let plan =
            plan_v2_failover_peers(pid(9), vec![pid(3), pid(4)], vec![pid(2), pid(3), pid(4)], 3);
        assert_eq!(plan, vec![pid(3), pid(4)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_vote_broadcast_for_evn_or_proxyed_peer() {
        assert!(should_allow_vote_broadcast(true, None, None, 1000));
    }

    #[test]
    fn allow_vote_broadcast_when_td_delta_within_threshold() {
        let local_td = Some(10_000u128);
        let peer_td = Some(alloy_primitives::U256::from(10_500u64));
        assert!(should_allow_vote_broadcast(false, local_td, peer_td, 1000));
    }

    #[test]
    fn reject_vote_broadcast_when_td_delta_exceeds_threshold() {
        let local_td = Some(10_000u128);
        let peer_td = Some(alloy_primitives::U256::from(11_500u64));
        assert!(!should_allow_vote_broadcast(false, local_td, peer_td, 1000));
    }

    #[test]
    fn allow_vote_broadcast_when_td_missing() {
        assert!(should_allow_vote_broadcast(false, Some(10_000u128), None, 1000));
        assert!(should_allow_vote_broadcast(
            false,
            None,
            Some(alloy_primitives::U256::from(10_000u64)),
            1000
        ));
    }
}
