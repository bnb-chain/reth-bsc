use super::*;
use crate::{
    chainspec::{bsc::bsc_mainnet, BscChainSpec},
    evm::precompiles::cas20::{
        ACTIVATION_REGISTRY_ADDRESS, FACTORY_ADDRESS, MARKER_CODE, POLICY_REGISTRY_ADDRESS,
    },
    hardforks::bsc::BscHardfork,
    node::{
        evm::config::BscEvmConfig,
        primitives::{BscBlock, BscBlockBody, BscPrimitives},
    },
    rpc::access_list::{BscAccessListApiImpl, BscAccessListApiServer},
};
use alloy_primitives::{address, hex, keccak256, map::HashSet, Address, B256};
use alloy_rpc_types::trace::parity::TraceType;
use alloy_rpc_types_eth::{simulate::SimBlock, state::AccountOverride};
use reth_chainspec::{EthChainSpec, ForkCondition};
use reth_network_api::noop::NoopNetwork;
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_rpc_eth_api::EthApiServer;
use reth_transaction_pool::test_utils::testing_pool;
use std::sync::Arc;

const TOKEN: Address = address!("ca52000000000000000000000000000000000001");
const RESERVED: Address = address!("ca52000000000000000000000000000000000002");
const STABLE: Address = address!("ca52000000000000000001000000000000000001");
const PROXY: Address = Address::repeat_byte(0x11);
const RETURNS_42: &[u8] = &hex!("602a60005260206000f3");
const TARGETS: [Address; 6] = [
    TOKEN,
    RESERVED,
    STABLE,
    FACTORY_ADDRESS,
    ACTIVATION_REGISTRY_ADDRESS,
    POLICY_REGISTRY_ADDRESS,
];
const NOW: u64 = 1_800_000_000;

fn forks_at(forks: &[BscHardfork], time: u64) -> reth_chainspec::ChainSpec {
    let mut chain = bsc_mainnet();
    for fork in forks {
        chain.hardforks.insert(*fork, ForkCondition::Timestamp(time));
    }
    chain
}

macro_rules! rpc {
    (chain $chain:expr) => {
        rpc!(chain $chain, remainder 0u64)
    };
    (chain $chain:expr, remainder $remainder:expr) => {
        rpc!(chain $chain, header alloy_consensus::Header {
            number: 40_000_000,
            timestamp: NOW,
            mix_hash: B256::from(U256::from($remainder)),
            gas_limit: 140_000_000,
            base_fee_per_gas: Some(0),
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            ..Default::default()
        })
    };
    (chain $chain:expr, header $header:expr) => {{
        let spec = Arc::new(BscChainSpec::from($chain));
        let provider = MockEthProvider::<BscPrimitives, _>::new().with_chain_spec((*spec).clone());
        provider.enable_database_provider();
        let header = $header;
        let hash = header.hash_slow();
        crate::node::evm::util::insert_header_to_cache(header.clone());
        provider.add_header(hash, header.clone());
        provider.add_block(hash, BscBlock { header, body: BscBlockBody::default() });
        for target in TARGETS.into_iter().filter(|target| *target != RESERVED) {
            provider.add_account(
                target,
                ExtendedAccount::new(0, U256::ZERO).with_bytecode(Bytes::from_static(&MARKER_CODE)),
            );
        }
        let evm_config = BscEvmConfig::new(spec);
        (
            BscCodeOverridesApiImpl(
                reth::rpc::eth::core::EthApi::builder(
                    provider,
                    testing_pool(),
                    NoopNetwork::default(),
                    evm_config.clone(),
                )
                .map_converter(|r| {
                    r.with_tx_env_converter(crate::rpc::transaction::BscTxEnvConverter(
                        evm_config,
                    ))
                })
                .build(),
            ),
            hash,
        )
    }};
    ($jenner:expr) => {
        rpc!(chain forks_at(&[BscHardfork::Jenner], $jenner))
    };
}

fn request(target: Address, input: &[u8]) -> TransactionRequest {
    TransactionRequest {
        to: Some(target.into()),
        gas: Some(100_000),
        input: Bytes::copy_from_slice(input).into(),
        ..Default::default()
    }
}
fn overrides(target: Address, code: &[u8]) -> StateOverride {
    [(target, AccountOverride { code: Some(Bytes::copy_from_slice(code)), ..Default::default() })]
        .into_iter()
        .collect()
}
fn value(out: &Bytes) -> U256 {
    assert_eq!(out.len(), 32);
    U256::from_be_slice(out)
}

// Port of go-bsc TestCAS20CodeOverrideRunsTheOverride and TestCAS20CodeOverrideThroughRPC.
#[tokio::test]
async fn code_override_runs_on_every_cas20_route_through_rpc() {
    let (api, hash) = rpc!(NOW - 1);
    for target in TARGETS {
        let state = overrides(target, RETURNS_42);
        let req = request(target, &[]);
        assert_eq!(
            value(
                &api.call(req.clone(), Some(hash.into()), Some(state.clone()), None).await.unwrap()
            ),
            U256::from(42),
            "{target}"
        );
        let gas = api
            .estimate_gas(req.clone(), Some(hash.into()), Some(state.clone()), None)
            .await
            .unwrap();
        assert!(gas >= U256::from(21_000));
        let list = BscAccessListApiImpl(api.0.clone())
            .create_access_list(req, Some(hash.into()), Some(state))
            .await
            .unwrap();
        assert!(list.error.is_none(), "{target}: {:?}", list.error);
        assert!(list.access_list.0.is_empty());
    }
}

#[tokio::test]
async fn generic_eth_and_trace_calls_run_cas20_code_overrides() {
    let (api, _) = rpc!(NOW - 1);
    let trace = reth_rpc::TraceApi::new(
        api.0.clone(),
        reth_tasks::pool::BlockingTaskGuard::new(1),
        Default::default(),
    );
    for target in TARGETS {
        for code in [RETURNS_42, &[]] {
            let req = request(target, &[]);
            let state = overrides(target, code);
            let out = EthApiServer::call(&api.0, req.clone(), None, Some(state.clone()), None)
                .await
                .unwrap();
            let traced = reth::rpc::api::TraceApiServer::trace_call(
                &trace,
                req,
                HashSet::from_iter([TraceType::Trace]),
                None,
                Some(state),
                None,
            )
            .await
            .unwrap();
            assert_eq!(traced.output, out, "{target}");
            if code.is_empty() {
                assert!(out.is_empty(), "{target}");
            } else {
                assert_eq!(value(&out), U256::from(42), "{target}");
            }
        }
    }
}

#[tokio::test]
async fn empty_code_and_marker_code_are_explicit_overrides() {
    let (api, _) = rpc!(NOW - 1);
    for target in TARGETS {
        let req = request(target, &hex!("18160ddd"));
        let out = api.call(req.clone(), None, Some(overrides(target, &[])), None).await.unwrap();
        assert!(out.is_empty(), "{target}");
        let state = overrides(target, &[]);
        let gas =
            api.estimate_gas(request(target, &[]), None, Some(state.clone()), None).await.unwrap();
        // Estimation may include a margin; the returned limit must execute the
        // overridden empty account successfully instead of entering CAS20.
        let mut estimated = request(target, &[]);
        estimated.gas = Some(gas.to());
        assert!(api.call(estimated, None, Some(state.clone()), None).await.unwrap().is_empty());
        let list = BscAccessListApiImpl(api.0.clone())
            .create_access_list(request(target, &[]), None, Some(state))
            .await
            .unwrap();
        assert!(list.error.is_none());
        assert!(list.access_list.0.is_empty());
        // Explicitly overriding with the sentinel must execute 0xEF, not native totalSupply.
        let err =
            api.call(req, None, Some(overrides(target, &MARKER_CODE)), None).await.unwrap_err();
        assert!(!err.to_string().contains("execution reverted"), "{err}");
    }
}

#[tokio::test]
async fn storage_nonce_and_balance_overrides_keep_native_routing() {
    let (api, _) = rpc!(NOW - 1);
    let inner = U256::from_be_bytes(keccak256("bsc.cas20").0) - U256::from(1);
    let mut root = keccak256(inner.to_be_bytes::<32>());
    root.0[31] = 0;
    let supply = B256::from(U256::from_be_bytes(root.0) + U256::from(3));
    let state = [(
        TOKEN,
        AccountOverride {
            nonce: Some(9),
            balance: Some(U256::from(100)),
            state_diff: Some([(supply, B256::from(U256::from(77)))].into_iter().collect()),
            ..Default::default()
        },
    )]
    .into_iter()
    .collect();
    assert_eq!(
        value(&api.call(request(TOKEN, &hex!("18160ddd")), None, Some(state), None).await.unwrap()),
        U256::from(77)
    );
    // No override in the next request: canonical storage and native routing both survive.
    assert_eq!(
        value(&api.call(request(TOKEN, &hex!("18160ddd")), None, None, None).await.unwrap()),
        U256::ZERO
    );
    assert!(api
        .call(request(TOKEN, &[]), None, None, None)
        .await
        .unwrap_err()
        .to_string()
        .contains("execution reverted"));
}

#[tokio::test]
async fn nested_calls_use_the_overridden_target() {
    let (api, _) = rpc!(NOW - 1);
    for target in TARGETS {
        let mut code = hex!("36600060003760206000366000").to_vec();
        code.push(0x73);
        code.extend_from_slice(target.as_slice());
        code.extend_from_slice(&hex!("5afa5060206000f3"));
        let mut state = overrides(target, RETURNS_42);
        state.extend(overrides(PROXY, &code));
        let out = api.call(request(PROXY, &[]), None, Some(state), None).await.unwrap();
        assert_eq!(value(&out), U256::from(42), "{target}");
    }
}

#[tokio::test]
async fn call_many_preserves_code_override_across_transactions_and_bundles() {
    let (api, _) = rpc!(NOW - 1);
    let bundle = Bundle {
        transactions: vec![request(TOKEN, &[]), request(TOKEN, &[])],
        block_override: None,
    };
    let out = api
        .call_many(vec![bundle.clone(), bundle], None, Some(overrides(TOKEN, RETURNS_42)))
        .await
        .unwrap();
    assert_eq!(out.len(), 2);
    for result in out.into_iter().flatten() {
        assert!(result.error.is_none());
        assert_eq!(value(&result.value.unwrap()), U256::from(42));
    }
}

#[tokio::test]
async fn code_overrides_do_not_leak_between_concurrent_requests() {
    let (api, _) = rpc!(NOW - 1);
    for _ in 0..4 {
        let (overridden, native) = tokio::join!(
            api.call(
                request(TOKEN, &hex!("18160ddd")),
                None,
                Some(overrides(TOKEN, RETURNS_42)),
                None
            ),
            api.call(request(TOKEN, &hex!("18160ddd")), None, None, None)
        );
        assert_eq!(value(&overridden.unwrap()), U256::from(42));
        assert_eq!(value(&native.unwrap()), U256::ZERO);
    }
}

#[tokio::test]
async fn pre_jenner_code_override_still_executes_bytecode() {
    let (api, _) = rpc!(NOW + 100);
    for target in TARGETS {
        assert_eq!(
            value(
                &api.call(request(target, &[]), None, Some(overrides(target, RETURNS_42)), None)
                    .await
                    .unwrap()
            ),
            U256::from(42)
        );
    }
}

#[tokio::test]
async fn simulation_code_override_scope_matches_geth_per_block() {
    let (api, _) = rpc!(NOW - 1);
    for trace_transfers in [false, true] {
        let native = SimBlock {
            block_overrides: None,
            state_overrides: None,
            calls: vec![request(TOKEN, &hex!("18160ddd"))],
        };
        let replaced =
            SimBlock { state_overrides: Some(overrides(TOKEN, RETURNS_42)), ..native.clone() };
        let storage_only = SimBlock {
            state_overrides: Some(
                [(TOKEN, AccountOverride { balance: Some(U256::from(1)), ..Default::default() })]
                    .into_iter()
                    .collect(),
            ),
            ..native.clone()
        };
        let blocks = [native, replaced.clone(), storage_only, replaced];
        for count in 1..=4 {
            let payload = SimulatePayload {
                block_state_calls: blocks[..count].to_vec(),
                trace_transfers,
                validation: false,
                return_full_transactions: false,
            };
            let result = api.simulate_v1(payload, None).await.unwrap();
            assert_eq!(result.len(), count);
            for (i, block) in result.iter().enumerate() {
                if i == 2 {
                    // Geth rebuilds native routing for each block. The earlier code
                    // remains in state, so this token no longer has its sentinel and
                    // the native existence check reverts. A storage-only override
                    // must not be mistaken for another code override.
                    assert!(!block.calls[0].status);
                    assert!(block.calls[0].return_data.is_empty());
                } else {
                    assert!(block.calls[0].status, "{:?}", block.calls[0].error);
                    assert_eq!(
                        value(&block.calls[0].return_data),
                        U256::from(if i == 0 { 0 } else { 42 })
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn access_list_records_the_override_bytecodes_storage() {
    let (api, _) = rpc!(NOW - 1);
    let code = hex!("60095460005260206000f3");
    let mut state = overrides(TOKEN, &code);
    state.get_mut(&TOKEN).unwrap().state_diff =
        Some([(B256::from(U256::from(9)), B256::from(U256::from(99)))].into_iter().collect());
    let out = api.call(request(TOKEN, &[]), None, Some(state.clone()), None).await.unwrap();
    assert_eq!(value(&out), U256::from(99));
    let list = BscAccessListApiImpl(api.0)
        .create_access_list(request(TOKEN, &[]), None, Some(state))
        .await
        .unwrap();
    assert!(list.error.is_none());
    assert_eq!(list.access_list.0.len(), 1);
    assert_eq!(list.access_list.0[0].address, TOKEN);
    assert_eq!(list.access_list.0[0].storage_keys, vec![B256::from(U256::from(9))]);
}

#[tokio::test]
async fn rpc_registration_preserves_named_call_parameters_and_block_overrides() {
    let (api, _) = rpc!(NOW - 1);
    let module = api.into_rpc();
    let message = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "eth_call",
        "params": {
            "request": request(TOKEN, &[]),
            "block_number": "latest",
            "state_overrides": overrides(TOKEN, &hex!("4260005260206000f3")),
            "block_overrides": { "time": NOW + 17 }
        }
    });
    let (response, _) = module.raw_json_request(&message.to_string(), 1).await.unwrap();
    let response: serde_json::Value = serde_json::from_str(response.get()).unwrap();
    let bytes: Bytes = serde_json::from_value(response["result"].clone()).unwrap();
    assert_eq!(value(&bytes), U256::from(NOW + 17));
}

#[tokio::test]
async fn estimate_gas_validates_the_prev_randao_block_override() {
    let (api, _) = rpc!(NOW - 1);
    let module = api.into_rpc();
    let estimate = |prev_randao: u64| {
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_estimateGas",
            "params": [
                { "to": Address::with_last_byte(0x70) },
                "latest",
                null,
                { "prevRandao": B256::from(U256::from(prev_randao)) }
            ]
        })
        .to_string()
    };

    let (response, _) = module.raw_json_request(&estimate(999), 1).await.unwrap();
    let response: serde_json::Value = serde_json::from_str(response.get()).unwrap();
    assert!(response["result"].is_string(), "{response}");

    let (response, _) = module.raw_json_request(&estimate(1000), 1).await.unwrap();
    let response: serde_json::Value = serde_json::from_str(response.get()).unwrap();
    assert_eq!(response["error"]["code"], -32602, "{response}");
    let message = response["error"]["message"].as_str().unwrap();
    assert!(message.contains("must be less than 1000, got 1000"), "{message}");
}

#[tokio::test]
async fn blob_base_fee_block_override_is_what_blobbasefee_reads() {
    // BLOBBASEFEE == 42, or INVALID.
    const REQUIRES_42: &[u8] = &hex!("4a602a14600857fe5b00");
    let (api, _) = rpc!(NOW - 1);
    let (req, state) = (request(PROXY, &[]), Some(overrides(PROXY, REQUIRES_42)));
    let fee_42 = || {
        Some(Box::new(BlockOverrides { blob_base_fee: Some(U256::from(42)), ..Default::default() }))
    };

    api.call(req.clone(), None, state.clone(), fee_42()).await.unwrap();
    api.estimate_gas(req.clone(), None, state.clone(), fee_42()).await.unwrap();
    assert!(api.estimate_gas(req, None, state, None).await.is_err());
}

// go-bsc takes the rules from the overridden block, so 0x70 follows `time` across Jenner.
#[tokio::test]
async fn time_override_across_jenner_follows_the_fork_schedule() {
    let req = request(Address::with_last_byte(0x70), &[]);
    let at = |time| Some(Box::new(BlockOverrides { time: Some(time), ..Default::default() }));
    let transfer = U256::from(21_000);

    let (api, _) = rpc!(NOW + 1);
    assert_eq!(api.estimate_gas(req.clone(), None, None, None).await.unwrap(), transfer);
    assert!(api.estimate_gas(req.clone(), None, None, at(NOW + 1)).await.unwrap() > transfer);
    let out = api.call(req.clone(), None, None, at(NOW + 1)).await.unwrap();
    assert_eq!(value(&out), U256::from((NOW + 1) * 1000));

    let (api, _) = rpc!(NOW);
    assert!(api.estimate_gas(req.clone(), None, None, None).await.unwrap() > transfer);
    assert_eq!(api.estimate_gas(req.clone(), None, None, at(NOW - 1)).await.unwrap(), transfer);
    assert!(api.call(req, None, None, at(NOW - 1)).await.unwrap().is_empty());
}

// go-bsc caps the estimate at EIP-7825's limit by the overridden block's rules.
#[tokio::test]
async fn time_override_across_osaka_moves_the_tx_gas_limit_cap() {
    // GAS > 2^24, or INVALID.
    const NEEDS_OVER_2_24: &[u8] = &hex!("63010000005a11600b57fe5b00");
    const OSAKA_AND_LATER: [BscHardfork; 4] =
        [BscHardfork::Osaka, BscHardfork::Mendel, BscHardfork::Pasteur, BscHardfork::Jenner];
    let (before, _) = rpc!(chain forks_at(&OSAKA_AND_LATER, NOW + 1));
    let (after, _) = rpc!(chain forks_at(&OSAKA_AND_LATER, NOW));
    let at = |time| Some(Box::new(BlockOverrides { time: Some(time), ..Default::default() }));
    // Calldata keeps the estimator off its basic-transfer shortcut.
    let req = TransactionRequest {
        to: Some(PROXY.into()),
        input: Bytes::from_static(&[1]).into(),
        ..Default::default()
    };
    let stop = Some(overrides(PROXY, &[0x00]));
    let needs_over_2_24 = Some(overrides(PROXY, NEEDS_OVER_2_24));

    let osaka = after.estimate_gas(req.clone(), None, stop.clone(), None).await.unwrap();
    assert_eq!(before.estimate_gas(req.clone(), None, stop, at(NOW + 1)).await.unwrap(), osaka);

    let pre_osaka =
        before.estimate_gas(req.clone(), None, needs_over_2_24.clone(), None).await.unwrap();
    assert!(pre_osaka > U256::from(1 << 24));
    assert!(after.estimate_gas(req.clone(), None, needs_over_2_24.clone(), None).await.is_err());
    assert_eq!(
        after.estimate_gas(req.clone(), None, needs_over_2_24.clone(), at(NOW - 1)).await.unwrap(),
        pre_osaka
    );

    // eth_call lifts the cap, and crossing into Osaka keeps it lifted.
    before.call(req, None, needs_over_2_24, at(NOW + 1)).await.unwrap();
}

// Go-BSC TestExecutionGasCapAmsterdam. Return the gas at entry, reverting below 20M.
// A cheap call with a high declared limit would also succeed with the execution cap in place.
const CHECK_EXECUTION_GAS: &[u8] = &hex!("5a6301312d0081106011575f5260205ff35b5f5ffd");
const GAS_AT_ENTRY: u64 = 30_000_000 - 15_000 - 2; // Intrinsic gas and the GAS opcode.

#[tokio::test]
async fn amsterdam_call_lifts_execution_cap_but_estimation_keeps_it() {
    let (api, hash) = rpc!(chain forks_at(&[BscHardfork::Jenner, BscHardfork::Amsterdam], NOW - 1));
    let req = TransactionRequest { gas: Some(30_000_000), ..request(PROXY, &[]) };
    let state = overrides(PROXY, CHECK_EXECUTION_GAS);
    let at = Some(hash.into());

    let out = api.call(req.clone(), at, Some(state.clone()), None).await.unwrap();
    assert_eq!(value(&out), U256::from(GAS_AT_ENTRY));
    let err = api.estimate_gas(req, at, Some(state), None).await.unwrap_err();
    assert_eq!(err.code(), 3, "{err:?}");
}

#[tokio::test]
async fn amsterdam_simulation_keeps_execution_cap_only_with_validation() {
    let (api, hash) = rpc!(chain forks_at(&[BscHardfork::Jenner, BscHardfork::Amsterdam], NOW - 1));
    let block = SimBlock {
        block_overrides: None,
        state_overrides: Some(overrides(PROXY, CHECK_EXECUTION_GAS)),
        calls: vec![TransactionRequest { gas: Some(30_000_000), ..request(PROXY, &[]) }],
    };
    for trace_transfers in [false, true] {
        for validation in [true, false] {
            let payload = SimulatePayload {
                block_state_calls: vec![block.clone()],
                trace_transfers,
                validation,
                return_full_transactions: false,
            };
            let blocks = api.simulate_v1(payload, Some(hash.into())).await.unwrap();
            let call = &blocks[0].calls[0];
            assert_eq!(call.status, !validation, "{call:?}");
            if validation {
                assert_eq!(call.error.as_ref().unwrap().code, 3);
            } else {
                assert_eq!(value(&call.return_data), U256::from(GAS_AT_ENTRY));
            }
        }
    }
}

#[path = "fork_tests.rs"]
mod fork_tests;

#[test]
fn simulation_total_difficulty_accumulates_and_preserves_null() {
    let block = || SimulatedBlock {
        inner: serde_json::json!({"number":"0x1", "timestamp":"0x2"}),
        calls: vec![],
    };
    let mut total = Some(U512::from(100));
    for (difficulty, expected) in [(2, "0x66"), (0, "0x66"), (1, "0x67")] {
        let response = with_simulated_total_difficulty(block(), &mut total, U256::from(difficulty));
        let json = serde_json::to_value(response).unwrap();
        assert_eq!(json["totalDifficulty"], expected);
        assert_eq!(json["number"], "0x1");
        assert!(json.get("milliTimestamp").is_none());
    }
    let response = with_simulated_total_difficulty(block(), &mut None, U256::from(2));
    let json = serde_json::to_value(response).unwrap();
    assert!(json.as_object().unwrap().contains_key("totalDifficulty"));
    assert!(json["totalDifficulty"].is_null());
    let mut total = Some(U512::from(U256::MAX));
    let response = with_simulated_total_difficulty(block(), &mut total, U256::from(1));
    assert_eq!(
        serde_json::to_value(response).unwrap()["totalDifficulty"],
        format!("0x1{}", "0".repeat(64))
    );
}

#[tokio::test]
async fn simulation_rpc_preserves_millisecond_timing_and_response_shape() {
    for full in [false, true] {
        for trace_transfers in [false, true] {
            let (api, _) = rpc!(chain forks_at(&[BscHardfork::Jenner], NOW - 1), remainder 300u64);
            let module = api.into_rpc();
            let call = request(Address::with_last_byte(0x70), &[]);
            let mut request = serde_json::json!({"jsonrpc":"2.0", "id":1, "method":"eth_simulateV1", "params":[{
                "blockStateCalls":[
                    {"blockOverrides":{"time":NOW, "prevRandao":B256::from(U256::from(750))},"calls":[call]},
                    {"blockOverrides":{"number":U256::from(40_000_003)},"calls":[call]}
                ],
                "returnFullTransactions":full, "traceTransfers":trace_transfers
            }, "latest"]});
            let (response, _) = module.raw_json_request(&request.to_string(), 1).await.unwrap();
            let response: serde_json::Value = serde_json::from_str(response.get()).unwrap();
            let blocks = response["result"].as_array().unwrap_or_else(|| panic!("{response}"));
            assert_eq!(blocks.len(), 3);
            // Between the two requested blocks, the empty filler advances time by 450 ms.
            for (i, (block, offset)) in blocks.iter().zip([750, 1200, 1650]).enumerate() {
                let timestamp = NOW * 1000 + offset;
                assert_eq!(block["number"], format!("0x{:x}", 40_000_001 + i));
                assert_eq!(block["timestamp"], format!("0x{:x}", timestamp / 1000));
                assert_eq!(block["mixHash"], format!("0x{:064x}", timestamp % 1000));
                assert_eq!(block.get("totalDifficulty"), Some(&serde_json::Value::Null));
                assert!(block.get("milliTimestamp").is_none());
                if i == 1 {
                    assert_eq!(block["calls"], serde_json::json!([]));
                } else {
                    assert_eq!(block["calls"][0]["returnData"], format!("0x{timestamp:064x}"));
                }
            }

            if !full && !trace_transfers {
                request["params"][0]["blockStateCalls"][0]["blockOverrides"]["prevRandao"] =
                    serde_json::json!(B256::from(U256::from(300)));
                let (response, _) = module.raw_json_request(&request.to_string(), 1).await.unwrap();
                let response: serde_json::Value = serde_json::from_str(response.get()).unwrap();
                assert_eq!(response["error"]["code"], -38021);
            }
        }
    }
}

#[test]
fn simulation_defaults_follow_the_parent_fork() {
    let mut spec = bsc_mainnet();
    for (fork, time) in
        [(BscHardfork::Lorentz, 51), (BscHardfork::Maxwell, 54), (BscHardfork::Fermi, 57)]
    {
        spec.hardforks.insert(fork, ForkCondition::Timestamp(time));
    }
    let parent =
        alloy_consensus::Header { number: 40_000_000, timestamp: 48, ..Default::default() };
    let spec = BscChainSpec::from(spec);
    let blocks = sanitize_bsc_simulation(
        vec![SimBlock::default().with_block_overrides(BlockOverrides {
            number: Some(U256::from(parent.number + 9)),
            ..Default::default()
        })],
        &parent,
        &spec,
        9,
    )
    .unwrap();
    let times: Vec<_> = blocks
        .into_iter()
        .map(|timed| {
            timed.block.block_overrides.unwrap().time.unwrap() * 1000 + timed.default_remainder
        })
        .collect();
    assert_eq!(times, [51000, 52500, 54000, 54750, 55500, 56250, 57000, 57450, 57900]);

    let same_second = SimBlock::default().with_block_overrides(BlockOverrides {
        time: Some(parent.timestamp),
        random: Some(B256::from(U256::from(1))),
        ..Default::default()
    });
    let err = sanitize_bsc_simulation(vec![same_second], &parent, &spec, 1).err().unwrap();
    assert_eq!(err.to_string(), "block timestamps must be in order: 48 <= 48");
}

#[path = "td_tests.rs"]
mod td_tests;
