//! A/B builds on the same funded genesis, including Parlia finalization and MDBX state root.
use super::*;
use alloy_consensus::TxLegacy;
use alloy_primitives::{keccak256, Address, Bytes, TxKind, U256};
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use reth_bsc::{
    consensus::parlia::util::calculate_difficulty,
    node::{
        evm::config::{BscEvmConfig, BscExecutionMode, BscNextBlockEnvAttributes},
        miner::{config::keystore::load_private_key_from_hex, signer::sign_system_transaction},
        BscNode,
    },
};
use reth_evm::{execute::BlockBuilder, ConfigureEvm, Evm, NextBlockEnvAttributes};
use reth_primitives_traits::SignerRecoverable;
use reth_provider::{
    test_utils::create_test_provider_factory_with_node_types, DatabaseProviderFactory,
};
use reth_revm::{database::StateProviderDatabase, db::State};
use std::time::{Duration, Instant};

/// Drain the two hit counters since the previous snapshot, outside timed sections.
fn take_hits(snapshotter: &Snapshotter) -> [u64; 2] {
    let mut hits = [0; 2];
    for (key, _, _, value) in snapshotter.snapshot().into_vec() {
        if !key.key().name().ends_with("precompile_cache_hits") {
            continue
        }
        let DebugValue::Counter(count) = value else { continue };
        for label in key.key().labels().filter(|label| label.key() == "address") {
            let address: Address = label.value().parse().unwrap();
            for (index, suffix) in [0x66, 0x69].into_iter().enumerate() {
                if address == Address::with_last_byte(suffix) {
                    hits[index] += count;
                }
            }
        }
    }
    hits
}

#[derive(Clone, Copy, Debug)]
struct Timing {
    pack: Duration,
    warm: Duration,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pack_cpu: Duration,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn process_cpu() -> Duration {
    rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime).try_into().unwrap()
}

fn report(mode: &str, runs: &[Timing]) {
    if runs.is_empty() {
        return
    }
    let median_us = |measure: fn(&Timing) -> Duration| {
        let mut times: Vec<_> = runs.iter().map(|t| measure(t).as_micros()).collect();
        times.sort_unstable();
        times[times.len() / 2]
    };
    eprintln!(
        "{mode} samples={} pack_us={} warm_plus_pack_us={} pack_samples_us={:?}",
        runs.len(),
        median_us(|t| t.pack),
        median_us(|t| t.pack + t.warm),
        runs.iter().map(|t| t.pack.as_micros()).collect::<Vec<_>>()
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    eprintln!("{mode} pack_cpu_us={}", median_us(|t| t.pack_cpu));
}

fn bls_input(message: B256) -> Vec<u8> {
    let key = blst::min_pk::SecretKey::key_gen(&[42; 32], &[]).unwrap();
    let signature =
        key.sign(message.as_slice(), b"BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_POP_", &[]);
    [message.as_slice(), &signature.to_bytes(), &key.sk_to_pk().to_bytes()].concat()
}

fn secp256k1_input(message: B256) -> Vec<u8> {
    let key = load_private_key_from_hex(&hex::encode(keccak256(b"signature cache test fixture")))
        .unwrap();
    let (signature, _) = key.sign_prehash_recoverable(message.as_slice()).unwrap();
    [
        key.verifying_key().to_encoded_point(true).as_bytes(),
        &signature.to_bytes(),
        message.as_slice(),
    ]
    .concat()
}

fn fixture_transactions(
    groups: usize,
    transfers_only: bool,
) -> Vec<reth_primitives_traits::Recovered<reth_ethereum_primitives::TransactionSigned>> {
    let transfer = Address::repeat_byte(0xab);
    let mut txs = Vec::with_capacity(groups * 4);
    for i in 0..groups {
        let msg = keccak256((i as u64).to_be_bytes());
        let bls_data = bls_input(msg);
        let secp_data = secp256k1_input(msg);
        for (addr, data) in [(0x66, bls_data), (0x69, secp_data), (0, vec![]), (0, vec![])] {
            let (to, input) = if transfers_only || addr == 0 {
                (transfer, Bytes::new())
            } else {
                (Address::with_last_byte(addr), Bytes::from(data))
            };
            let tx = TxLegacy {
                nonce: txs.len() as u64,
                gas_limit: 100_000,
                gas_price: 1,
                to: TxKind::Call(to),
                value: U256::from(u64::from(to == transfer)),
                input,
                ..Default::default()
            };
            txs.push(sign_system_transaction(tx.into()).unwrap().try_into_recovered().unwrap());
        }
    }

    txs
}

fn compare_builds(groups: usize, warm_groups: usize, rounds: usize, transfers_only: bool) {
    let spec = jenner_lane_chain_spec();
    let factory = create_test_provider_factory_with_node_types::<BscNode>(spec.clone());
    init_genesis(&factory).unwrap();
    publish_env(spec.clone());
    let parent = SealedHeader::new(spec.genesis_header().clone(), spec.genesis_hash());
    let attrs = BscNextBlockEnvAttributes {
        inner: NextBlockEnvAttributes {
            timestamp: parent.timestamp + 3,
            suggested_fee_recipient: *TEST_VALIDATOR,
            prev_randao: calculate_difficulty(&genesis_snapshot(spec.clone()), *TEST_VALIDATOR)
                .into(),
            gas_limit: parent.gas_limit,
            parent_beacon_block_root: None,
            withdrawals: None,
            extra_data: Bytes::from(vec![0; 32]),
            slot_number: None,
        },
        mode: BscExecutionMode::Mining,
        milli_remainder: 0,
        validator_cache_sink: None,
        turn_length_sink: None,
        state_root_precomputed_sink: None,
        trie_handle: None,
        finish_diagnostics: None,
        state_root_deadline_ms: None,
        build_control: None,
    };
    let txs = fixture_transactions(groups, transfers_only);

    let provider = factory.database_provider_ro().unwrap();
    let state_provider = provider.latest();
    let run = |enabled: bool| {
        let recorder = DebuggingRecorder::new();
        let counts = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let mut cfg = BscEvmConfig::new(spec.clone());
            if enabled {
                cfg.enable_miner_signature_cache();
            }
            let make_db = || {
                State::builder()
                    .with_database(StateProviderDatabase::new(EvmStateProviderAdapter(
                        &state_provider,
                    )))
                    .with_bundle_update()
                    .build()
            };
            // Same config and constructor as the prewarm worker, with a private execution journal.
            let warm_begin = Instant::now();
            let mut warm_db = make_db();
            let mut warm =
                cfg.clone().evm_with_env(&mut warm_db, cfg.next_evm_env(&parent, &attrs).unwrap());
            for tx in txs.iter().take(warm_groups * 4) {
                assert!(warm.transact_commit(tx.clone()).unwrap().is_success());
            }
            drop(warm);
            let warm_elapsed = warm_begin.elapsed();
            assert_eq!(take_hits(&counts), [0, 0], "each warmup input is unique");
            let mut db = make_db();
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let cpu_begin = process_cpu();
            let begin = Instant::now();
            let mut builder = cfg.builder_for_next_block(&mut db, &parent, attrs.clone()).unwrap();
            builder.apply_pre_execution_changes().unwrap();
            let mut outputs = Vec::with_capacity(txs.len());
            for tx in &txs {
                builder
                    .execute_transaction_with_result_closure(tx.clone(), |res| {
                        assert!(res.inner.result.is_success());
                        outputs.push(res.inner.result.clone());
                    })
                    .unwrap();
            }
            let out = builder.finish(&state_provider, None).unwrap();
            let elapsed = begin.elapsed();
            let timing = Timing {
                pack: elapsed,
                warm: warm_elapsed,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                pack_cpu: process_cpu() - cpu_begin,
            };
            let after = take_hits(&counts);
            let expected_hits = if enabled && !transfers_only { warm_groups as u64 } else { 0 };
            assert_eq!(after, [expected_hits; 2], "BLS and secp256k1 hits");
            if !transfers_only {
                for group in outputs.as_chunks::<4>().0 {
                    assert_eq!(group[0].output().unwrap().as_ref(), &[1]);
                    assert_eq!(group[1].output().unwrap().len(), 20);
                }
            }
            (out, outputs, timing)
        })
    };
    let mut off = Vec::new();
    let mut on = Vec::new();
    for round in 0..=rounds {
        let (a, b) = if round % 2 == 0 {
            (run(false), run(true))
        } else {
            let b = run(true);
            (run(false), b)
        };
        assert_eq!(a.0.block, b.0.block);
        assert_eq!(a.0.execution_result, b.0.execution_result);
        assert_eq!(a.0.hashed_state, b.0.hashed_state);
        assert_eq!(a.1, b.1);
        if round > 0 {
            off.push(a.2);
            on.push(b.2);
        }
        if round == rounds {
            eprintln!("txs={} warm={} transfers_only={transfers_only} block_gas={} hits_per_signature_address={}",
                txs.len(), warm_groups * 4, a.0.block.header().gas_used,
                if transfers_only { 0 } else { warm_groups });
            report("off", &off);
            report("on", &on);
        }
    }
}

#[test]
fn signature_cache_preserves_mined_block() {
    for warm_groups in [0, 1, 2] {
        compare_builds(2, warm_groups, 0, false);
    }
    compare_builds(2, 2, 0, true);
}

#[test]
#[ignore = "local fixed-workload miner timing"]
fn signature_cache_packing_times() {
    for warm in [0, 8, 16] {
        compare_builds(16, warm, 9, false);
    }
    compare_builds(16, 16, 9, true);
}

#[test]
fn warm_results_respect_gas_forks_and_block_state() {
    use reth_bsc::evm::precompiles::cas20::marker_bytecode;
    use reth_revm::{db::InMemoryDB, state::AccountInfo};

    let spec = jenner_lane_chain_spec();
    publish_env(spec.clone());
    let plain = BscEvmConfig::new(spec);
    let mut cached = plain.clone();
    let recorder = DebuggingRecorder::new();
    let counts = recorder.snapshotter();
    let token = alloy_primitives::address!("ca52000000000000000000000000000000000001");
    let bls = Address::with_last_byte(0x66);
    let secp256k1 = Address::with_last_byte(0x69);

    // balanceOf(validator), using the BEP-702 ERC-7201 layout (balances is field 4).
    let root = U256::from_be_bytes(keccak256(b"bsc.cas20").0) - U256::from(1);
    let mut base = keccak256(root.to_be_bytes::<32>());
    base[31] = 4;
    let balance_slot =
        U256::from_be_bytes(keccak256([TEST_VALIDATOR.into_word().0, base.0].concat()).0);
    let balance_of = [&hex!("70a08231")[..], TEST_VALIDATOR.into_word().as_slice()].concat();

    metrics::with_local_recorder(&recorder, || {
        cached.enable_miner_signature_cache();
        let check = |time, address, input: &[u8], gas_limit, balance: u64| {
            let call = |cfg: &BscEvmConfig| {
                let header = alloy_consensus::Header {
                    number: 1,
                    timestamp: time,
                    gas_limit: 30_000_000,
                    base_fee_per_gas: Some(0),
                    excess_blob_gas: Some(0),
                    ..Default::default()
                };
                let mut db = InMemoryDB::default();
                db.insert_account_info(
                    *TEST_VALIDATOR,
                    AccountInfo { balance: U256::from(1_000_000_000), ..Default::default() },
                );
                db.insert_account_info(token, AccountInfo::default().with_code(marker_bytecode()));
                db.insert_account_storage(token, balance_slot, U256::from(balance)).unwrap();
                let tx = TxLegacy {
                    gas_price: 1,
                    gas_limit,
                    to: TxKind::Call(address),
                    input: Bytes::copy_from_slice(input),
                    ..Default::default()
                };
                let tx = sign_system_transaction(tx.into()).unwrap().try_into_recovered().unwrap();
                cfg.evm_with_env(db, cfg.evm_env(&header).unwrap()).transact(tx).unwrap().result
            };
            let result = call(&cached);
            assert_eq!(result, call(&plain), "return data, status, logs and gas");
            result
        };
        let bls_data = bls_input(B256::repeat_byte(1));
        let secp256k1_data = secp256k1_input(B256::repeat_byte(1));
        let signatures = [(bls, &bls_data), (secp256k1, &secp256k1_data)];
        for (address, input) in signatures {
            assert!(check(3, address, input, 100_000, 0).is_success());
            assert!(check(3, address, input, 24_000, 0).is_halt());
        }
        let mut invalid_secp256k1 = secp256k1_data.clone();
        *invalid_secp256k1.last_mut().unwrap() ^= 1;
        for _ in 0..2 {
            assert!(!check(3, bls, &[0], 100_000, 0).is_success());
            assert!(!check(3, secp256k1, &[0], 100_000, 0).is_success());
            assert!(!check(3, secp256k1, &invalid_secp256k1, 100_000, 0).is_success());
        }
        assert_eq!(take_hits(&counts), [0, 0], "low gas and reverted inputs cannot hit");
        for (address, input) in signatures {
            assert!(check(3, address, input, 100_000, 0).is_success());
        }
        assert_eq!(take_hits(&counts), [1, 1]);
        // Jenner starts at timestamp 6 in this chain spec.
        for time in [6, 3, 6] {
            for (address, input) in signatures {
                assert!(check(time, address, input, 100_000, 0).is_success());
            }
            assert_eq!(take_hits(&counts), [0, 0], "another fork's entry cannot hit");
            for (address, input) in signatures {
                assert!(check(time, address, input, 100_000, 0).is_success());
            }
            assert_eq!(take_hits(&counts), [1, 1]);
        }
        let mut invalid_bls = bls_data.clone();
        invalid_bls[0] ^= 1;
        for expected_hits in [0, 1] {
            let result = check(6, bls, &invalid_bls, 100_000, 0);
            assert!(result.is_success());
            assert!(result.output().unwrap().is_empty());
            assert_eq!(take_hits(&counts), [expected_hits, 0]);
        }
        for (time, balance) in [(6, 1_000), (7, 900)] {
            let timestamp = check(time, Address::with_last_byte(0x70), &[], 100_000, balance);
            assert_eq!(U256::from_be_slice(timestamp.output().unwrap()), U256::from(time * 1000));
            let result = check(time, token, &balance_of, 100_000, balance);
            assert_eq!(U256::from_be_slice(result.output().unwrap()), U256::from(balance));
        }
    });
}

// Go-BSC e5e6ff01, core/vm.TestBSCPrecompileCache. Use the precompile gas budget
// directly so the comparison excludes transaction intrinsic gas and the calldata floor.
#[test]
fn go_bsc_signature_cache_vectors() {
    use reth_bsc::hardforks::bsc::BscHardfork;
    use reth_evm::{
        precompiles::{Precompile, PrecompileInput},
        EvmInternals,
    };
    use reth_revm::db::InMemoryDB;

    let bls = hex!(
        "f2d8e8e5bf354429e3ce8b97c4e88f7a0bf7bc917e856de762ed6d70dd8ec2d2"
        "89a04d63285e4b45309e7c180ea82565e375dd62c7b80d957aea4c9b7e16bdb2"
        "8a0f910036bd3220fe3d7614fb137a8f0a68b3c564ddd214b5041d8f7a124e6e"
        "7285ac42635e75eeb9051a052fb500b1c2bc23bd4290db59fc02be11f2b80896"
        "b6e22d5b8dd31ba2e49b13cd6be19fcd01c1e23af3e5165d88d8b9deaf38baa7"
        "7770fa6a358e2eebdffd1bd8a1eb7386"
    );
    let secp = hex!(
        "0278caa4d6321aa856d6341dd3e8bcdfe0b55901548871c63c3f5cec43c2ae88"
        "a90cb78be0d8eaeab991907b06c61240c04f4ca83f54b7799ce77cf029b83798"
        "8038c4b3b7f5df231695b0d14499b716e1fd6504860eb3c9244ecb4e569d44c0"
        "62b6ac827edff4bbbf23579720782dbef40b65780af292cc66849e7e5944f123"
        "0f"
    );
    let recovered = hex!("fa3b227adff8ea1706098928715076d76959ae6c");
    let mut chain = jenner_lane_chain_spec();
    let forks = &mut Arc::make_mut(&mut chain).inner.hardforks;
    forks.insert(BscHardfork::Osaka, ForkCondition::Timestamp(0));
    forks.insert(BscHardfork::Amsterdam, ForkCondition::Timestamp(9));
    let plain = BscEvmConfig::new(chain);
    let mut cached = plain.clone();
    cached.enable_miner_signature_cache();

    for (timestamp, fork) in
        [(3, BscHardfork::Osaka), (6, BscHardfork::Jenner), (9, BscHardfork::Amsterdam)]
    {
        let header = alloy_consensus::Header { number: 1, timestamp, ..Default::default() };
        assert_eq!(plain.evm_env(&header).unwrap().cfg_env.spec, fork);
        for (suffix, data, cost, expected) in [
            (0x66, bls.as_slice(), 4_500, &[1_u8][..]),
            (0x69, secp.as_slice(), 3_000, recovered.as_slice()),
        ] {
            let address = Address::with_last_byte(suffix);
            for config in [&plain, &cached, &cached] {
                let mut evm =
                    config.evm_with_env(InMemoryDB::default(), config.evm_env(&header).unwrap());
                let precompile = evm.inner.precompiles.get(&address).unwrap();
                let output = precompile
                    .call(PrecompileInput {
                        data,
                        gas: cost + 17,
                        reservoir: 0,
                        caller: Address::ZERO,
                        value: U256::ZERO,
                        is_static: false,
                        target_address: address,
                        bytecode_address: address,
                        internals: EvmInternals::from_context(&mut evm.inner.ctx),
                    })
                    .unwrap();
                assert!(output.is_success());
                assert_eq!(output.bytes.as_ref(), expected);
                assert_eq!(output.gas_used, cost);
            }
        }
    }
}
