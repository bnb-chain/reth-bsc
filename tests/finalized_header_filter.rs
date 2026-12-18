//! BSC RPC wiring for poll-based finalized header notifications.

use alloy_consensus::Header;
use alloy_primitives::B256;
use alloy_rpc_types_eth::FilterId;
use reth_bsc::{
    chainspec::{bsc::bsc_mainnet, BscChainSpec},
    node::{evm::config::BscEvmConfig, primitives::BscPrimitives},
};
use reth_network_api::noop::NoopNetwork;
use reth_provider::test_utils::MockEthProvider;
use reth_rpc::EthFilter;
use reth_rpc_eth_api::EthFilterApiServer;
use reth_tasks::Runtime;
use reth_transaction_pool::test_utils::testing_pool;
use std::sync::Arc;

#[tokio::test]
async fn finalized_header_filter_is_available_for_bsc() {
    let spec = Arc::new(BscChainSpec::from(bsc_mainnet()));
    let provider = MockEthProvider::<BscPrimitives, _>::new().with_chain_spec((*spec).clone());
    let initial =
        reth::primitives::SealedHeader::seal_slow(Header { number: 10, ..Default::default() });
    provider.chain_info_tracker.set_finalized(initial);
    let api = reth::rpc::eth::core::EthApi::builder(
        provider.clone(),
        testing_pool(),
        NoopNetwork::default(),
        BscEvmConfig::new(spec),
    )
    .build();
    // The node's RPC builder merges this same filter module into the eth namespace.
    let module = EthFilter::new(api, Default::default(), Runtime::test()).into_rpc();
    let request = async |name: &str, params: serde_json::Value| {
        let req = serde_json::json!({"id":1,"jsonrpc":"2.0","method":name,"params":params});
        let (raw, _) = module.raw_json_request(&req.to_string(), 1).await.unwrap();
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()
    };
    let id: FilterId = serde_json::from_value(
        request("eth_newFinalizedHeaderFilter", serde_json::json!([])).await["result"].clone(),
    )
    .unwrap();
    let empty: Vec<B256> = serde_json::from_value(
        request("eth_getFilterChanges", serde_json::json!([id.clone()])).await["result"].clone(),
    )
    .unwrap();
    assert!(empty.is_empty());

    let first =
        reth::primitives::SealedHeader::seal_slow(Header { number: 11, ..Default::default() });
    let second =
        reth::primitives::SealedHeader::seal_slow(Header { number: 15, ..Default::default() });
    provider.chain_info_tracker.set_finalized(first.clone());
    provider.chain_info_tracker.set_finalized(first.clone());
    provider.chain_info_tracker.set_finalized(second.clone());
    let hashes: Vec<B256> = serde_json::from_value(
        request("eth_getFilterChanges", serde_json::json!([id.clone()])).await["result"].clone(),
    )
    .unwrap();
    assert_eq!(hashes, vec![first.hash(), second.hash()]);
    let empty: Vec<B256> = serde_json::from_value(
        request("eth_getFilterChanges", serde_json::json!([id.clone()])).await["result"].clone(),
    )
    .unwrap();
    assert!(empty.is_empty());
    let removed: bool = serde_json::from_value(
        request("eth_uninstallFilter", serde_json::json!([id.clone()])).await["result"].clone(),
    )
    .unwrap();
    assert!(removed);
    assert!(request("eth_getFilterChanges", serde_json::json!([id])).await.get("error").is_some());
}
