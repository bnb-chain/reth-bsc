//! Transport-only Sentry shortcut. Never publish these blocks to the importer, vote pool,
//! regular announcement cache or RPC as validated data.
use super::{
    block_import::service::BlockMsg, bsc_protocol::registry, evn::NetworkRole,
    BscNetworkPrimitives, BscNewBlock,
};
use crate::{node::miner::startup_diagnostics, BscBlock};
use alloy_primitives::{keccak256, map::B256Set, B256, U128, U256};
use alloy_rlp::Encodable;
use parking_lot::Mutex;
use reth_chainspec::ChainInfo;
use reth_network::{message::PeerMessage, BlockAnnouncementGuard};
use reth_network_api::PeerId;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const WINDOW: usize = 32;
const TTL: Duration = Duration::from_secs(30);
const PACKET_BYTES: usize = 10 << 20;
const CACHE_BYTES: usize = 64 << 20;

/// Static authenticated NodeIDs, independent of EVN and proxy membership.
#[derive(Debug, Clone)]
pub struct EarlyRelayConfig {
    sources: B256Set,
    targets: B256Set,
}

impl EarlyRelayConfig {
    pub fn new(
        role: NetworkRole,
        enabled: bool,
        sources: &[B256],
        targets: &[B256],
    ) -> eyre::Result<Option<Self>> {
        eyre::ensure!(
            !sources.contains(&B256::ZERO) && !targets.contains(&B256::ZERO),
            "early relay NodeIDs must be nonzero"
        );
        if !enabled {
            return Ok(None);
        }
        eyre::ensure!(role == NetworkRole::Sentry, "early block relay requires Sentry mode");
        eyre::ensure!(
            !sources.is_empty() && !targets.is_empty(),
            "early block relay requires both source and target NodeIDs"
        );
        Ok(Some(Self {
            sources: sources.iter().copied().collect(),
            targets: targets.iter().copied().collect(),
        }))
    }
}

pub(super) struct EarlyRelay {
    config: EarlyRelayConfig,
    entries: Mutex<HashMap<B256, Entry>>,
    generation: AtomicU64,
}

struct Entry {
    packet: Arc<BscNewBlock>,
    expires: Instant,
    bytes: usize,
}

impl EarlyRelay {
    pub(super) fn new(config: EarlyRelayConfig) -> Self {
        Self { config, entries: Mutex::default(), generation: AtomicU64::new(0) }
    }

    pub(super) fn is_source(&self, peer: PeerId) -> bool {
        self.config.sources.contains(&keccak256(peer))
    }

    pub(super) fn expire(&self) {
        let now = Instant::now();
        self.entries.lock().retain(|_, entry| entry.expires > now);
    }

    pub(super) fn clear(&self) {
        let mut entries = self.entries.lock();
        self.generation.fetch_add(1, Ordering::Relaxed);
        entries.clear();
    }

    pub(super) fn imported(&self, hash: B256) {
        self.entries.lock().remove(&hash);
    }

    fn packet(&self, hash: B256) -> Option<Arc<BscNewBlock>> {
        let entries = self.entries.lock();
        let entry = entries.get(&hash)?;
        (entry.expires > Instant::now()).then(|| entry.packet.clone())
    }

    pub(super) fn by_hash(&self, hash: B256) -> Option<Arc<BscBlock>> {
        Some(Arc::new(self.packet(hash)?.0.block.clone()))
    }

    // Called only for full NewBlock ingress after DA, header sanity and body commitments.
    // The normal import path still owns the original packet, including the peer's TD.
    pub(super) fn relay(
        self: &Arc<Self>,
        source: PeerId,
        block: BlockMsg,
        head: impl FnOnce() -> Option<ChainInfo>,
        anchor_td: impl FnOnce(B256) -> Option<U256>,
    ) {
        let result = self.admit(source, block, head, anchor_td, startup_diagnostics::wall_ms());
        metrics::counter!("bsc.network.early_relay.admission_total",
            "result" => result.as_ref().err().copied().unwrap_or("accepted"))
        .increment(1);
        let Ok(block) = result else { return };
        let Some(net) = crate::shared::get_network_handle() else { return };
        let cache = self.clone();
        let guard: BlockAnnouncementGuard<BscNetworkPrimitives> = Arc::new(move |message| {
            matches!(message, PeerMessage::NewBlock(b)
                if cache.packet(b.hash).is_some_and(|packet| Arc::ptr_eq(&packet, &b.block)))
        });
        for peer in registry::early_targets(source, &self.config.targets) {
            let queued = net
                .try_send_block_announcement_once(
                    peer,
                    PeerMessage::NewBlock(block.clone()),
                    Some(guard.clone()),
                )
                .is_ok();
            metrics::counter!("bsc.network.early_relay.manager_total",
                "result" => if queued { "queued" } else { "rejected" })
            .increment(1);
            if queued {
                startup_diagnostics::RelayStage::EarlyManager.observe(block.hash);
            }
        }
    }

    fn admit(
        &self,
        source: PeerId,
        mut block: BlockMsg,
        head: impl FnOnce() -> Option<ChainInfo>,
        anchor_td: impl FnOnce(B256) -> Option<U256>,
        wall_ms: u128,
    ) -> Result<BlockMsg, &'static str> {
        if !self.is_source(source) {
            return Err("source");
        }
        // A reorg while reading the provider must also invalidate in-flight admissions.
        let generation = self.generation.load(Ordering::Relaxed);
        let head = head().ok_or("head")?;
        let header = &block.block.0.block.header;
        let distance = header.number.saturating_sub(head.best_number);
        if !(1..=WINDOW as u64).contains(&distance) {
            return Err("height");
        }
        let timestamp = startup_diagnostics::header_ms(header) as u128;
        if wall_ms.saturating_sub(timestamp) > TTL.as_millis() || timestamp > wall_ms + 1000 {
            return Err("timestamp");
        }
        // No provider IO, RLP sizing or large block copies under the cache lock.
        let parent = header.parent_hash;
        let difficulty = header.difficulty;
        if difficulty.is_zero() {
            return Err("difficulty");
        }
        // Pre-Cancun validation does not require sidecars. Never use that exception
        // to relay a blob transaction without its committed gas and available data.
        if header.blob_gas_used.is_none()
            && block.block.0.block.body.inner.transactions.iter().any(|tx| tx.is_eip4844())
        {
            return Err("blob");
        }
        let now = Instant::now();
        let mut expires = now + TTL;
        let parent_td = if distance == 1 {
            if parent != head.best_hash {
                return Err("parent");
            }
            anchor_td(parent).ok_or("anchor")?
        } else {
            // ATTENTION: Early relay is experimental and disabled by default. This walk checks
            // linkage to the executed head only. An INVALID response from the Engine does not
            // evict the rejected block or its descendants. While cached, they can still anchor
            // early relays. Even peers outside the target list can fetch them by exact hash.
            let entries = self.entries.lock();
            let mut cursor = parent;
            for offset in (1..distance).rev() {
                let entry = entries.get(&cursor).ok_or("parent")?;
                let ancestor = &entry.packet.0.block.header;
                if entry.expires <= now || ancestor.number != head.best_number + offset {
                    return Err("parent");
                }
                expires = expires.min(entry.expires);
                cursor = ancestor.parent_hash;
            }
            if cursor != head.best_hash {
                return Err("parent");
            }
            U256::from(entries[&parent].packet.0.td.to::<u128>())
        };
        let td = parent_td
            .checked_add(difficulty)
            .filter(|v| *v <= U256::from(u128::MAX))
            .ok_or("td")?;
        let td = U128::from(td.to::<u128>());
        if block.block.0.td != td {
            Arc::make_mut(&mut block.block).0.td = td;
        }
        let bytes = block.block.length();
        if bytes > PACKET_BYTES {
            return Err("size");
        }
        let mut entries = self.entries.lock();
        let now = Instant::now();
        if generation != self.generation.load(Ordering::Relaxed) {
            return Err("reorg");
        }
        entries.retain(|_, e| e.expires > now);
        if expires <= now || (distance > 1 && !entries.contains_key(&parent)) {
            return Err("parent");
        }
        if entries.contains_key(&block.hash) {
            return Err("duplicate");
        }
        if entries.len() >= WINDOW
            || entries.values().map(|e| e.bytes).sum::<usize>() + bytes > CACHE_BYTES
        {
            return Err("capacity");
        }
        entries.insert(block.hash, Entry { packet: block.block.clone(), expires, bytes });
        Ok(block)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::network::announced_blocks::AnnouncedBlocks;
    use alloy_consensus::Header;
    use reth_eth_wire::NewBlock;
    use reth_network::eth_requests::EthBlockSource;

    const SOURCE: PeerId = PeerId::repeat_byte(1);
    const HEAD: ChainInfo = ChainInfo { best_hash: B256::repeat_byte(2), best_number: 100 };

    fn cache() -> EarlyRelay {
        let cfg = EarlyRelayConfig::new(
            NetworkRole::Sentry,
            true,
            &[keccak256(SOURCE)],
            &[B256::repeat_byte(4)],
        )
        .unwrap()
        .unwrap();
        EarlyRelay::new(cfg)
    }

    fn child(parent_hash: B256, number: u64) -> BlockMsg {
        let header = Header {
            parent_hash,
            number,
            timestamp: 100,
            difficulty: U256::from(2),
            ..Default::default()
        };
        BlockMsg {
            hash: header.hash_slow(),
            block: Arc::new(BscNewBlock(
                NewBlock { block: BscBlock { header, ..Default::default() }, td: U128::MAX },
                None,
            )),
        }
    }

    fn insert(cache: &EarlyRelay, block: BlockMsg) -> Result<BlockMsg, &'static str> {
        cache.admit(
            SOURCE,
            block,
            || Some(HEAD),
            |hash| {
                assert_eq!(hash, HEAD.best_hash);
                Some(U256::from(500))
            },
            100_000,
        )
    }

    #[test]
    fn explicit_sentry_only() {
        let ids = [keccak256(SOURCE)];
        for role in [NetworkRole::FullNode, NetworkRole::Validator, NetworkRole::Sentry] {
            assert!(EarlyRelayConfig::new(role, false, &ids, &ids).unwrap().is_none());
            assert_eq!(
                EarlyRelayConfig::new(role, true, &ids, &ids).is_ok(),
                role == NetworkRole::Sentry
            );
        }
        for (src, dst) in [(&[][..], &ids[..]), (&ids[..], &[][..]), (&[B256::ZERO][..], &ids[..])]
        {
            assert!(EarlyRelayConfig::new(NetworkRole::Sentry, true, src, dst).is_err());
        }
    }

    #[test]
    fn paused_execution_serves_only_exact_hash_and_reconstructs_td() {
        let early = Arc::new(cache());
        let mut retained = AnnouncedBlocks::default();
        retained.early = Some(early.clone());
        let mut parent = HEAD.best_hash;
        for height in 101..=103 {
            let original = child(parent, height);
            let packet = insert(&early, original.clone()).unwrap();
            assert_eq!(packet.block.0.td, U128::from(500 + 2 * (height - 100)));
            assert_eq!(original.block.0.td, U128::MAX);
            assert!(retained.get(packet.hash).is_none());
            assert!(retained.republish(packet.hash).is_none());
            parent = packet.hash;
        }
        let tip = parent;
        for height in (101..=103).rev() {
            let data = retained.block_by_hash(parent).unwrap();
            assert_eq!(data.header.number, height);
            parent = data.header.parent_hash;
        }
        assert_eq!(parent, HEAD.best_hash);
        let changed = ChainInfo { best_hash: B256::ZERO, ..HEAD };
        assert_eq!(
            early.admit(SOURCE, child(tip, 104), || Some(changed), |_| None, 100_000).unwrap_err(),
            "parent"
        );
        retained.canonical_change([parent], [B256::ZERO]);
        assert!(retained.block_by_hash(tip).is_none());
    }

    #[test]
    fn reject_unknown_source_disconnected_stale_or_unrepresentable_packets() {
        let cache = cache();
        let b = child(HEAD.best_hash, 101);
        assert_eq!(
            cache.admit(PeerId::ZERO, b.clone(), || panic!(), |_| panic!(), 100_000).unwrap_err(),
            "source"
        );
        for (height, reason) in [(100, "height"), (101, "parent"), (102, "parent"), (133, "height")]
        {
            assert_eq!(insert(&cache, child(B256::ZERO, height)).unwrap_err(), reason);
        }
        for (now, td, reason) in [
            (98_999, None, "timestamp"),
            (130_001, None, "timestamp"),
            (100_000, None, "anchor"),
            (100_000, Some(U256::from(u128::MAX)), "td"),
            (100_000, Some(U256::MAX), "td"),
        ] {
            assert_eq!(
                cache.admit(SOURCE, b.clone(), || Some(HEAD), |_| td, now).unwrap_err(),
                reason
            );
        }
        assert!(cache.entries.lock().is_empty());
    }

    #[test]
    fn reorg_during_anchor_read_and_bad_packets_do_not_populate_cache() {
        let cache = cache();
        let b = child(HEAD.best_hash, 101);
        let result = cache.admit(
            SOURCE,
            b.clone(),
            || Some(HEAD),
            |_| {
                cache.clear();
                Some(U256::from(500))
            },
            100_000,
        );
        assert_eq!(result.unwrap_err(), "reorg");
        let mut invalid = b.clone();
        let header = &mut Arc::make_mut(&mut invalid.block).0.block.header;
        header.difficulty = U256::ZERO;
        invalid.hash = header.hash_slow();
        assert_eq!(insert(&cache, invalid).unwrap_err(), "difficulty");

        let mut oversized = b;
        let header = &mut Arc::make_mut(&mut oversized.block).0.block.header;
        header.extra_data = vec![0; PACKET_BYTES].into();
        oversized.hash = header.hash_slow();
        assert_eq!(insert(&cache, oversized).unwrap_err(), "size");
        assert!(cache.entries.lock().is_empty());
    }

    #[test]
    fn saturation_never_evicts_ancestors_or_refreshes_echoes() {
        let cache = cache();
        let first = insert(&cache, child(HEAD.best_hash, 101)).unwrap();
        let expires = cache.entries.lock()[&first.hash].expires;
        assert_eq!(insert(&cache, first.clone()).unwrap_err(), "duplicate");
        assert_eq!(cache.entries.lock()[&first.hash].expires, expires);
        let mut parent = first.hash;
        for height in 102..=132 {
            parent = insert(&cache, child(parent, height)).unwrap().hash;
        }
        let mut fork = child(HEAD.best_hash, 101);
        Arc::make_mut(&mut fork.block).0.block.header.timestamp += 1;
        fork.hash = fork.block.0.block.header.hash_slow();
        assert_eq!(insert(&cache, fork.clone()).unwrap_err(), "capacity");
        assert!(cache.by_hash(first.hash).is_some());
        cache.imported(parent);
        cache.entries.lock().get_mut(&first.hash).unwrap().bytes = CACHE_BYTES;
        assert_eq!(insert(&cache, fork).unwrap_err(), "capacity");
        cache.entries.lock().get_mut(&first.hash).unwrap().expires = Instant::now();
        assert!(cache.by_hash(first.hash).is_none());
        cache.expire();
        assert!(!cache.entries.lock().contains_key(&first.hash));
    }
}
