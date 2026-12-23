use crate::{
    chainspec::BscChainSpec,
    node::{
        engine_api::{
            builder::BscEngineApiBuilder,
            payload::BscPayloadTypes,
            validator::{BscEngineValidatorBuilder, BscPayloadValidatorBuilder},
        },
        pool::BscPoolBuilder,
        primitives::BscPrimitives,
        storage::BscStorage,
    },
    BscBlock, BscBlockBody,
};
use consensus::BscConsensusBuilder;
use engine::BscPayloadServiceBuilder;
use evm::BscExecutorBuilder;
use network::{block_import::config::BlockSyncConfig, BscNetworkBuilder};
use reth::{
    api::{FullNodeComponents, FullNodeTypes, NodeTypes, PrimitivesTy},
    builder::{
        components::ComponentsBuilder,
        rpc::{EthApiBuilder, EthApiCtx, RpcAddOns},
        DebugNode, Node, NodeAdapter,
    },
    rpc::{eth::core::EthApi, server_types::eth::EthApiError},
};
use reth_chainspec::{EthereumHardforks, Hardforks};
use reth_engine_local::LocalPayloadAttributesBuilder;
use reth_engine_primitives::ConsensusEngineHandle;
use reth_rpc_eth_api::RpcConvert;

use reth_ethereum_primitives::BlockBody;
use reth_payload_primitives::{PayloadAttributesBuilder, PayloadTypes};
use reth_stages_types::StageId;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::sync::{oneshot, Mutex};

pub mod consensus;
pub mod engine;
pub mod engine_api;
pub mod evm;
pub mod miner;
pub mod network;
pub mod pool;
pub mod primitives;
mod reorg_metrics;
pub mod startup_recovery;
pub mod startup_sync;
pub mod storage;
pub mod vote_journal;
pub mod vote_producer;

/// Bsc addons configuring RPC types
pub type BscNodeAddOns<N> = RpcAddOns<
    N,
    BscEthApiBuilder,
    BscPayloadValidatorBuilder,
    BscEngineApiBuilder,
    BscEngineValidatorBuilder,
>;

#[derive(Debug, Default)]
pub struct BscEthApiBuilder;

/// BSC RPC conversion uses the overridden fork environment for transaction defaults.
pub type BscRpcConverterFor<N> = reth_rpc_convert::RpcConverter<
    alloy_network::Ethereum,
    evm::config::BscEvmConfig,
    reth_rpc_eth_types::receipt::EthReceiptConverter<
        <<N as FullNodeTypes>::Provider as reth_provider::ChainSpecProvider>::ChainSpec,
    >,
    (),
    (),
    (),
    (),
    crate::rpc::transaction::BscTxEnvConverter,
>;

impl<N> EthApiBuilder<N> for BscEthApiBuilder
where
    N: FullNodeComponents<
        Types: NodeTypes<ChainSpec: Hardforks + EthereumHardforks>,
        Evm = evm::config::BscEvmConfig,
    >,
    BscRpcConverterFor<N>:
        RpcConvert<Primitives = PrimitivesTy<N::Types>, Error = EthApiError, Evm = N::Evm>,
{
    type EthApi = EthApi<N, BscRpcConverterFor<N>>;

    async fn build_eth_api(self, ctx: EthApiCtx<'_, N>) -> eyre::Result<Self::EthApi> {
        let tx_env_converter =
            crate::rpc::transaction::BscTxEnvConverter(ctx.components.evm_config().clone());
        // Feed the live parlia validator count into the eth API so `eth_getFinalizedBlock` /
        // `eth_getFinalizedHeader` can derive the probabilistic finalized height.
        let eth_api = ctx
            .eth_api_builder()
            .with_current_validators_len(|| {
                let best_block = crate::shared::get_best_canonical_block_number()?;
                let header =
                    crate::shared::get_canonical_header_by_number_from_provider(best_block)?;
                let snapshot_provider = crate::shared::get_snapshot_provider()?;
                Some(snapshot_provider.snapshot_by_hash(&header.hash_slow())?.validators.len())
            })
            .map_converter(|r| r.with_network().with_tx_env_converter(tx_env_converter))
            .build();

        Ok(eth_api)
    }
}

// Node::disabled_stages is a static hook called during launch.
static FASTNODE: AtomicBool = AtomicBool::new(false);

/// Type configuration for a regular BSC node.
#[derive(Debug, Clone)]
pub struct BscNode {
    block_sync: Arc<BlockSyncConfig>,
    engine_handle_rx: Arc<Mutex<Option<oneshot::Receiver<ConsensusEngineHandle<BscPayloadTypes>>>>>,
    disable_proactive_tx_broadcast: bool,
    early_relay: Option<network::EarlyRelayConfig>,
    full_tx_peers: Arc<alloy_primitives::map::B256Set>,
}

impl BscNode {
    pub fn new() -> (Self, oneshot::Sender<ConsensusEngineHandle<BscPayloadTypes>>) {
        let (tx, rx) = oneshot::channel();
        (
            Self {
                block_sync: Arc::new(BlockSyncConfig::default()),
                engine_handle_rx: Arc::new(Mutex::new(Some(rx))),
                disable_proactive_tx_broadcast: false,
                early_relay: None,
                full_tx_peers: Default::default(),
            },
            tx,
        )
    }
}

impl Default for BscNode {
    fn default() -> Self {
        let (node, _tx) = Self::new();
        node
    }
}

impl BscNode {
    /// Select the FastNode pipeline before launching the node.
    pub fn enable_fastnode() {
        FASTNODE.store(true, Ordering::Relaxed);
    }

    /// Configure block retrieval and share its recovery gate with startup catch-up.
    pub fn with_block_sync(mut self, config: Arc<BlockSyncConfig>) -> Self {
        self.block_sync = config;
        self
    }

    /// Configure outbound-only transaction broadcast suppression before building the node.
    /// Defaults to false and does not restrict receiving or serving transaction requests.
    pub fn with_disable_proactive_tx_broadcast(mut self, disabled: bool) -> Self {
        self.disable_proactive_tx_broadcast = disabled;
        self
    }

    /// Configure the optional, transport-only Sentry path.
    pub fn with_early_relay(mut self, config: Option<network::EarlyRelayConfig>) -> Self {
        self.early_relay = config;
        self
    }

    /// Add static recipients to ordinary full transaction fanout without granting trust.
    pub fn with_full_tx_peers(mut self, peers: Arc<alloy_primitives::map::B256Set>) -> Self {
        self.full_tx_peers = peers;
        self
    }

    /// Returns a [`ComponentsBuilder`] configured for a regular BSC node.
    pub fn components<Node>(
        &self,
    ) -> ComponentsBuilder<
        Node,
        BscPoolBuilder,
        BscPayloadServiceBuilder,
        BscNetworkBuilder,
        BscExecutorBuilder,
        BscConsensusBuilder,
    >
    where
        Node: FullNodeTypes<Types = Self>,
    {
        ComponentsBuilder::default()
            .node_types::<Node>()
            .pool(BscPoolBuilder::default())
            .executor(BscExecutorBuilder::default())
            .payload(BscPayloadServiceBuilder::default())
            .network(
                BscNetworkBuilder::new(self.engine_handle_rx.clone())
                    .with_sync_config(self.block_sync.clone())
                    .with_early_relay(self.early_relay.clone())
                    .with_full_tx_peers(self.full_tx_peers.clone())
                    .with_disable_proactive_tx_broadcast(self.disable_proactive_tx_broadcast),
            )
            .consensus(BscConsensusBuilder::default())
    }
}

impl NodeTypes for BscNode {
    type Primitives = BscPrimitives;
    type ChainSpec = BscChainSpec;
    type Storage = BscStorage;
    type Payload = BscPayloadTypes;
}

// Provide FullNodeTypes for BscNode so EngineApiTx<BscNode> can be used.
impl reth::api::FullNodeTypes for BscNode {
    type Types = Self;
    type DB = std::sync::Arc<reth_db::DatabaseEnv>;
    type Provider = reth_provider::providers::BlockchainProvider<
        reth::api::NodeTypesWithDBAdapter<Self, Self::DB>,
    >;
}

impl<N> Node<N> for BscNode
where
    N: FullNodeTypes<Types = Self>,
{
    type ComponentsBuilder = ComponentsBuilder<
        N,
        BscPoolBuilder,
        BscPayloadServiceBuilder,
        BscNetworkBuilder,
        BscExecutorBuilder,
        BscConsensusBuilder,
    >;

    type AddOns = BscNodeAddOns<NodeAdapter<N>>;

    fn components_builder(&self) -> Self::ComponentsBuilder {
        self.components()
    }

    fn add_ons(&self) -> Self::AddOns {
        BscNodeAddOns::default()
    }

    fn disabled_stages() -> &'static [StageId] {
        if FASTNODE.load(Ordering::Relaxed) {
            &[
                StageId::MerkleUnwind,
                StageId::AccountHashing,
                StageId::StorageHashing,
                StageId::MerkleExecute,
            ]
        } else {
            &[]
        }
    }
}

impl<N> DebugNode<N> for BscNode
where
    N: FullNodeComponents<Types = Self>,
{
    type RpcBlock = alloy_rpc_types::Block;

    fn rpc_to_primitive_block(rpc_block: Self::RpcBlock) -> BscBlock {
        let alloy_rpc_types::Block { header, transactions, withdrawals, .. } = rpc_block;
        BscBlock {
            header: header.inner,
            body: BscBlockBody {
                inner: BlockBody {
                    transactions: transactions
                        .into_transactions()
                        .map(|tx| tx.inner.into_inner().into())
                        .collect(),
                    ommers: Default::default(),
                    withdrawals,
                },
                sidecars: None,
            },
        }
    }

    fn local_payload_attributes_builder(
        chain_spec: &Self::ChainSpec,
    ) -> impl PayloadAttributesBuilder<<Self::Payload as PayloadTypes>::PayloadAttributes> {
        LocalPayloadAttributesBuilder::new(Arc::new(chain_spec.clone()))
    }
}
