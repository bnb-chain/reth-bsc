use super::*;
use crate::{
    chainspec::{bsc::bsc_mainnet, BscChainSpec},
    hardforks::bsc::BscHardfork,
    node::{
        evm::config::BscEvmConfig,
        primitives::{BscBlock, BscBlockBody, BscPrimitives},
    },
};
use alloy_consensus::{SignableTransaction, TxLegacy};
use alloy_primitives::{Address, Signature, B256, U256};
use reth::{
    builder::rpc::NoopEngineApi,
    rpc::{api::EngineEthApiServer, builder::auth::AuthRpcModule},
};
use reth_chainspec::ForkCondition;
use reth_ethereum_primitives::TransactionSigned;
use reth_network_api::noop::NoopNetwork;
use reth_primitives_traits::SealedHeader;
use reth_provider::test_utils::MockEthProvider;
use reth_rpc_convert::RpcConvert;
use reth_rpc_eth_api::{EthApiServer, EthApiTypes};

use reth_transaction_pool::test_utils::testing_pool;
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};

#[tokio::test]
async fn public_and_authenticated_block_queries_include_milliseconds_across_jenner() {
    const JENNER: u64 = 1_800_000_000;
    let mut chain = bsc_mainnet();
    chain.hardforks.insert(BscHardfork::Jenner, ForkCondition::Timestamp(JENNER));
    let spec = Arc::new(BscChainSpec::from(chain));
    let provider = MockEthProvider::<BscPrimitives, _>::new().with_chain_spec((*spec).clone());
    let mut blocks = Vec::new();
    for (offset, (timestamp, remainder)) in
        [(JENNER - 1, 0), (JENNER, 750), (JENNER + 1, 999)].into_iter().enumerate()
    {
        let tx: TransactionSigned = TxLegacy {
            chain_id: Some(56),
            nonce: offset as u64,
            gas_limit: 21_000,
            to: Address::repeat_byte(0x11).into(),
            ..Default::default()
        }
        .into_signed(Signature::new(U256::from(1), U256::from(1), false))
        .into();
        let block = BscBlock {
            header: alloy_consensus::Header {
                number: 40_000_000 + offset as u64,
                timestamp,
                mix_hash: B256::from(U256::from(remainder)),
                difficulty: U256::from(2),
                gas_limit: 140_000_000,
                base_fee_per_gas: Some(0),
                ..Default::default()
            },
            body: BscBlockBody {
                inner: alloy_consensus::BlockBody {
                    transactions: vec![tx.clone()],
                    ommers: vec![alloy_consensus::Header {
                        timestamp: JENNER,
                        mix_hash: B256::from(U256::from(750)),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        let hash = block.header.hash_slow();
        provider.add_block(hash, block.clone());
        blocks.push((hash, block, tx));
    }
    let evm = BscEvmConfig::new(spec);
    let api = reth::rpc::eth::core::EthApi::builder(
        provider,
        testing_pool(),
        NoopNetwork::default(),
        evm.clone(),
    )
    .map_converter(|r| r.with_tx_env_converter(crate::rpc::transaction::BscTxEnvConverter(evm)))
    .build();
    // newHeads uses this converter directly, without the explicit-query wrapper.
    let notification = api
        .converter()
        .convert_header(SealedHeader::new_unhashed(blocks[1].1.header.clone()), Some(1234), None)
        .unwrap();
    assert!(serde_json::to_value(notification).unwrap().get("milliTimestamp").is_none());
    // EngineEthApi registers its own block handlers, outside the public transport modules.
    let filter =
        reth_rpc::EthFilter::new(api.clone(), Default::default(), reth_tasks::Runtime::test());
    let mut auth = AuthRpcModule::new(NoopEngineApi::default());
    auth.merge_auth_methods(reth_rpc::EngineEthApi::new(api.clone(), filter).into_rpc()).unwrap();
    let original_methods = auth.module_mut().method_names().collect::<BTreeSet<_>>();
    let chain_id_request = r#"{"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":[]}"#;
    let (original_chain_id, _) =
        auth.module_mut().raw_json_request(chain_id_request, 1).await.unwrap();
    let original_chain_id: Value = serde_json::from_str(original_chain_id.get()).unwrap();
    assert!(original_chain_id.get("error").is_none());
    auth.replace_auth_methods(BscBlockApiImpl(api.clone()).into_auth_rpc()).unwrap();
    assert_eq!(auth.module_mut().method_names().collect::<BTreeSet<_>>(), original_methods);
    assert!(!original_methods.contains("eth_getHeaderByNumber"));
    assert!(!original_methods.contains("eth_getFinalizedBlock"));
    let (response, _) = auth
        .module_mut()
        .raw_json_request(r#"{"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":[]}"#, 1)
        .await
        .unwrap();
    let response: Value = serde_json::from_str(response.get()).unwrap();
    assert_eq!(response, original_chain_id);

    let mut module = api.clone().into_rpc();
    for method in METHODS {
        module.remove_method(method);
    }
    module.merge(BscBlockApiImpl(api).into_rpc()).unwrap();
    let api = module;

    for (offset, (hash, block, tx)) in blocks.into_iter().enumerate() {
        let header = block.header;
        let number = format!("0x{:x}", header.number);
        let milliseconds = [1_799_999_999_000u64, 1_800_000_000_750, 1_800_000_001_999][offset];
        for (method, params) in [
            ("eth_getUncleByBlockHashAndIndex", json!([hash, "0x0"])),
            ("eth_getUncleByBlockNumberAndIndex", json!([number, "0x0"])),
        ] {
            let request = json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params});
            let (response, _) = api.raw_json_request(&request.to_string(), 1).await.unwrap();
            let response: Value = serde_json::from_str(response.get()).unwrap();
            assert!(response.get("error").is_none(), "{response}");
            let result = response["result"].as_object().expect("uncle header");
            assert!(!result.contains_key("milliTimestamp"));
        }
        for (method, params, full) in [
            ("eth_getBlockByNumber", json!([number, false]), Some(false)),
            ("eth_getBlockByNumber", json!([number, true]), Some(true)),
            ("eth_getBlockByHash", json!([hash, false]), Some(false)),
            ("eth_getBlockByHash", json!([hash, true]), Some(true)),
            ("eth_getHeaderByNumber", json!([number]), None),
            ("eth_getHeaderByHash", json!([hash]), None),
        ] {
            let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
            let (response, _) = api.raw_json_request(&request.to_string(), 1).await.unwrap();
            let response: Value = serde_json::from_str(response.get()).unwrap();
            assert!(response.get("error").is_none(), "{request}: {response}");
            if full.is_some() {
                let (auth_response, _) =
                    auth.module_mut().raw_json_request(&request.to_string(), 1).await.unwrap();
                let auth_response: Value = serde_json::from_str(auth_response.get()).unwrap();
                assert_eq!(auth_response, response, "authenticated {request}");
            }
            let result = &response["result"];
            assert!(result.is_object(), "{request}: {response}");
            assert_eq!(result["milliTimestamp"], json!(format!("0x{milliseconds:x}")), "{request}");
            assert_eq!(result["timestamp"], json!(format!("0x{:x}", header.timestamp)));
            assert_eq!(result["mixHash"], json!(header.mix_hash));
            assert_eq!(result["number"], json!(number));
            assert_eq!(result["hash"], json!(hash));
            match full {
                Some(true) => assert_eq!(result["transactions"][0]["hash"], json!(tx.tx_hash())),
                Some(false) => assert_eq!(result["transactions"], json!([tx.tx_hash()])),
                None => assert!(result.get("transactions").is_none()),
            }
        }
    }

    let request =
        r#"{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["0xfffffff",false]}"#;
    let (response, _) = api.raw_json_request(request, 1).await.unwrap();
    let response: Value = serde_json::from_str(response.get()).unwrap();
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(response["result"], Value::Null);
    let (auth_response, _) = auth.module_mut().raw_json_request(request, 1).await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(auth_response.get()).unwrap(), response);
}

#[test]
fn explicit_queries_add_milliseconds_without_changing_header_metadata() {
    for (seconds, remainder, expected) in [
        (0, 0, 0u64),
        (1_800_000_000, 999, 1_800_000_000_999),
        (u64::MAX, 123, 18_446_744_073_709_550_739),
    ] {
        for td in [None, Some(U256::from(456))] {
            let header = Header {
                inner: alloy_consensus::Header {
                    timestamp: seconds,
                    mix_hash: B256::from(U256::from(remainder)),
                    ..Default::default()
                },
                hash: B256::repeat_byte(0x42),
                total_difficulty: td,
                size: Some(U256::from(1234)),
            };
            let mut expected_json = serde_json::to_value(&header).unwrap();
            // The standard header is also used by newHeads and ommer responses.
            assert!(expected_json.get("milliTimestamp").is_none());
            expected_json["milliTimestamp"] = json!(format!("0x{expected:x}"));
            assert_eq!(
                serde_json::to_value(with_milliseconds(header.clone(), &header)).unwrap(),
                expected_json
            );
        }
    }
}

#[tokio::test]
async fn block_queries_exclude_sidecars_from_size() {
    use crate::node::network::data_availability::tests::blob_block;

    let spec = Arc::new(BscChainSpec::from(bsc_mainnet()));
    let provider = MockEthProvider::<BscPrimitives, _>::new().with_chain_spec((*spec).clone());
    let template = blob_block(100);
    let mut cases = Vec::new();
    for (index, count) in [Some(2), Some(1), Some(0), None].into_iter().enumerate() {
        let mut block = template.clone();
        let number = block.header.number + index as u64;
        block.header.number = number;
        let hash = block.header.hash_slow();
        block.body.inner.withdrawals = Some(Default::default());
        // The fixture starts with one legacy transaction followed by two blob transactions.
        block.body.inner.transactions.truncate(1 + count.unwrap_or_default());
        let mut sidecars = block.body.sidecars.take().unwrap();
        let expected = U256::from(alloy_rlp::encode(&block).len());
        if let Some(count) = count {
            sidecars.truncate(count);
            for sidecar in &mut sidecars {
                sidecar.block_number = number;
                sidecar.block_hash = hash;
            }
            block.body.sidecars = Some(sidecars);
        }
        provider.add_block(hash, block);
        cases.push((number, hash, expected));
    }

    let evm = BscEvmConfig::new(spec);
    let api = reth::rpc::eth::core::EthApi::builder(
        provider,
        testing_pool(),
        NoopNetwork::default(),
        evm.clone(),
    )
    .map_converter(|r| r.with_tx_env_converter(crate::rpc::transaction::BscTxEnvConverter(evm)))
    .build();
    let api = BscBlockApiImpl(api);
    for (number, hash, expected) in cases {
        for full in [false, true] {
            let by_number = api.block_by_number(number.into(), full).await.unwrap().unwrap();
            let by_hash = api.block_by_hash(hash, full).await.unwrap().unwrap();
            assert_eq!(by_number.header.size, Some(expected), "number={number}, full={full}");
            assert_eq!(by_hash.header.size, Some(expected), "hash={hash}, full={full}");
        }
    }
}
