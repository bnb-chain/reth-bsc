use super::config::{BscEvmConfig, BscNextBlockEnvAttributes};
use crate::{
    chainspec::parser::{chain_value_parser, parse_genesis_json},
    consensus::parlia::{
        util::{encode_header_with_chain_id, hash_with_chain_id},
        validation::validate_amsterdam_fields,
    },
    evm::transaction::BscTxEnv,
    hardforks::{bsc::BscHardfork, BscHardforks},
};
use alloy_consensus::Header;
use alloy_primitives::{Address, Bytes, B256, U256};
use reth_evm::{ConfigureEvm, Evm};
use reth_primitives_traits::SealedHeader;
use reth_rpc_eth_api::helpers::pending_block::BuildPendingEnv;
use revm::{
    context::TxEnv,
    database::InMemoryDB,
    state::{AccountInfo, Bytecode},
};

fn spec(extra: &str) -> std::sync::Arc<crate::chainspec::BscChainSpec> {
    parse_genesis_json(&format!(
        r#"{{
            "config": {{
                "chainId": 714,
                "berlinBlock": 0,
                "londonBlock": 0,
                "shanghaiTime": 0,
                "keplerTime": 0,
                "cancunTime": 0,
                "pragueTime": 0,
                "osakaTime": 0,
                "jennerTime": 0{extra}
            }},
            "difficulty": "0x1",
            "gasLimit": "0x2625a00",
            "alloc": {{}}
        }}"#
    ))
    .unwrap()
}

#[test]
fn amsterdam_activation_is_opt_in_and_timestamp_inclusive() {
    for extra in ["", r#", "amsterdamTime": null"#] {
        assert!(!spec(extra).is_amsterdam_active_at_block_and_timestamp(1, u64::MAX));
    }
    for chain in ["bsc", "bsc-testnet", "bsc-qanet", "local"] {
        let chain = chain_value_parser(chain).unwrap();
        assert!(!chain.is_amsterdam_active_at_block_and_timestamp(u64::MAX, u64::MAX));
    }
    let chain = spec(r#", "amsterdamTime": 100"#);
    assert_eq!(chain.amsterdam_slot_number(7, 99), None);
    assert_eq!(chain.amsterdam_slot_number(7, 100), Some(7));
    assert_eq!(chain.amsterdam_slot_number(7, 101), Some(7));
    assert!(chain.is_amsterdam_transition_at_timestamp(7, 100, 99));
    assert!(!chain.is_amsterdam_transition_at_timestamp(7, 99, 98));
    assert!(!chain.is_amsterdam_transition_at_timestamp(8, 101, 100));
    assert_eq!(spec(r#", "amsterdamTime": 0"#).amsterdam_slot_number(0, 0), Some(0));
    let mut chain = (*chain).clone();
    chain
        .inner
        .hardforks
        .insert(reth_chainspec::EthereumHardfork::London, reth_chainspec::ForkCondition::Block(10));
    assert_eq!(chain.amsterdam_slot_number(9, 100), None);
    assert_eq!(chain.amsterdam_slot_number(10, 100), Some(10));
}

#[test]
fn amsterdam_slotnum_reads_current_header_and_next_block_number() {
    let config = BscEvmConfig::new(spec(r#", "amsterdamTime": 100"#));
    let caller = Address::repeat_byte(0x11);
    let contract = Address::repeat_byte(0x22);
    for (number, timestamp, slot) in [(7, 99, None), (8, 100, Some(8)), (9, 101, Some(9))] {
        let header = Header {
            number,
            timestamp,
            slot_number: slot,
            gas_limit: 40_000_000,
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            ..Default::default()
        };
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo { balance: U256::from(1_000_000_000u64), ..Default::default() },
        );
        db.insert_account_info(
            contract,
            AccountInfo::default().with_code(Bytecode::new_raw(Bytes::from_static(&[
                0x4b, 0x60, 0, 0x52, 0x60, 32, 0x60, 0, 0xf3,
            ]))),
        );
        let mut evm = config.evm_for_block(db, &header).unwrap();
        let tx = BscTxEnv::new(
            TxEnv::builder()
                .caller(caller)
                .to(contract)
                .chain_id(Some(714))
                .gas_limit(100_000)
                .gas_price(1)
                .build()
                .unwrap(),
        );
        let output = evm.transact(tx).unwrap();
        assert_eq!(output.result.is_success(), slot.is_some());
        if let Some(slot) = slot {
            assert_eq!(U256::from_be_slice(output.result.output().unwrap()), U256::from(slot));
        }
        let parent = SealedHeader::seal_slow(header);
        let mut attributes = BscNextBlockEnvAttributes::build_pending_env(&parent, None);
        attributes.inner.timestamp = timestamp + 1;
        attributes.inner.slot_number = Some(123456);
        let next = config.next_evm_env(&parent, &attributes).unwrap();
        assert_eq!(next.block_env.inner.slot_num, number + 1);
        let ctx = config.context_for_next_block(&parent, attributes).unwrap();
        assert_eq!(ctx.base.slot_number, Some(number + 1));
    }
    let invalid =
        Header { number: 8, timestamp: 100, slot_number: Some(123), ..Default::default() };
    assert_eq!(config.evm_env(&invalid).unwrap().block_env.inner.slot_num, 123);
}

#[test]
fn amsterdam_header_field_presence_value_and_error_order() {
    let header = Header { number: 7, ..Default::default() };
    let validate =
        |header, active| validate_amsterdam_fields(&SealedHeader::seal_slow(header), active);
    assert!(validate(header.clone(), false).is_ok());
    assert!(validate(header.clone(), true)
        .unwrap_err()
        .to_string()
        .contains("nil BlockAccessListHash"));
    let mut header = Header { block_access_list_hash: Some(B256::ZERO), ..header };
    assert!(validate(header.clone(), true).unwrap_err().to_string().contains("nil SlotNumber"));
    header.slot_number = Some(8);
    assert!(validate(header.clone(), true).unwrap_err().to_string().contains("have 8, want 7"));
    header.slot_number = Some(7);
    assert!(validate(header.clone(), true).is_ok());
    assert!(validate(header, false)
        .unwrap_err()
        .to_string()
        .contains("invalid BlockAccessListHash"));
}

#[test]
fn amsterdam_signature_rlp_appends_bal_then_slot() {
    use alloy_rlp::{Decodable, Encodable};
    for beacon_root in [None, Some(B256::ZERO)] {
        for slot in [0, 7, 128, u64::MAX] {
            let base = Header {
                extra_data: vec![0; 97].into(),
                parent_beacon_block_root: beacon_root,
                requests_hash: Some(B256::repeat_byte(2)),
                ..Default::default()
            };
            let mut original = Vec::new();
            encode_header_with_chain_id(&base, &mut original, 714);
            let mut payload = original.as_slice();
            alloy_rlp::Header::decode(&mut payload).unwrap();
            let mut expected = payload.to_vec();
            let hash = B256::repeat_byte(3);
            hash.encode(&mut expected);
            slot.encode(&mut expected);
            let header = Header {
                block_access_list_hash: Some(hash),
                slot_number: Some(slot),
                ..base.clone()
            };
            let mut encoded = Vec::new();
            encode_header_with_chain_id(&header, &mut encoded, 714);
            let mut actual = encoded.as_slice();
            let rlp = alloy_rlp::Header::decode(&mut actual).unwrap();
            assert_eq!(rlp.payload_length, actual.len());
            assert_eq!(actual, expected);
            assert_ne!(hash_with_chain_id(&base, 714), hash_with_chain_id(&header, 714));
            let mut tail = &actual[actual.len() - hash.length() - slot.length()..];
            assert_eq!(B256::decode(&mut tail).unwrap(), hash);
            assert_eq!(u64::decode(&mut tail).unwrap(), slot);
            assert!(tail.is_empty());
        }
    }
}

#[test]
fn amsterdam_backward_env_override_disables_new_gas_rules() {
    let config = BscEvmConfig::new(spec(r#", "amsterdamTime": 100"#));
    let mut env = config
        .evm_env(&Header { number: 8, timestamp: 100, slot_number: Some(8), ..Default::default() })
        .unwrap();
    assert_eq!(env.cfg_env.spec, BscHardfork::Amsterdam);
    env.block_env.inner.timestamp = U256::from(99);
    let env = config.with_block_rules(env);
    assert!(!env.cfg_env.enable_amsterdam_eip8037);
    assert!(!env.cfg_env.enable_amsterdam_eip2780);
    assert_eq!(env.block_env.inner.slot_num, 0);
}

#[test]
fn amsterdam_seal_hash_matches_go_bsc_vectors() {
    let vectors = [
        "14e422fdce8d30176a85247853f1e1a74553c3dea2fd11bb95505d455c4c2c44",
        "bce8dc48c303b89e0126912fbfcb1d1bf47f25add88a47f8c6af3584ad4b5eaf",
        "6d64c781be92c121209477e0081479d52fa1e2d294c0170a461ae8e316a037c7",
        "7bc702d62732e101a7b03450155c8eafdb5f14bbb2adb7c07179a405b5cc9f81",
        "012c7d2bdc45300f34bd9ba50a6d7f93984f0ea3a5a6167f8d42a0d3c471251e",
        "b34705010cbcddfcbe92d99e74fa9fe0c554e0cb053581ec38dc5d05ece3095f",
        "a08cb31591874a538f05400b17030cf31ddd3a39d7266cdcd6ac97a07ada1358",
        "c28f48a7e058e5245762b1d7808ee3cd4f650595ff0c9ff566611e4c2384ef0d",
    ];
    let mut vectors = vectors.into_iter();
    for parent_beacon_block_root in [None, Some(B256::ZERO)] {
        for slot in [0, 7, 128, u64::MAX] {
            let header = Header {
                number: 7,
                timestamp: 100,
                gas_limit: 30_000_000,
                ommers_hash: B256::ZERO,
                state_root: B256::ZERO,
                transactions_root: B256::ZERO,
                receipts_root: B256::ZERO,
                extra_data: vec![0; 97].into(),
                parent_beacon_block_root,
                base_fee_per_gas: Some(0),
                withdrawals_root: Some(B256::ZERO),
                blob_gas_used: Some(0),
                excess_blob_gas: Some(0),
                requests_hash: Some(B256::repeat_byte(2)),
                block_access_list_hash: Some(B256::repeat_byte(3)),
                slot_number: Some(slot),
                ..Default::default()
            };
            assert_eq!(
                hash_with_chain_id(&header, 714),
                vectors.next().unwrap().parse::<B256>().unwrap(),
            );
        }
    }
}

#[test]
fn amsterdam_unused_state_reservoir_is_not_collected_as_fees() {
    let config = BscEvmConfig::new(spec(r#", "amsterdamTime": 0"#));
    let caller = Address::repeat_byte(0x11);
    let recipient = Address::repeat_byte(0x22);
    let balance = U256::from(1_000_000_000u64);
    let mut db = InMemoryDB::default();
    db.insert_account_info(caller, AccountInfo { balance, ..Default::default() });
    let header = Header {
        number: 7,
        slot_number: Some(7),
        gas_limit: u64::from(u32::MAX) + 100_000,
        excess_blob_gas: Some(0),
        blob_gas_used: Some(0),
        ..Default::default()
    };
    let mut evm = config.evm_for_block(db, &header).unwrap();
    let make_tx = |gas_limit| {
        BscTxEnv::new(
            TxEnv::builder()
                .caller(caller)
                .to(recipient)
                .chain_id(Some(714))
                .gas_limit(gas_limit)
                .gas_price(1)
                .value(U256::from(1))
                .build()
                .unwrap(),
        )
    };
    let err = evm.transact(make_tx(u64::from(u32::MAX) + 1)).unwrap_err();
    assert!(format!("{err:?}").contains("TxGasLimitGreaterThanCap"));
    let output = evm.transact(make_tx(20_000_000)).unwrap();
    assert!(output.result.is_success());
    let fee = output.state[&crate::consensus::SYSTEM_ADDRESS].info.balance;
    assert_eq!(fee, U256::from(output.result.tx_gas_used()));
    assert_eq!(
        output.state[&caller].info.balance + output.state[&recipient].info.balance + fee,
        balance,
    );
}
