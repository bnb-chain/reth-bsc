use super::*;

#[test]
fn amsterdam_slot_and_bal_build_import_round_trip() {
    use alloy_consensus::{TxLegacy, EMPTY_OMMER_ROOT_HASH};
    use alloy_primitives::{TxKind, U256};
    use reth_bsc::{
        consensus::parlia::util::calculate_difficulty,
        node::{
            evm::config::{BscEvmConfig, BscExecutionMode, BscNextBlockEnvAttributes},
            miner::{signer::sign_system_transaction, util::finalize_new_header},
            BscNode,
        },
    };
    use reth_evm::{
        execute::{BlockBuilder, BlockBuilderOutcome, BlockExecutionOutput, Executor},
        ConfigureEvm, NextBlockEnvAttributes,
    };
    use reth_primitives_traits::{RecoveredBlock, SignerRecoverable};
    use reth_provider::{
        test_utils::create_test_provider_factory_with_node_types, BlockWriter, DBProvider,
        DatabaseProviderFactory, ExecutionOutcome, HistoryWriter, OriginalValuesKnown,
        StateWriteConfig, StateWriter, StaticFileProviderFactory, StaticFileWriter,
    };
    use reth_revm::{database::StateProviderDatabase, db::State};

    let mut chain_spec = (*jenner_lane_chain_spec()).clone();
    chain_spec
        .inner
        .hardforks
        .insert(reth_bsc::hardforks::bsc::BscHardfork::Amsterdam, ForkCondition::Timestamp(9));
    let chain_spec = Arc::new(chain_spec);
    let factory = create_test_provider_factory_with_node_types::<BscNode>(chain_spec.clone());
    init_genesis(&factory).expect("init genesis");
    publish_env(chain_spec.clone());

    let parlia = Arc::new(Parlia::new(chain_spec.clone(), 200));
    let snapshot_provider =
        reth_bsc::shared::get_snapshot_provider().cloned().expect("snapshot provider");
    let evm_config = BscEvmConfig::new(chain_spec.clone());

    let mut parent =
        SealedHeader::new(chain_spec.genesis_header().clone(), chain_spec.genesis_hash());
    let mut parent_snap = genesis_snapshot(chain_spec.clone());

    let tx = |nonce: u64, gas_limit: u64, value: u64| {
        sign_system_transaction(
            TxLegacy {
                chain_id: None,
                nonce,
                gas_price: 1,
                gas_limit,
                to: TxKind::Call(alloy_primitives::Address::random()),
                value: U256::from(value),
                input: Default::default(),
            }
            .into(),
        )
        .expect("sign tx")
        .try_into_recovered()
        .expect("recover")
    };
    let (payment, general) = (1u64, 0u64);

    let payments_per_block = [0usize, 0, 1, 1];

    for (i, &payments) in payments_per_block.iter().enumerate() {
        let number = i as u64 + 1;
        let timestamp = parent.timestamp + 3;

        let (block, output, hashed_state, built_bal) = {
            let provider = factory.database_provider_rw().unwrap();
            let state_provider = provider.latest();
            let mut db = State::builder()
                .with_database(StateProviderDatabase::new(EvmStateProviderAdapter(&state_provider)))
                .with_bundle_update()
                .build();
            let diff = calculate_difficulty(&parent_snap, *TEST_VALIDATOR);
            let attrs = BscNextBlockEnvAttributes {
                inner: NextBlockEnvAttributes {
                    timestamp,
                    suggested_fee_recipient: *TEST_VALIDATOR,
                    prev_randao: diff.into(),
                    gas_limit: parent.gas_limit,
                    parent_beacon_block_root: None,
                    withdrawals: None,
                    extra_data: alloy_primitives::Bytes::from(vec![0u8; 32]),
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
            let mut builder = evm_config
                .builder_for_next_block(&mut db, &parent, attrs)
                .unwrap_or_else(|e| panic!("builder for block {number}: {e:?}"));
            builder.apply_pre_execution_changes().expect("pre-exec");
            let start_nonce =
                reth_provider::AccountReader::basic_account(&state_provider, &TEST_VALIDATOR)
                    .expect("read validator account")
                    .map_or(0, |a| a.nonce);
            for nonce in start_nonce..start_nonce + payments as u64 {
                builder
                    .execute_transaction(tx(nonce, 1_000_000, payment))
                    .unwrap_or_else(|e| panic!("execute payment in block {number}: {e:?}"));
            }
            if number > 2 {
                const BAND: u64 = 8_000_000;
                let nonce = start_nonce + payments as u64;
                let refused = builder
                    .execute_transaction(tx(nonce, BAND, general))
                    .expect_err("a general tx that would eat the reservation must be refused");
                assert!(
                    format!("{refused:?}").contains("CallerGasLimitMoreThanBlock"),
                    "expected the lane's own drop, got {refused:?}"
                );
                builder
                    .execute_transaction(tx(nonce, BAND, payment))
                    .expect("the same gas limit on the payment side must still be admitted");
            }
            let BlockBuilderOutcome {
                execution_result,
                block,
                hashed_state,
                block_access_list,
                ..
            } = builder.finish(&state_provider, None).expect("finish");
            let senders = block.senders().to_vec();
            let mut plain = block.sealed_block().clone_block();
            finalize_new_header(
                parlia.clone(),
                &parent_snap,
                &parent,
                &mut plain.header,
                &snapshot_provider,
                timestamp * 1000,
                None,
            )
            .expect("finalize");
            let out = BlockExecutionOutput { state: db.take_bundle(), result: execution_result };
            (RecoveredBlock::new_unhashed(plain, senders), out, hashed_state, block_access_list)
        };

        let header = block.header().clone();
        assert_eq!(header.number, number);
        assert_eq!(header.ommers_hash, EMPTY_OMMER_ROOT_HASH, "block {number} ommers_hash");

        assert_eq!(header.slot_number, (number >= 3).then_some(number));
        assert_eq!(header.block_access_list_hash, built_bal.as_ref().map(|bal| bal.hash()));
        assert_eq!(built_bal.is_some(), number >= 3);

        let sealed = SealedHeader::new(header.clone(), header.hash_slow());
        shared_header_provider().add_header(sealed.hash(), header.clone());
        let mut snap = parent_snap.clone();
        snap.block_number = number;
        snap.block_hash = sealed.hash();
        snapshot_provider.insert(snap.clone());

        {
            let provider = factory.database_provider_rw().unwrap();
            let state_provider = provider.latest();
            let mut executor = evm_config.batch_executor(StateProviderDatabase::new(
                EvmStateProviderAdapter(&state_provider),
            ));
            let result = executor
                .execute_one(&block)
                .unwrap_or_else(|e| panic!("re-import of block {number} rejected: {e:?}"));
            let imported_bal = executor.take_bal();
            let imported_hash = imported_bal
                .as_ref()
                .map(|bal| alloy_eips::eip7928::compute_block_access_list_hash(bal));
            assert_eq!(header.block_access_list_hash, imported_hash, "block {number} BAL");
            assert_eq!(result, output.result, "block {number} execution");
            let consensus = reth_bsc::node::consensus::BscConsensus::new(chain_spec.clone());
            use reth_consensus::FullConsensus;
            consensus
                .validate_block_post_execution(&block, &result, None, imported_hash)
                .expect("execution commitments");
            if number >= 3 {
                assert!(consensus
                    .validate_block_post_execution(&block, &result, None, None)
                    .is_err());
                assert!(consensus
                    .validate_block_post_execution(
                        &block,
                        &result,
                        None,
                        Some(B256::repeat_byte(0xff)),
                    )
                    .is_err());
            }
            let mut imported_state = executor.into_state();
            let bundle = imported_state.take_bundle();
            use reth_provider::{HashedPostStateProvider, StateRootProvider};
            let hashed = state_provider.hashed_post_state(&bundle).unwrap();
            assert_eq!(
                state_provider.state_root(hashed).unwrap(),
                header.state_root,
                "block {number} re-executed state root",
            );
        }

        {
            let provider = factory.database_provider_rw().unwrap();
            provider.insert_block(&block).expect("insert block");
            provider
                .write_state(
                    &ExecutionOutcome::single(number, output),
                    OriginalValuesKnown::Yes,
                    StateWriteConfig::default(),
                )
                .expect("write state");
            provider.write_hashed_state(&hashed_state.into_sorted()).expect("write hashed state");
            provider.update_history_indices(number..=number).expect("history indices");
            provider.static_file_provider().commit().expect("static file commit");
            provider.commit().expect("commit");
        }

        parent = sealed;
        parent_snap = snap;
    }
}
