#![allow(clippy::owned_cow)]
use crate::{
    chainspec::BscChainSpec,
    node::{
        engine_api::payload::BscPayloadTypes,
        miner::signer::{is_signer_initialized, sign_system_transaction},
        network::{
            block_import::{handle::ImportHandle, BscBlockImport},
            evn_peers::peer_id_to_node_id,
        },
        primitives::{BscBlobTransactionSidecar, BscPrimitives},
        BscNode,
    },
    BscBlock,
};
use alloy_primitives::{Address, U256};
use alloy_rlp::{Decodable, Encodable};
use alloy_rpc_types::TransactionRequest as RpcTransactionRequest;
use announced_blocks::AnnouncedBlocks;
use block_import::publication::Publication;
use handshake::BscHandshake;
use reth::{
    api::{FullNodeTypes, TxTy},
    args::DefaultNetworkArgs,
    builder::{components::NetworkBuilder, BuilderContext},
    transaction_pool::{PoolTransaction, TransactionPool},
};
use reth_chainspec::EthChainSpec;
use reth_discv4::Discv4Config;
use reth_engine_primitives::ConsensusEngineHandle;
use reth_eth_wire::{
    BasicNetworkPrimitives, EthVersion, HelloMessageWithProtocols, NewBlock, NewBlockPayload,
};
use reth_ethereum_primitives::{PooledTransactionVariant, TransactionSigned};
use reth_network::{NetworkConfig, NetworkHandle, NetworkManager, PeersConfig, SessionsConfig};
use reth_network_api::PeersInfo;
use reth_network_peers::NodeRecord;
use reth_provider::{CanonStateSubscriptions, HeaderProvider, StateProviderFactory};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot, Mutex};
use tracing::{debug, info, warn};
use transaction_policy::BscTransactionPropagationPolicy;

pub(crate) mod announced_blocks;
mod early_relay;
pub use early_relay::EarlyRelayConfig;
pub mod block_import;
pub(crate) mod blocks_by_range;
pub mod bootnodes;
#[cfg(test)]
mod broadcast_validation;
pub(crate) mod data_availability;
pub mod evn;
pub mod evn_peers;
pub mod handshake;
mod status;
mod transaction_policy;
pub(crate) mod upgrade_status;
pub(crate) mod votes;
pub(crate) mod bsc_protocol {
    pub mod protocol {
        pub mod handler;
        pub mod proto;
    }
    pub mod registry;
    pub mod stream;
}
/// BSC `NewBlock` message value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BscNewBlock(pub NewBlock<BscBlock>, pub Option<alloy_primitives::Bytes>);

impl BscNewBlock {
    /// Match go-bsc EncodeNewBlockWithBAL after TD normalization. Count the complete
    /// RLP packet, including sidecars, but exclude the ETH message code and framing.
    fn can_broadcast_full(&self) -> bool {
        match (self.0.block.header.block_access_list_hash, &self.1) {
            (None, None) => true, // Legacy block.
            (Some(_), Some(raw)) => {
                !raw.is_empty() && self.length() <= reth_eth_wire_types::message::MAX_MESSAGE_SIZE
            }
            _ => false,
        }
    }
}

mod rlp {
    use super::*;
    use crate::BscBlockBody;
    use alloy_consensus::{BlockBody, Header};
    use alloy_primitives::U128;
    use alloy_rlp::{RlpDecodable, RlpEncodable};
    use alloy_rpc_types::Withdrawals;
    use reth_ethereum_primitives::TransactionSigned;
    use std::borrow::Cow;

    #[derive(RlpEncodable, RlpDecodable)]
    #[rlp(trailing)]
    struct BlockHelper<'a> {
        header: Cow<'a, Header>,
        transactions: Cow<'a, Vec<TransactionSigned>>,
        ommers: Cow<'a, Vec<Header>>,
        withdrawals: Option<Cow<'a, Withdrawals>>,
    }

    #[derive(RlpEncodable, RlpDecodable)]
    #[rlp(trailing)]
    struct BscNewBlockHelper<'a> {
        block: BlockHelper<'a>,
        td: U128,
        sidecars: Option<Cow<'a, Vec<BscBlobTransactionSidecar>>>,
        block_access_list: Option<alloy_primitives::Bytes>,
    }

    impl<'a> From<&'a BscNewBlock> for BscNewBlockHelper<'a> {
        fn from(value: &'a BscNewBlock) -> Self {
            let BscNewBlock(
                NewBlock {
                    block:
                        BscBlock {
                            header,
                            body:
                                BscBlockBody {
                                    inner: BlockBody { transactions, ommers, withdrawals },
                                    sidecars,
                                },
                        },
                    td,
                },
                block_access_list,
            ) = value;

            Self {
                block: BlockHelper {
                    header: Cow::Borrowed(header),
                    transactions: Cow::Borrowed(transactions),
                    ommers: Cow::Borrowed(ommers),
                    withdrawals: withdrawals.as_ref().map(Cow::Borrowed),
                },
                td: *td,
                sidecars: sidecars
                    .as_ref()
                    .map(Cow::Borrowed)
                    .or_else(|| block_access_list.as_ref().map(|_| Cow::Owned(Vec::new()))),
                block_access_list: block_access_list.clone(),
            }
        }
    }

    impl Encodable for BscNewBlock {
        fn encode(&self, out: &mut dyn bytes::BufMut) {
            BscNewBlockHelper::from(self).encode(out);
        }

        fn length(&self) -> usize {
            BscNewBlockHelper::from(self).length()
        }
    }

    impl Decodable for BscNewBlock {
        fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
            let BscNewBlockHelper {
                block: BlockHelper { header, transactions, ommers, withdrawals },
                td,
                sidecars,
                block_access_list,
            } = BscNewBlockHelper::decode(buf)?;

            Ok(BscNewBlock(
                NewBlock {
                    block: BscBlock {
                        header: header.into_owned(),
                        body: BscBlockBody {
                            inner: BlockBody {
                                transactions: transactions.into_owned(),
                                ommers: ommers.into_owned(),
                                withdrawals: withdrawals.map(|w| w.into_owned()),
                            },
                            sidecars: sidecars.map(|s| s.into_owned()),
                        },
                    },
                    td,
                },
                block_access_list.filter(|raw| !raw.is_empty()),
            ))
        }
    }
}

impl NewBlockPayload for BscNewBlock {
    type Block = BscBlock;

    fn block(&self) -> &Self::Block {
        &self.0.block
    }

    fn td(&self) -> Option<U256> {
        Some(U256::from(self.0.td.to::<u128>()))
    }
}

/// Network primitives for BSC.
pub type BscNetworkPrimitives =
    BasicNetworkPrimitives<BscPrimitives, PooledTransactionVariant, BscNewBlock>;

/// A basic bsc network builder.
#[derive(Debug)]
pub struct BscNetworkBuilder {
    sync_config: Arc<block_import::config::BlockSyncConfig>,
    engine_handle_rx: Arc<Mutex<Option<oneshot::Receiver<ConsensusEngineHandle<BscPayloadTypes>>>>>,
    announced_blocks: Arc<AnnouncedBlocks>,
    disable_proactive_tx_broadcast: bool,
    full_tx_peers: Arc<alloy_primitives::map::B256Set>,
}

// Go-BSC applies the 10 MiB limit to the payload after splitting off the ETH code.
// Reth checks the whole frame before decoding its one-byte code. Respect explicit CLI limits.
fn eth_frame_limit(configured: Option<std::num::NonZeroUsize>) -> usize {
    configured
        .map_or(reth_eth_wire_types::message::MAX_MESSAGE_SIZE + 1, std::num::NonZeroUsize::get)
}

fn apply_bsc_eth_protocol_overrides(hello: &mut HelloMessageWithProtocols) {
    // Keep the BSC release policy independent of the upstream Ethereum defaults.
    hello.protocols.retain(|protocol| protocol.cap.name != "eth");
    hello.protocols.extend([
        EthVersion::Eth68.into(),
        EthVersion::Eth70.into(),
        EthVersion::Eth71.into(),
    ]);
}

/// Network CLI defaults for BSC, installed before parsing node arguments.
///
/// Match Geth's 32768-entry per-peer transaction history. A short history can forget the
/// source of a transaction before pending-pool propagation and send it back to that source.
/// Explicit `--max-seen-tx-history` values still override this default.
pub fn bsc_network_args() -> DefaultNetworkArgs {
    DefaultNetworkArgs::default().with_max_seen_tx_history(32 * 1024)
}

fn apply_bsc_discv4_overrides<I>(discv4_config: &mut Option<Discv4Config>, boot_nodes: Option<I>)
where
    I: IntoIterator<Item = NodeRecord>,
{
    let Some(discv4_config) = discv4_config.as_mut() else {
        return;
    };

    if let Some(boot_nodes) = boot_nodes {
        discv4_config.bootstrap_nodes.extend(boot_nodes);
    }
    discv4_config.lookup_interval = Duration::from_millis(500);
}

/// Align reth-bsc's per-peer punishment profile with geth-bsc.
///
/// Upstream reth treats a single ProtocolBreach as fatal
/// (`bad_protocol = i32::MIN`) and bans for 12h; BSC mainnet's load
/// profile fires those triggers on legitimate peers. geth-bsc has no
/// reputation memory and runs fine. See
/// docs/superpowers/p2p-stability-phase1.md for the full rationale.
fn apply_bsc_peer_stability_overrides(
    peers_config: &mut PeersConfig,
    sessions_config: &mut SessionsConfig,
    user_max_outbound: Option<usize>,
) {
    // BANNED_REPUTATION = -51200. Weights below picked so a single event
    // does not cross it: ~4 bad_protocol, ~13 failed_to_connect, or ~50
    // timeout/dropped events to reach ban — vs. geth-bsc which never bans.
    peers_config.ban_duration = Duration::from_secs(60);
    peers_config.reputation_weights.bad_protocol = -16384;
    peers_config.reputation_weights.failed_to_connect = -4096;
    peers_config.reputation_weights.timeout = -1024;
    peers_config.reputation_weights.dropped = -1024;

    // Soft per-request abandonment still happens at internal_request_timeout
    // (adaptive 2-20s); this is just the deadline for declaring ProtocolBreach.
    sessions_config.protocol_breach_request_timeout = Duration::from_secs(600);

    // Tentative: widen outbound pipeline against BSC mainnet's ~5-10% dial success rate.
    // The raised outbound cap is a default only; an explicit --max-outbound-peers or
    // --max-peers (already baked into peers_config by the CLI) wins.
    peers_config.connection_info.max_concurrent_outbound_dials = 64;
    if user_max_outbound.is_none() {
        peers_config.connection_info.max_outbound = 256;
    }

    // Tentative: 30s covers cross-region bootnode handshakes that clip at the 20s default.
    sessions_config.pending_session_timeout = Duration::from_secs(30);

    // Tentative: default 5 evicts peers permanently after 6 transient failures, which
    // BSC mainnet's TooManyPeers/RST rate triggers in minutes; raise the floor.
    peers_config.max_backoff_count = 32;
}

impl BscNetworkBuilder {
    pub fn new(
        engine_handle_rx: Arc<
            Mutex<Option<oneshot::Receiver<ConsensusEngineHandle<BscPayloadTypes>>>>,
        >,
    ) -> Self {
        Self {
            engine_handle_rx,
            sync_config: Arc::new(block_import::config::BlockSyncConfig::default()),
            announced_blocks: Arc::default(),
            disable_proactive_tx_broadcast: false,
            full_tx_peers: Default::default(),
        }
    }
}

impl Default for BscNetworkBuilder {
    fn default() -> Self {
        let (_tx, rx) = oneshot::channel();
        Self::new(Arc::new(Mutex::new(Some(rx))))
    }
}

impl BscNetworkBuilder {
    /// Use per-node retrieval limits and the startup catch-up admission gate.
    pub fn with_sync_config(mut self, config: Arc<block_import::config::BlockSyncConfig>) -> Self {
        self.sync_config = config;
        self
    }

    /// Disable unsolicited transaction bodies and hashes without changing request permissions.
    /// Defaults to false; inbound transactions and explicit fetches remain enabled.
    pub fn with_disable_proactive_tx_broadcast(mut self, disabled: bool) -> Self {
        self.disable_proactive_tx_broadcast = disabled;
        self
    }

    pub(super) fn with_early_relay(mut self, config: Option<EarlyRelayConfig>) -> Self {
        if let Some(config) = config {
            Arc::get_mut(&mut self.announced_blocks)
                .expect("network builder has not shared its cache yet")
                .early = Some(Arc::new(early_relay::EarlyRelay::new(config)));
        }
        self
    }

    /// Add static recipients to ordinary full transaction fanout without granting trust.
    pub fn with_full_tx_peers(mut self, peers: Arc<alloy_primitives::map::B256Set>) -> Self {
        self.full_tx_peers = peers;
        self
    }

    /// Returns the [`NetworkConfig`] that contains the settings to launch the p2p network.
    ///
    /// This applies the configured [`BscNetworkBuilder`] settings.
    pub fn network_config<Node>(
        self,
        ctx: &BuilderContext<Node>,
    ) -> eyre::Result<NetworkConfig<Node::Provider, BscNetworkPrimitives>>
    where
        Node: FullNodeTypes<Types = BscNode>,
    {
        let Self { engine_handle_rx, sync_config, announced_blocks, .. } = self;

        // Check if CLI bootnodes are provided and set bootnode override
        if let Some(cli_bootnodes) = ctx.config().network.resolved_bootnodes() {
            use crate::chainspec::bootnode_override;
            if let Err(e) = bootnode_override::set_bootnode_override(Some(cli_bootnodes)) {
                warn!(target: "bsc", "Failed to set bootnode override: {}", e);
            }
        } else {
            // No CLI bootnodes provided, disable override
            use crate::chainspec::bootnode_override;
            if let Err(e) = bootnode_override::set_bootnode_override(None) {
                warn!(target: "bsc", "Failed to disable bootnode override: {}", e);
            }
        }

        let network_builder = ctx.network_config_builder()?;

        let (to_import_net, from_network) = mpsc::channel(block_import::IMPORT_QUEUE_CAPACITY);
        let (to_local, from_local) = mpsc::channel(block_import::propagation::LOCAL_BLOCK_CAPACITY);
        let (to_network, import_outcome) = block_import::propagation::channel();

        let (to_hashes, from_hashes) = mpsc::channel(block_import::IMPORT_QUEUE_CAPACITY);
        let handle = ImportHandle::new(to_import_net.clone(), to_hashes, import_outcome);

        // Share bounded local ingress between mined blocks and selected BEP-675 BidBlocks.
        // Selected sealed, unexecuted BidBlocks still use broadcast-then-verify (zero-simulate).
        if crate::shared::set_local_block_import_sender(to_local).is_err() {
            warn!(target: "bsc", "Local block import sender already initialised; overriding skipped");
        }

        // Import the necessary types for block import service
        use crate::node::network::block_import::service::ImportService;

        // Clone needed values before moving into the async closure
        let provider = ctx.provider().clone();
        let chain_spec = ctx.chain_spec().clone();
        let publication =
            Publication::from_provider(announced_blocks, provider.clone(), chain_spec.clone());
        let import_publication = publication.clone();
        let canonical_notifications = provider.subscribe_to_canonical_state();

        // Install a cached full block provider so BSC BlocksByRange replies can include
        // full bodies when blocks are in the provider (DB + canonical in-memory state),
        // not just the broadcast-populated BODY_CACHE.
        {
            use reth_provider::BlockReader;
            struct CachedFullBlockProvider<P> {
                inner: P,
            }
            impl<P> crate::shared::FullBlockProvider for CachedFullBlockProvider<P>
            where
                P: BlockReader<Block = crate::node::primitives::BscBlock>
                    + Clone
                    + Send
                    + Sync
                    + 'static,
            {
                fn block_by_hash(
                    &self,
                    hash: &alloy_primitives::B256,
                ) -> Option<crate::node::primitives::BscBlock> {
                    crate::shared::get_cached_block_by_hash(hash)
                        .or_else(|| self.inner.block_by_hash(*hash).ok().flatten())
                }
                fn block_by_number(
                    &self,
                    number: u64,
                ) -> Option<crate::node::primitives::BscBlock> {
                    // A publication at this height may be on a different fork.
                    let hash = self.inner.block_hash(number).ok().flatten()?;
                    self.block_by_hash(&hash).filter(|b| b.header.hash_slow() == hash)
                }
            }

            let _ = crate::shared::set_full_block_provider(Arc::new(CachedFullBlockProvider {
                inner: provider.clone(),
            }));
        }

        // Spawn the critical ImportService task exactly like the official implementation
        ctx.task_executor().spawn_critical_task("block import", async move {
            let handle = engine_handle_rx
                .lock()
                .await
                .take()
                .expect("node should only be launched once")
                .await
                .expect("engine handle sender dropped before the beacon engine was built");

            // This task is critical: returning quietly would leave the node without block
            // import, so surface the error and let the node go down with it.
            if let Err(err) = ImportService::new(
                provider,
                chain_spec,
                handle,
                from_network,
                from_local,
                from_hashes,
                to_network,
            )
            .with_sync_config(sync_config)
            .with_publication(import_publication, canonical_notifications)
            .await
            {
                tracing::error!(target: "bsc::network", ?err, "Block import service exited");
                panic!("block import service exited: {err:?}");
            }
        });

        // Keep the canonical startup head set on `network_builder` by
        // `ctx.network_config_builder()` so the fork filter, status ForkId, and startup discovery
        // ENRs match the node's synced tip.
        let mut network_builder = network_builder
            .boot_nodes(ctx.chain_spec().bootnodes().unwrap_or_default())
            .with_pow()
            .block_import(Box::new(BscBlockImport::new(handle).with_publication(publication)))
            .eth_rlpx_handshake(Arc::new(BscHandshake::default()))
            // Advertise both bsc/2 (with range messages) and bsc/1 (votes only)
            .add_rlpx_sub_protocol(bsc_protocol::protocol::handler::BscProtocolHandlerV2)
            .add_rlpx_sub_protocol(bsc_protocol::protocol::handler::BscProtocolHandlerV1);

        // Apply proxyed peer IDs if configured
        if let Some(proxyed_peer_ids) = crate::shared::get_proxyed_peer_ids() {
            network_builder = network_builder.proxied_peers(proxyed_peer_ids.clone());
        }

        let peer_id = network_builder.get_peer_id();
        let mut network_config = ctx.build_network_config(network_builder);
        network_config.eth_max_message_size =
            eth_frame_limit(ctx.config().network.eth_max_message_size);
        apply_bsc_eth_protocol_overrides(&mut network_config.hello_message);
        apply_bsc_discv4_overrides(
            &mut network_config.discovery_v4_config,
            ctx.chain_spec().bootnodes(),
        );
        apply_bsc_peer_stability_overrides(
            &mut network_config.peers_config,
            &mut network_config.sessions_config,
            ctx.config().network.resolved_max_outbound_peers(),
        );
        network_config.status.forkid = network_config.fork_filter.current();
        let head = ctx.head();
        let total_difficulty =
            ctx.provider().header_td_by_number(head.number)?.ok_or_else(|| {
                eyre::eyre!("Missing total difficulty for network head {}", head.number)
            })?;
        network_config.status.blockhash = head.hash;
        network_config.status.total_difficulty = Some(total_difficulty);
        network_config.status.latest_block = Some(head.number);

        // Initialize BSC protocol registry with proxied peers from config
        // This mirrors the same functionality in the main peer manager
        let proxied_node_ids = network_config.peers_config.proxied_node_ids.clone();
        if !proxied_node_ids.is_empty() {
            tracing::info!(
                target: "bsc::net",
                count = proxied_node_ids.len(),
                "Initializing BSC protocol with proxied peers"
            );
            crate::node::network::bsc_protocol::registry::initialize_proxyed_peers(
                proxied_node_ids,
            );
        }

        debug!(
            target: "bsc::net",
            peer_id = peer_id_to_node_id(peer_id),
            version = ?network_config.status.version,
            td = ?network_config.status.total_difficulty,
            blockhash = ?network_config.status.blockhash,
            genesis = ?network_config.status.genesis,
            "Initialized BSC network configuration"
        );

        Ok(network_config)
    }
}

impl<Node, Pool> NetworkBuilder<Node, Pool> for BscNetworkBuilder
where
    Node: FullNodeTypes<Types = BscNode>,
    Pool: TransactionPool<
            Transaction: PoolTransaction<
                Consensus = TxTy<Node::Types>,
                Pooled = PooledTransactionVariant,
            >,
        > + Unpin
        + 'static,
{
    type Network = NetworkHandle<BscNetworkPrimitives>;

    async fn build_network(
        self,
        ctx: &BuilderContext<Node>,
        pool: Pool,
    ) -> eyre::Result<Self::Network> {
        let announced_blocks = self.announced_blocks.clone();
        let disable_proactive_tx_broadcast = self.disable_proactive_tx_broadcast;
        let full_tx_peers = self.full_tx_peers.clone();
        let network_config = self.network_config(ctx)?;
        let network =
            NetworkManager::builder(network_config).await?.with_eth_block_source(announced_blocks);
        let transactions_manager_config = ctx.config().network.transactions_manager_config();
        let tx_seen_history = transactions_manager_config.max_transactions_seen_by_peer_history;
        metrics::gauge!("network.tx_peer_seen_history_limit").set(f64::from(tx_seen_history));
        metrics::gauge!("network.tx_proactive_broadcast_disabled")
            .set(if disable_proactive_tx_broadcast { 1.0 } else { 0.0 });
        let handle = ctx.start_network_with(
            network,
            pool,
            transactions_manager_config,
            BscTransactionPropagationPolicy::new(
                ctx.config().network.tx_propagation_policy,
                disable_proactive_tx_broadcast,
            )
            .with_full_tx_peers(full_tx_peers),
        );
        info!(target: "reth::cli", enode=%handle.local_node_record(), tx_seen_history, disable_proactive_tx_broadcast, "P2P networking initialized");

        let local_peer_id = handle.peer_id();
        if crate::shared::set_local_peer_id(*local_peer_id).is_err() {
            warn!(target: "reth::cli", "Failed to set global local peer ID - already set");
        } else {
            let node_id = alloy_primitives::keccak256(local_peer_id);
            let node_id_short =
                format!("{:016x}", u64::from_be_bytes(node_id.0[..8].try_into().expect("8 bytes")));
            info!(
                target: "reth::cli",
                peer_id = %local_peer_id,
                node_id = %node_id,
                node_id_short = %node_id_short,
                "Local peer ID set globally (node_id = keccak256(peer_id); use node_id or node_id_short to grep BSC geth logs)"
            );
        }

        if let Err(_h) = crate::shared::set_network_handle(handle.clone()) {
            warn!(target: "bsc::evn", "Network handle already initialised; overriding skipped");
        }

        let role = evn::NetworkRole::current();
        info!(target: "bsc::evn", ?role, evn = evn::is_evn_enabled(),
            proxied_peers = crate::shared::get_proxyed_peer_ids().map_or(0, Vec::len),
            "BSC network role");
        if role != evn::NetworkRole::Validator {
            bsc_protocol::registry::start_vote_relay();
        }

        if crate::node::network::evn::is_evn_enabled() {
            ctx.task_executor().spawn_critical_task(
                "evn-canonical-membership",
                evn_peers::follow_canonical_membership(
                    ctx.provider().clone(),
                    ctx.chain_spec().clone(),
                    ctx.provider().subscribe_to_canonical_state(),
                ),
            );
            spawn_evn_sync_watcher(ctx, handle.clone());
        }

        Ok(handle)
    }
}

fn spawn_evn_sync_watcher<Node>(
    ctx: &BuilderContext<Node>,
    net: NetworkHandle<BscNetworkPrimitives>,
) where
    Node: FullNodeTypes<Types = BscNode>,
{
    let max_lag = std::env::var("BSC_EVN_SYNC_LAG_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(30);
    let provider = ctx.provider().clone();
    let chain_spec = ctx.chain_spec().clone();
    ctx.task_executor().spawn_critical_task("evn-sync-watcher", async move {
        use std::time::{SystemTime, UNIX_EPOCH, Duration};
        use alloy_consensus::BlockHeader;

        loop {
            if crate::node::network::evn::is_evn_synced() { break; }
            if let Some(n) = crate::shared::get_best_canonical_block_number() {
                if let Some(h) = crate::shared::get_canonical_header_by_number(n) {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(u64::MAX);
                    let ts = h.timestamp();
                    if now >= ts && now.saturating_sub(ts) <= max_lag {
                        crate::node::network::evn::set_evn_synced(true);
                        info!(target: "bsc::evn", head=%n, head_ts=%ts, lag = now - ts, "EVN armed: node considered synced");
                        if let Some((to_add, to_remove)) = crate::node::network::evn::take_nodeids_actions_once() {
                            if let Some(cfg) = crate::node::miner::config::get_global_mining_config() {
                                if cfg.is_mining_enabled() {
                                    if let Some(validator) = cfg.validator_address {
                                        let mut waited = 0u64;
                                        while !is_signer_initialized() && waited < 100 {
                                            tokio::time::sleep(Duration::from_millis(100)).await;
                                            waited += 1;
                                        }

                                        if is_signer_initialized() {
                                            // try 10 times to broadcast the NodeIDs, max wait 20 minutes
                                            let mut try_times = 0;
                                            while try_times < 10 {
                                                match register_nodeids_actions(&provider, validator, chain_spec.clone(), net.clone(), to_add.clone(), to_remove.clone()).await {
                                                    Ok(_) => {
                                                        info!(target: "bsc::evn", "NodeIDs broadcast successful, added: {:?}, removed: {:?}", to_add, to_remove);
                                                        break;
                                                    }
                                                    Err(e) => {
                                                        warn!(target: "bsc::evn", "Failed to broadcast NodeIDs, error: {}, added: {:?}, removed: {:?}, try_times: {}", e, to_add, to_remove, try_times);
                                                    }
                                                }
                                                try_times += 1;
                                                tokio::time::sleep(Duration::from_secs(120)).await;
                                            }
                                        } else {
                                            info!(target: "bsc::evn", "Skipping NodeIDs broadcast: miner signer not initialised");
                                        }
                                    } else {
                                        debug!(target: "bsc::evn", "Skipping NodeIDs broadcast: no validator address configured");
                                    }
                                }
                            }
                        } else {
                            debug!(target: "bsc::evn", "No NodeIDs actions to apply");
                        }

                        break;
                    } else {
                        debug!(target: "bsc::evn", head=%n, head_ts=%ts, lag = now.saturating_sub(ts), max_lag=%max_lag, "EVN not armed yet: syncing");
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

async fn register_nodeids_actions<P: StateProviderFactory>(
    provider: &P,
    validator: Address,
    chain_spec: Arc<BscChainSpec>,
    net: NetworkHandle<BscNetworkPrimitives>,
    to_add: Vec<[u8; 32]>,
    to_remove: Vec<[u8; 32]>,
) -> Result<(), eyre::Error> {
    let best_block_number = crate::shared::get_best_canonical_block_number()
        .ok_or(eyre::eyre!("Best block number not found"))?;
    let h = crate::shared::get_canonical_header_by_number(best_block_number)
        .ok_or(eyre::eyre!("Header not found"))?;
    let state = provider.state_by_block_hash(h.hash_slow())?;
    let acc =
        state.basic_account(&validator)?.ok_or(eyre::eyre!("Account not found for validator"))?;
    let mut next_nonce = acc.nonce;
    let chain_id = chain_spec.chain().id();

    let onchain_nodeids_set = evn_peers::canonical_nodeids(
        provider,
        &chain_spec,
        &reth_primitives_traits::SealedHeader::seal_slow(h.clone()),
    )?;
    let to_add: Vec<[u8; 32]> =
        to_add.iter().filter(|id| !onchain_nodeids_set.contains(*id)).copied().collect();
    let to_remove: Vec<[u8; 32]> =
        to_remove.iter().filter(|id| onchain_nodeids_set.contains(*id)).copied().collect();
    debug!(target: "bsc::evn", to_add = ?to_add, to_remove = ?to_remove, onchain_nodeids_set = ?onchain_nodeids_set, "refreshed to_add and to_remove");
    let mut signed_batch: Vec<TransactionSigned> = Vec::new();
    if !to_add.is_empty() {
        let (_to, data) = crate::system_contracts::encode_add_node_ids_call(to_add.clone());
        let mut tx = reth_ethereum_primitives::Transaction::Legacy(alloy_consensus::TxLegacy {
            chain_id: Some(chain_id),
            nonce: next_nonce,
            gas_price: 1000000000,
            gas_limit: u64::MAX / 2,
            value: U256::ZERO,
            input: data,
            to: alloy_primitives::TxKind::Call(crate::system_contracts::STAKE_HUB_CONTRACT),
        });
        // Prepare estimate request: set from and clear gas to avoid allowance(0)
        let mut req = RpcTransactionRequest::from_transaction(tx.clone());
        req.from = Some(validator);
        let gas = crate::shared::ipc_estimate_gas(req, None, None).await?;
        let gas_limit = std::cmp::min(gas, U256::from(u64::MAX / 2)).to::<u64>();
        debug!(target: "bsc::evn", "Estimated gas for transaction, to_add: {:?}, gas: {}, gas_limit: {}", to_add, gas, gas_limit);
        if let reth_ethereum_primitives::Transaction::Legacy(inner) = &mut tx {
            inner.gas_limit = gas_limit;
        }
        let signed = sign_system_transaction(tx)?;
        next_nonce += 1;
        let txhash = signed.tx_hash();
        info!(target: "bsc::evn", to_add = ?to_add, txhash = ?txhash, "Prepared StakeHub.addNodeIDs for broadcast");
        signed_batch.push(signed);
    }

    if !to_remove.is_empty() {
        let (_to, data) = crate::system_contracts::encode_remove_node_ids_call(to_remove.clone());
        let mut tx = reth_ethereum_primitives::Transaction::Legacy(alloy_consensus::TxLegacy {
            chain_id: Some(chain_id),
            nonce: next_nonce,
            gas_price: 1000000000,
            gas_limit: u64::MAX / 2,
            value: U256::ZERO,
            input: data,
            to: alloy_primitives::TxKind::Call(crate::system_contracts::STAKE_HUB_CONTRACT),
        });
        // Prepare estimate request: set from and clear gas to avoid allowance(0)
        let mut req = RpcTransactionRequest::from_transaction(tx.clone());
        req.from = Some(validator);
        let gas = crate::shared::ipc_estimate_gas(req, None, None).await?;
        let gas_limit = std::cmp::min(gas, U256::from(u64::MAX / 2)).to::<u64>();
        debug!(target: "bsc::evn", "Estimated gas for transaction, to_remove: {:?}, gas: {}, gas_limit: {}", to_remove, gas, gas_limit);
        if let reth_ethereum_primitives::Transaction::Legacy(inner) = &mut tx {
            inner.gas_limit = gas_limit;
        }
        let signed = sign_system_transaction(tx)?;
        let txhash = signed.tx_hash();
        info!(target: "bsc::evn", to_remove = ?to_remove, txhash = ?txhash, "Prepared StakeHub.removeNodeIDs for broadcast");
        signed_batch.push(signed);
    }

    if !signed_batch.is_empty() {
        if let Some(txh) = net.transactions_handle().await {
            let count = signed_batch.len();
            txh.broadcast_transactions(signed_batch.clone());
            info!(target: "bsc::evn", n = count, "Broadcasted StakeHub NodeIDs system txs to public network");
        }

        // send the signed transactions to the IPC client (raw)
        for tx in signed_batch {
            let txhash = tx.tx_hash();
            crate::shared::ipc_send_raw_transaction(tx.clone()).await?;
            info!(target: "bsc::evn", txhash = ?txhash, "Sent StakeHub NodeIDs system tx to IPC client");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_discv4::{Discv4Config, NatResolver};
    use reth_eth_wire::{
        capability::SharedCapabilities, protocol::Protocol, Capability, EthVersion,
        HelloMessageWithProtocols,
    };
    use reth_network::{PeersConfig, SessionsConfig};
    use reth_network_peers::NodeRecord;
    use std::{
        net::{IpAddr, Ipv4Addr},
        time::Duration,
    };

    #[test]
    fn negotiates_eth70_with_go_bsc_eth70_peer() {
        let mut hello = HelloMessageWithProtocols::builder(Default::default()).build();
        apply_bsc_eth_protocol_overrides(&mut hello);
        let remote = vec![Capability::eth(EthVersion::Eth70), Capability::eth(EthVersion::Eth68)];
        let shared = SharedCapabilities::try_new(hello.protocols, remote).unwrap();
        assert_eq!(shared.eth_version().unwrap(), EthVersion::Eth70);
    }

    #[test]
    fn advertises_only_supported_eth_versions_and_preserves_other_capabilities() {
        let bsc = Protocol::new(Capability::new_static("bsc", 2), 4);
        let snap = Protocol::new(Capability::new_static("snap", 2), 8);
        let mut hello = HelloMessageWithProtocols::builder(Default::default())
            .protocols([bsc.clone(), snap.clone(), EthVersion::Eth72.into()])
            .build();
        // Applying the policy repeatedly must not duplicate capabilities.
        apply_bsc_eth_protocol_overrides(&mut hello);
        apply_bsc_eth_protocol_overrides(&mut hello);
        assert_eq!(
            hello.protocols,
            [
                bsc,
                snap,
                EthVersion::Eth68.into(),
                EthVersion::Eth70.into(),
                EthVersion::Eth71.into()
            ]
        );
    }

    #[test]
    fn negotiates_highest_supported_eth_version() {
        for (remote_versions, expected) in [
            (vec![EthVersion::Eth68], EthVersion::Eth68),
            (vec![EthVersion::Eth68, EthVersion::Eth69], EthVersion::Eth68),
            (vec![EthVersion::Eth70], EthVersion::Eth70),
            (vec![EthVersion::Eth71], EthVersion::Eth71),
            (EthVersion::ALL_VERSIONS.to_vec(), EthVersion::Eth71),
        ] {
            let mut hello = HelloMessageWithProtocols::builder(Default::default()).build();
            apply_bsc_eth_protocol_overrides(&mut hello);
            let remote = remote_versions.into_iter().map(Capability::eth).collect();
            let shared = SharedCapabilities::try_new(hello.protocols, remote).unwrap();
            assert_eq!(shared.eth_version().unwrap(), expected);
        }
    }

    #[test]
    fn rejects_peers_with_only_unsupported_eth_versions() {
        for version in [EthVersion::Eth66, EthVersion::Eth67, EthVersion::Eth69, EthVersion::Eth72]
        {
            let mut hello = HelloMessageWithProtocols::builder(Default::default()).build();
            apply_bsc_eth_protocol_overrides(&mut hello);
            assert!(SharedCapabilities::try_new(hello.protocols, vec![Capability::eth(version)])
                .is_err());
        }
    }

    #[test]
    fn bsc_discv4_overrides_preserve_external_ip_resolver() {
        let external_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10));
        let mut discv4 = Discv4Config::builder();
        discv4.external_ip_resolver(Some(NatResolver::ExternalIp(external_ip)));

        let mut discv4 = Some(discv4.build());

        apply_bsc_discv4_overrides(&mut discv4, None::<Vec<NodeRecord>>);

        let discv4 = discv4.expect("discv4 config should remain enabled");
        assert_eq!(discv4.external_ip_resolver, Some(NatResolver::ExternalIp(external_ip)));
        assert_eq!(discv4.lookup_interval, Duration::from_millis(500));
    }

    #[test]
    fn peer_stability_overrides_raise_outbound_by_default() {
        let mut peers = PeersConfig::default();
        let mut sessions = SessionsConfig::default();

        apply_bsc_peer_stability_overrides(&mut peers, &mut sessions, None);

        assert_eq!(peers.connection_info.max_outbound, 256);
        assert_eq!(peers.connection_info.max_concurrent_outbound_dials, 64);
    }

    #[test]
    fn peer_stability_overrides_respect_user_max_outbound() {
        // Mirror the CLI flow: the user's --max-outbound-peers is already applied
        // to the config before the BSC overrides run.
        let mut peers = PeersConfig::default().with_max_outbound(50);
        let mut sessions = SessionsConfig::default();

        apply_bsc_peer_stability_overrides(&mut peers, &mut sessions, Some(50));

        assert_eq!(peers.connection_info.max_outbound, 50);
        assert_eq!(peers.connection_info.max_concurrent_outbound_dials, 64);
    }

    #[test]
    fn eth_frame_limit_uses_the_parsed_network_default_and_respects_overrides() {
        use clap::Parser;
        use reth_eth_wire_types::message::MAX_MESSAGE_SIZE;

        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            network: reth::args::NetworkArgs,
        }

        for (input, expected) in [
            (vec!["reth"], MAX_MESSAGE_SIZE + 1),
            (vec!["reth", "--eth-max-message-size", "10485760"], MAX_MESSAGE_SIZE),
            (vec!["reth", "--eth-max-message-size", "12345678"], 12_345_678),
        ] {
            let raw = Cli::try_parse_from(input).unwrap().network.eth_max_message_size;
            assert_eq!(eth_frame_limit(raw), expected);
        }
    }

    #[test]
    fn bal_placeholder_does_not_satisfy_missing_blob_sidecars() {
        use reth_chainspec::ChainSpecBuilder;

        let spec = BscChainSpec::from(ChainSpecBuilder::mainnet().cancun_activated().build());
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let mut block = data_availability::tests::blob_block(now);
        let raw = alloy_primitives::Bytes::from_static(&[0xc0]);
        let header = &mut block.header;
        header.base_fee_per_gas = Some(0);
        header.withdrawals_root = Some(Default::default());
        header.blob_gas_used = Some(2 * alloy_eips::eip4844::DATA_GAS_PER_BLOB);
        header.excess_blob_gas = Some(0);
        header.parent_beacon_block_root = Some(Default::default());
        header.requests_hash = Some(Default::default());
        header.block_access_list_hash = Some(alloy_primitives::keccak256(&raw));
        // The commitment changes the block hash used to associate sidecars.
        let hash = header.hash_slow();
        for sc in block.body.sidecars.as_mut().unwrap() {
            sc.block_hash = hash;
        }
        data_availability::validate_data_availability(&mut block, &spec).unwrap();

        // The empty placeholder keeps the BAL in field four of the packet.
        block.body.sidecars = None;
        let missing = data_availability::validate_data_availability(&mut block, &spec)
            .unwrap_err()
            .to_string();
        let msg = BscNewBlock(NewBlock { block, td: Default::default() }, Some(raw));
        let mut decoded = alloy_rlp::decode_exact::<BscNewBlock>(alloy_rlp::encode(&msg)).unwrap();
        assert!(decoded.0.block.body.sidecars.as_ref().unwrap().is_empty());
        assert_eq!(decoded.1, msg.1);
        let empty = data_availability::validate_data_availability(&mut decoded.0.block, &spec)
            .unwrap_err()
            .to_string();
        assert!(missing.contains("blob sidecar count mismatch"));
        assert_eq!(missing, empty);
    }

    #[test]
    fn bal_new_block_wire_roundtrip_and_legacy_absence() {
        let legacy =
            BscNewBlock(NewBlock { block: BscBlock::default(), td: Default::default() }, None);
        let raw = alloy_rlp::encode(&legacy);
        assert_eq!(alloy_rlp::decode_exact::<BscNewBlock>(&raw).unwrap(), legacy);
        let mut attached = legacy;
        attached.0.block.body.sidecars = Some(Vec::new());
        attached.1 = Some(alloy_primitives::Bytes::from_static(&[0xc0]));
        let raw = alloy_rlp::encode(&attached);
        assert_eq!(raw.len(), attached.length());
        assert_eq!(alloy_rlp::decode_exact::<BscNewBlock>(&raw).unwrap(), attached);
        let mut trailing = raw;
        trailing.push(0x80);
        assert!(alloy_rlp::decode_exact::<BscNewBlock>(&trailing).is_err());
    }
}
