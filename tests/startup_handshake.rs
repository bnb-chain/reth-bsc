use alloy_consensus::Header;
use alloy_primitives::U256;
use reth_bsc::{
    chainspec::{bsc::bsc_mainnet, bsc_rialto::bsc_qanet, BscChainSpec},
    node::{network::BscNetworkBuilder, BscNode},
};
use reth_chainspec::Hardforks;
use reth_ethereum_forks::Head;
use reth_node_builder::{common::WithConfigs, BuilderContext, FullNodeTypesAdapter, NodeConfig};
use reth_primitives_traits::SealedHeader;
use reth_provider::{
    providers::BlockchainProvider,
    test_utils::{create_test_provider_factory_with_node_types, insert_headers},
};
use reth_tasks::Runtime;
use std::sync::Arc;
use tokio::sync::{oneshot, Mutex};

#[tokio::test]
async fn startup_status_advertises_the_canonical_head_and_its_td() {
    let chain = Arc::new(BscChainSpec::from(bsc_mainnet()));
    let factory = create_test_provider_factory_with_node_types::<BscNode>(chain.clone());
    let genesis = chain.inner.genesis_header.clone();
    let tip = SealedHeader::seal_slow(Header {
        number: 1,
        parent_hash: genesis.hash(),
        difficulty: U256::from(2),
        ..Default::default()
    });
    let td = genesis.difficulty + tip.difficulty;
    insert_headers(&factory, &[genesis.clone(), tip.clone()]);

    let mut config = NodeConfig::new(chain.clone());
    config.datadir.datadir = factory.db_ref().path().to_path_buf().into();
    let provider = BlockchainProvider::with_latest(factory, tip.clone()).unwrap();
    let startup_head = Head {
        number: tip.number,
        hash: tip.hash(),
        timestamp: tip.timestamp,
        ..Default::default()
    };
    let ctx = BuilderContext::<FullNodeTypesAdapter<BscNode, _, _>>::new(
        startup_head,
        provider,
        Runtime::test(),
        WithConfigs { config, toml_config: Default::default() },
    );
    let (_engine_tx, engine_rx) = oneshot::channel();
    let network =
        BscNetworkBuilder::new(Arc::new(Mutex::new(Some(engine_rx)))).network_config(&ctx).unwrap();

    let expected_fork_id = chain.fork_filter(startup_head).current();
    assert_eq!(network.status.blockhash, tip.hash());
    assert_eq!(network.status.total_difficulty, Some(td));
    assert_eq!(network.status.genesis, genesis.hash());
    assert_eq!(network.status.forkid, expected_fork_id);
    assert_eq!(network.fork_filter.current(), expected_fork_id);
}

#[tokio::test]
async fn startup_status_and_fork_filter_use_canonical_head_after_latest_fork() {
    let chain = Arc::new(BscChainSpec::from(bsc_qanet()));
    let factory = create_test_provider_factory_with_node_types::<BscNode>(chain.clone());
    let genesis = chain.inner.genesis_header.clone();

    // Advance past all block-based forks (HertzFix at block 8) and timestamp-based forks
    // (Jenner at 1791176400 on qanet).
    let mut headers = vec![genesis];
    for number in 1..=9 {
        let parent_hash = headers.last().unwrap().hash();
        let timestamp = if number == 9 { 1_791_176_400 } else { 1_754_967_081 + number };
        headers.push(SealedHeader::seal_slow(Header {
            number,
            parent_hash,
            difficulty: U256::from(2),
            timestamp,
            ..Default::default()
        }));
    }
    let tip = headers.last().unwrap().clone();
    insert_headers(&factory, &headers);

    let mut config = NodeConfig::new(chain.clone());
    config.datadir.datadir = factory.db_ref().path().to_path_buf().into();
    let provider = BlockchainProvider::with_latest(factory, tip.clone()).unwrap();
    let startup_head = Head {
        number: tip.number,
        hash: tip.hash(),
        timestamp: tip.timestamp,
        ..Default::default()
    };
    let ctx = BuilderContext::<FullNodeTypesAdapter<BscNode, _, _>>::new(
        startup_head,
        provider,
        Runtime::test(),
        WithConfigs { config, toml_config: Default::default() },
    );
    let (_engine_tx, engine_rx) = oneshot::channel();
    let network =
        BscNetworkBuilder::new(Arc::new(Mutex::new(Some(engine_rx)))).network_config(&ctx).unwrap();

    let latest_fork_id = chain.latest_fork_id();
    assert_eq!(latest_fork_id.next, 0);
    assert_ne!(latest_fork_id, chain.fork_id(&chain.head()));
    assert_eq!(network.status.forkid, latest_fork_id);
    assert_eq!(network.fork_filter.current(), latest_fork_id);
    assert!(network.fork_filter.validate(latest_fork_id).is_ok());
}
