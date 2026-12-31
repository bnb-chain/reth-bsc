//! Unit tests for validator pre-execution functionality.

#[cfg(test)]
mod tests {
    use crate::{
        consensus::parlia::{
            header_verifier::validate_attestation_source_target_order, vote::VoteAddress,
        },
        node::evm::pre_execution::{TURN_LENGTH_CACHE, VALIDATOR_CACHE},
    };
    use alloy_primitives::{Address, B256};

    #[test]
    fn attestation_source_must_be_lower_than_target() {
        use crate::node::evm::error::BscBlockValidationError;

        assert!(validate_attestation_source_target_order(99, 100).is_ok());

        for (source, target) in [(99, 99), (99, 98)] {
            let error = validate_attestation_source_target_order(source, target)
                .expect_err("equal or reversed source/target must be rejected");
            assert!(matches!(error, BscBlockValidationError::InvalidAttestationSourceTargetOrder));
            assert_eq!(
                error.to_string(),
                "invalid attestation, SourceNumber not lower than TargetNumber"
            );
        }
    }

    /// Multi-block `eth_simulateV1` parent resolution (regression for bnb-chain/reth#194).
    /// A simulated block must be resolvable by hash for the next block's parent lookup,
    /// and hash-only seeding must not touch the canonical block-number index.
    #[test]
    fn test_simulated_block_parent_resolvable_by_hash_only() {
        use crate::node::evm::util::{insert_header_to_cache_hash_only, HEADER_CACHE_READER};
        use alloy_consensus::Header;

        // High block number so it can't collide with a real cached/provider header.
        let simulated_block_1 =
            Header { number: 99_000_000, gas_limit: 140_000_000, ..Default::default() };
        let block_1_hash = simulated_block_1.hash_slow();

        // Unseeded: invisible to the reader (the None that aborts block 2 today).
        assert!(HEADER_CACHE_READER.lock().unwrap().cached_header_by_hash(&block_1_hash).is_none());

        // Seed by hash, as BscBlockBuilder does before block 2 pre-executes.
        insert_header_to_cache_hash_only(simulated_block_1.clone(), block_1_hash);

        let resolved = HEADER_CACHE_READER.lock().unwrap().cached_header_by_hash(&block_1_hash);
        assert_eq!(resolved.map(|h| h.number), Some(simulated_block_1.number));

        // Hash-only seeding must leave the canonical block-number index untouched.
        let by_number =
            HEADER_CACHE_READER.lock().unwrap().cached_header_by_number(simulated_block_1.number);
        assert!(by_number.is_none());
    }

    /// Test validator cache basic operations
    #[test]
    fn test_validator_cache_insert_and_get() {
        let block_hash = B256::random();
        let validator1 = Address::random();
        let validator2 = Address::random();
        let validators = vec![validator1, validator2];

        let vote_addr1 = VoteAddress::random();
        let vote_addr2 = VoteAddress::random();
        let vote_addrs = vec![vote_addr1, vote_addr2];

        // Insert into cache
        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            cache.insert(block_hash, (validators.clone(), vote_addrs.clone()));
        }

        // Retrieve and verify
        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            let result = cache.get(&block_hash);
            assert!(result.is_some());

            let (cached_validators, cached_vote_addrs) = result.unwrap();
            assert_eq!(cached_validators.len(), 2);
            assert_eq!(cached_vote_addrs.len(), 2);
            assert_eq!(cached_validators[0], validator1);
            assert_eq!(cached_validators[1], validator2);
        }
    }

    /// Test validator cache with empty vectors
    #[test]
    fn test_validator_cache_empty_vectors() {
        let block_hash = B256::random();
        let validators: Vec<Address> = vec![];
        let vote_addrs: Vec<VoteAddress> = vec![];

        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            cache.insert(block_hash, (validators.clone(), vote_addrs.clone()));
        }

        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            let result = cache.get(&block_hash);
            assert!(result.is_some());

            let (cached_validators, cached_vote_addrs) = result.unwrap();
            assert_eq!(cached_validators.len(), 0);
            assert_eq!(cached_vote_addrs.len(), 0);
        }
    }

    /// Test validator cache miss
    #[test]
    fn test_validator_cache_miss() {
        let block_hash = B256::random();

        let mut cache = VALIDATOR_CACHE.lock().unwrap();
        let result = cache.get(&block_hash);
        assert!(result.is_none());
    }

    /// Test validator cache with multiple different block hashes
    #[test]
    fn test_validator_cache_multiple_blocks() {
        let mut block_data = vec![];

        // Create test data
        for _ in 0..5 {
            let block_hash = B256::random();
            let validators = vec![Address::random(), Address::random()];
            let vote_addrs = vec![VoteAddress::random(), VoteAddress::random()];
            block_data.push((block_hash, validators, vote_addrs));
        }

        // Insert all
        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            for (hash, validators, vote_addrs) in &block_data {
                cache.insert(*hash, (validators.clone(), vote_addrs.clone()));
            }
        }

        // Verify all
        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            for (hash, expected_validators, expected_vote_addrs) in &block_data {
                let result = cache.get(hash);
                assert!(result.is_some());

                let (validators, vote_addrs) = result.unwrap();
                assert_eq!(validators.len(), expected_validators.len());
                assert_eq!(vote_addrs.len(), expected_vote_addrs.len());
            }
        }
    }

    /// Test validator cache overwrite
    #[test]
    fn test_validator_cache_overwrite() {
        let block_hash = B256::random();

        // First insert
        let validators1 = vec![Address::random()];
        let vote_addrs1 = vec![VoteAddress::random()];

        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            cache.insert(block_hash, (validators1.clone(), vote_addrs1.clone()));
        }

        // Second insert (overwrite)
        let validators2 = vec![Address::random(), Address::random()];
        let vote_addrs2 = vec![VoteAddress::random(), VoteAddress::random()];

        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            cache.insert(block_hash, (validators2.clone(), vote_addrs2.clone()));
        }

        // Verify second data is retrieved
        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            let result = cache.get(&block_hash);
            assert!(result.is_some());

            let (validators, vote_addrs) = result.unwrap();
            assert_eq!(validators.len(), 2);
            assert_eq!(vote_addrs.len(), 2);
        }
    }

    /// Test turn length cache basic operations
    #[test]
    fn test_turn_length_cache_insert_and_get() {
        let block_hash = B256::random();
        let turn_length: u8 = 16;

        // Insert
        {
            let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
            cache.insert(block_hash, turn_length);
        }

        // Retrieve
        {
            let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
            let result = cache.get(&block_hash);
            assert!(result.is_some());
            assert_eq!(*result.unwrap(), turn_length);
        }
    }

    /// Test turn length cache with different values
    #[test]
    fn test_turn_length_cache_different_values() {
        let test_cases = vec![
            (B256::random(), 1u8),
            (B256::random(), 8u8),
            (B256::random(), 16u8),
            (B256::random(), 32u8),
        ];

        // Insert all
        {
            let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
            for (hash, length) in &test_cases {
                cache.insert(*hash, *length);
            }
        }

        // Verify all
        {
            let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
            for (hash, expected_length) in &test_cases {
                let result = cache.get(hash);
                assert!(result.is_some());
                assert_eq!(*result.unwrap(), *expected_length);
            }
        }
    }

    /// Test turn length cache miss
    #[test]
    fn test_turn_length_cache_miss() {
        let block_hash = B256::random();

        let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
        let result = cache.get(&block_hash);
        assert!(result.is_none());
    }

    /// Test turn length cache overwrite
    #[test]
    fn test_turn_length_cache_overwrite() {
        let block_hash = B256::random();

        // First insert
        {
            let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
            cache.insert(block_hash, 8);
        }

        // Second insert (overwrite)
        {
            let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
            cache.insert(block_hash, 16);
        }

        // Verify second value
        {
            let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
            let result = cache.get(&block_hash);
            assert!(result.is_some());
            assert_eq!(*result.unwrap(), 16);
        }
    }

    /// Test validator cache with large validator set
    #[test]
    fn test_validator_cache_large_set() {
        let block_hash = B256::random();
        let validators: Vec<Address> = (0..100).map(|_| Address::random()).collect();
        let vote_addrs: Vec<VoteAddress> = (0..100).map(|_| VoteAddress::random()).collect();

        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            cache.insert(block_hash, (validators.clone(), vote_addrs.clone()));
        }

        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            let result = cache.get(&block_hash);
            assert!(result.is_some());

            let (cached_validators, cached_vote_addrs) = result.unwrap();
            assert_eq!(cached_validators.len(), 100);
            assert_eq!(cached_vote_addrs.len(), 100);
        }
    }

    /// Test validator cache with single validator
    #[test]
    fn test_validator_cache_single_validator() {
        let block_hash = B256::random();
        let validators = vec![Address::random()];
        let vote_addrs = vec![VoteAddress::random()];

        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            cache.insert(block_hash, (validators.clone(), vote_addrs.clone()));
        }

        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            let result = cache.get(&block_hash);
            assert!(result.is_some());

            let (cached_validators, cached_vote_addrs) = result.unwrap();
            assert_eq!(cached_validators.len(), 1);
            assert_eq!(cached_vote_addrs.len(), 1);
        }
    }

    /// Test concurrent cache access
    #[test]
    fn test_validator_cache_concurrent_access() {
        use std::thread;

        let mut handles = vec![];

        // Spawn multiple threads to insert data
        for i in 0..10 {
            let handle = thread::spawn(move || {
                let block_hash = B256::random();
                let validators = vec![Address::random(); i % 5 + 1];
                let vote_addrs = vec![VoteAddress::random(); i % 5 + 1];

                let mut cache = VALIDATOR_CACHE.lock().unwrap();
                cache.insert(block_hash, (validators.clone(), vote_addrs.clone()));
                block_hash
            });
            handles.push(handle);
        }

        // Wait for all threads
        let mut hashes = vec![];
        for handle in handles {
            let hash = handle.join().unwrap();
            hashes.push(hash);
        }

        // Verify all data is accessible
        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            for hash in hashes {
                let result = cache.get(&hash);
                assert!(result.is_some());
            }
        }
    }

    /// Test turn length cache concurrent access
    #[test]
    fn test_turn_length_cache_concurrent_access() {
        use std::thread;

        let mut handles = vec![];

        for i in 0..10 {
            let handle = thread::spawn(move || {
                let block_hash = B256::random();
                let turn_length = ((i % 4) + 1) as u8 * 8;

                let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
                cache.insert(block_hash, turn_length);
                (block_hash, turn_length)
            });
            handles.push(handle);
        }

        let mut data = vec![];
        for handle in handles {
            let result = handle.join().unwrap();
            data.push(result);
        }

        // Verify all data
        {
            let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
            for (hash, expected_length) in data {
                let result = cache.get(&hash);
                assert!(result.is_some());
                assert_eq!(*result.unwrap(), expected_length);
            }
        }
    }

    /// Test validator cache with mismatched lengths (edge case)
    #[test]
    fn test_validator_cache_mismatched_lengths() {
        let block_hash = B256::random();
        let validators = vec![Address::random(), Address::random(), Address::random()];
        let vote_addrs = vec![VoteAddress::random()]; // Mismatched length

        // Cache allows this, but application logic should validate
        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            cache.insert(block_hash, (validators.clone(), vote_addrs.clone()));
        }

        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            let result = cache.get(&block_hash);
            assert!(result.is_some());

            let (cached_validators, cached_vote_addrs) = result.unwrap();
            assert_eq!(cached_validators.len(), 3);
            assert_eq!(cached_vote_addrs.len(), 1);
        }
    }

    /// Test turn length with boundary values
    #[test]
    fn test_turn_length_boundary_values() {
        let test_cases =
            vec![(B256::random(), 0u8), (B256::random(), 1u8), (B256::random(), 255u8)];

        {
            let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
            for (hash, length) in &test_cases {
                cache.insert(*hash, *length);
            }
        }

        {
            let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
            for (hash, expected_length) in &test_cases {
                let result = cache.get(hash);
                assert!(result.is_some());
                assert_eq!(*result.unwrap(), *expected_length);
            }
        }
    }

    /// Test validator cache clearing behavior (if needed)
    #[test]
    fn test_validator_cache_multiple_operations() {
        let block_hash1 = B256::random();
        let block_hash2 = B256::random();

        // Insert first entry
        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            cache.insert(block_hash1, (vec![Address::random()], vec![VoteAddress::random()]));
        }

        // Insert second entry
        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            cache.insert(block_hash2, (vec![Address::random()], vec![VoteAddress::random()]));
        }

        // Both should be accessible
        {
            let mut cache = VALIDATOR_CACHE.lock().unwrap();
            assert!(cache.get(&block_hash1).is_some());
            assert!(cache.get(&block_hash2).is_some());
        }
    }
}

/// Helper-level regression tests for parent-vs-current validator reads.
#[cfg(test)]
mod parent_block_env {
    use crate::{
        chainspec::{bsc::bsc_mainnet, BscChainSpec},
        consensus::parlia::snapshot::MAXWELL_EPOCH_LENGTH,
        evm::api::BscEvm,
        node::evm::{
            config::{
                evm_env_for_header, BscBlockExecutionCtx, BscExecutionMode, BscExecutionSharedCtx,
            },
            executor::BscBlockExecutor,
            pre_execution::{CallBlockEnv, VALIDATOR_CACHE},
        },
        system_contracts::{SystemContract, VALIDATOR_CONTRACT},
    };
    use alloy_consensus::Header;
    use alloy_evm::eth::EthBlockExecutionCtx;
    use alloy_primitives::{hex, Address, Bytes, U160};
    use reth_ethereum_primitives::Transaction;
    use reth_evm_ethereum::RethReceiptBuilder;
    use revm::{
        bytecode::Bytecode, database::InMemoryDB, inspector::NoOpInspector, state::AccountInfo,
    };
    use std::sync::Arc;

    /// Hard-coded interval used by the mock validator contract below.
    const SHUFFLE_INTERVAL: u64 = 200;

    /// Epoch block used by the fixture.
    const EPOCH_BLOCK: u64 = 115_596_000;

    /// Stand-in for the `ValidatorSet` contract. The returned validator address is
    /// `block.number / 200`, so the decoded set reflects the observed block env.
    ///
    /// ```text
    /// PUSH1 0x40   PUSH1 0x00 MSTORE   head[0] = 0x40   -> address[] at 0x40
    /// PUSH1 0x80   PUSH1 0x20 MSTORE   head[1] = 0x80   -> bytes[]   at 0x80
    /// PUSH1 0x01   PUSH1 0x40 MSTORE   address[].len = 1
    /// PUSH1 0xc8   NUMBER DIV
    ///              PUSH1 0x60 MSTORE   address[0] = NUMBER / 200
    /// PUSH1 0x01   PUSH1 0x80 MSTORE   bytes[].len = 1
    /// PUSH1 0x20   PUSH1 0xa0 MSTORE   bytes[0] data offset = 0x20, relative to 0xa0
    /// PUSH1 0x30   PUSH1 0xc0 MSTORE   bytes[0].len = 48; its 0xe0..0x120 payload stays zero
    /// PUSH2 0x0120 PUSH1 0x00 RETURN
    /// ```
    const WINDOW_REPORTING_VALIDATOR_SET: &[u8] = &hex!(
        "6040600052" // head[0]
        "6080602052" // head[1]
        "6001604052" // address[].len
        "60c84304606052" // address[0] = NUMBER / 200
        "6001608052" // bytes[].len
        "602060a052" // bytes[0] data offset
        "603060c052" // bytes[0].len
        "6101206000f3" // return mem[0x00..0x120]
    );

    /// The address the mock reports for a callee that observed `block_number`.
    fn window_address(block_number: u64) -> Address {
        Address::from(U160::from(block_number / SHUFFLE_INTERVAL))
    }

    fn header_at(number: u64) -> Header {
        Header {
            number,
            timestamp: 1_786_578_821, // real timestamp of EPOCH_BLOCK
            gas_limit: 140_000_000,
            // Cancun is long active at this timestamp, and a Cancun block env without it is
            // rejected outright.
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            ..Default::default()
        }
    }

    /// Provider-backed twin of the executor path.
    mod standalone {
        use super::*;
        use crate::node::evm::pre_execution::validators_at_parent;
        use alloy_primitives::{B256, U256};
        use reth_primitives_traits::{Account, Bytecode as PrimitivesBytecode, SealedHeader};
        use reth_provider::{EvmStateProvider, ProviderResult};

        /// Serves [`WINDOW_REPORTING_VALIDATOR_SET`] as the code of `VALIDATOR_CONTRACT`, or an
        /// empty state when `code` is `None` — i.e. the contract not deployed.
        struct ParentState {
            code: Option<PrimitivesBytecode>,
        }

        impl ParentState {
            fn code_hash(&self) -> B256 {
                self.code.as_ref().map(|c| c.hash_slow()).unwrap_or_default()
            }
        }

        impl EvmStateProvider for ParentState {
            fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
                Ok((self.code.is_some() && *address == VALIDATOR_CONTRACT).then_some(Account {
                    nonce: 0,
                    balance: U256::ZERO,
                    bytecode_hash: Some(self.code_hash()),
                }))
            }

            fn block_hash(&self, _: u64) -> ProviderResult<Option<B256>> {
                Ok(None)
            }

            fn bytecode_by_hash(
                &self,
                code_hash: &B256,
            ) -> ProviderResult<Option<PrimitivesBytecode>> {
                Ok((code_hash == &self.code_hash()).then(|| self.code.clone()).flatten())
            }

            fn storage(&self, _: Address, _: B256) -> ProviderResult<Option<U256>> {
                Ok(None)
            }
        }

        fn parent_state() -> ParentState {
            let code = PrimitivesBytecode(Bytecode::new_raw(Bytes::from_static(
                WINDOW_REPORTING_VALIDATOR_SET,
            )));
            ParentState { code: Some(code) }
        }

        #[test]
        fn observes_the_parent_shuffle_window() {
            let spec = Arc::new(BscChainSpec::from(bsc_mainnet()));
            let parent = SealedHeader::seal_slow(header_at(EPOCH_BLOCK - 1));

            let (set, _) = validators_at_parent(parent_state(), spec, &parent).unwrap();

            assert_eq!(set, vec![window_address(EPOCH_BLOCK - 1)], "must draw from the parent env");
        }

        /// A call to an address with no code succeeds with empty returndata, which the ABI unpack
        /// would `unwrap()`-panic on — inside a payload job or the bid loop, where a panic is
        /// permanent. It must surface as an error instead.
        #[test]
        fn missing_validator_set_contract_errors_rather_than_panicking() {
            let spec = Arc::new(BscChainSpec::from(bsc_mainnet()));
            let parent = SealedHeader::seal_slow(header_at(EPOCH_BLOCK - 1));

            let err = validators_at_parent(ParentState { code: None }, spec, &parent).unwrap_err();
            assert!(err.to_string().contains("no data"), "unexpected error: {err}");
        }
    }

    type TestExecutor = BscBlockExecutor<
        'static,
        BscEvm<InMemoryDB, NoOpInspector>,
        Arc<BscChainSpec>,
        RethReceiptBuilder,
    >;

    /// An executor positioned on `EPOCH_BLOCK`, with the mock installed at `ValidatorSet` and
    /// `parent_header` set as `check_new_block` sets it.
    fn executor() -> TestExecutor {
        executor_over(validator_set_db())
    }

    fn validator_set_db() -> InMemoryDB {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            VALIDATOR_CONTRACT,
            AccountInfo::default()
                .with_code(Bytecode::new_raw(Bytes::from_static(WINDOW_REPORTING_VALIDATOR_SET))),
        );
        db
    }

    fn executor_over<DB: alloy_evm::block::StateDB>(
        db: DB,
    ) -> BscBlockExecutor<'static, BscEvm<DB, NoOpInspector>, Arc<BscChainSpec>, RethReceiptBuilder>
    {
        executor_with_spec(db, Arc::new(BscChainSpec::from(bsc_mainnet())))
    }

    fn executor_with_spec<DB: alloy_evm::block::StateDB>(
        db: DB,
        spec: Arc<BscChainSpec>,
    ) -> BscBlockExecutor<'static, BscEvm<DB, NoOpInspector>, Arc<BscChainSpec>, RethReceiptBuilder>
    {
        let header = header_at(EPOCH_BLOCK);

        let evm =
            BscEvm::new(evm_env_for_header(&spec, &header), db, NoOpInspector {}, false, false);

        let ctx = BscBlockExecutionCtx {
            bal_worker: None,
            base: EthBlockExecutionCtx {
                parent_hash: header.parent_hash,
                parent_beacon_block_root: None,
                ommers: &[],
                withdrawals: None,
                extra_data: Bytes::new(),
                tx_count_hint: None,
                slot_number: None,
            },
            header: Some(header),
            header_hash: None,
            mode: BscExecutionMode::Import,
            validator_cache_sink: None,
            turn_length_sink: None,
            state_root_precomputed_sink: None,
            trie_handle: None,
            state_root_deadline_ms: None,
            build_control: None,
            finish_diagnostics: None,
        };

        let mut executor = BscBlockExecutor::new(
            evm,
            ctx,
            BscExecutionSharedCtx::default(),
            spec.clone(),
            RethReceiptBuilder::default(),
            SystemContract::new(spec),
        );
        executor.inner_ctx.parent_header = Some(header_at(EPOCH_BLOCK - 1));
        executor
    }

    #[test]
    fn amsterdam_system_gas_extends_block_and_receipt_totals_independently() {
        use crate::hardforks::bsc::BscHardfork;
        use alloy_consensus::{TxLegacy, TxReceipt};
        use alloy_evm::block::BlockExecutor;
        use alloy_primitives::{Signature, TxKind, U256};
        use reth_chainspec::ForkCondition;
        use reth_ethereum_primitives::TransactionSigned;
        use reth_primitives_traits::Recovered;

        let mut spec = bsc_mainnet();
        spec.hardforks.insert(BscHardfork::Amsterdam, ForkCondition::Timestamp(0));
        let mut db = InMemoryDB::default();
        let sender = Address::repeat_byte(0xaa);
        db.insert_account_info(
            sender,
            AccountInfo::default().with_balance(U256::from(1_000_000_000)),
        );
        // PUSH1 1, POP, STOP costs five gas. Parlia charges no intrinsic or calldata floor.
        db.insert_account_info(
            VALIDATOR_CONTRACT,
            AccountInfo::default()
                .with_code(Bytecode::new_raw(Bytes::from_static(&[0x60, 1, 0x50, 0]))),
        );
        let mut executor = executor_with_spec(db, Arc::new(BscChainSpec::from(spec)));
        let signed = |tx, signer| {
            Recovered::new_unchecked(
                TransactionSigned::new_unhashed(tx, Signature::test_signature()),
                signer,
            )
        };
        // Creating the recipient consumes both dimensions, so the two totals must differ.
        let transfer = TxLegacy {
            chain_id: Some(56),
            gas_limit: 500_000,
            gas_price: 2,
            to: TxKind::Call(Address::repeat_byte(0xbb)),
            value: U256::from(1),
            ..Default::default()
        };
        let billed =
            executor.execute_transaction(&signed(transfer.into(), sender)).unwrap().tx_gas_used();
        let gas = executor.amsterdam_gas.as_ref().unwrap();
        assert!(gas.execution > 0 && gas.state > 0);
        let user = gas.execution.max(gas.state);
        assert!(billed > user);
        assert_eq!(executor.gas_used, user);
        assert_eq!(executor.receipts()[0].cumulative_gas_used(), billed);

        let coinbase = header_at(EPOCH_BLOCK).beneficiary;
        let deposit = executor.system_contracts.distribute_to_validator(coinbase, 0);
        executor.execute_transaction(&signed(deposit.clone(), coinbase)).unwrap();
        assert_eq!(executor.receipts().len(), 1);
        executor.transact_system_tx(deposit, coinbase).unwrap();
        assert_eq!(executor.amsterdam_gas.as_ref().unwrap().used(), user);
        assert_eq!(executor.gas_used, user + 5);
        assert_eq!(executor.receipts().len(), 2);
        assert_eq!(executor.receipts()[1].cumulative_gas_used(), billed + 5);
    }

    fn touched(address: Address) -> revm::state::EvmState {
        let mut account = revm::state::Account::from(revm::state::AccountInfo::default());
        account.mark_touch();
        revm::state::EvmState::from_iter([(address, account)])
    }

    #[test]
    fn lane_config_is_inherited_until_the_contract_changes() {
        use crate::consensus::payment_lane::{
            meta::{cache_get, LaneMeta},
            state::LaneState,
            Budget, PAYMENT_LANE_CONTRACT,
        };
        use alloy_evm::Evm as _;
        use alloy_primitives::{B256, U256};
        use revm::state::{Account, EvmState, EvmStorageSlot};

        let code = Bytecode::new_raw(Bytes::from_static(&[0x00]));
        let deployed = AccountInfo::default().with_code(code);
        let mut executor = executor();
        executor.evm.db_mut().insert_account_info(PAYMENT_LANE_CONTRACT, deployed.clone());
        executor.lane = LaneState::for_test(
            LaneMeta { ratio: 500, listed: Default::default() },
            Budget::default(),
            30_000_000,
        );

        let shape = |info: AccountInfo, slot: Option<EvmStorageSlot>| {
            let mut account = Account::from(info);
            account.mark_touch();
            account.storage.extend(slot.map(|slot| (U256::ZERO, slot)));
            EvmState::from_iter([(PAYMENT_LANE_CONTRACT, account)])
        };
        let mut inherits = |tag: u8, states: Vec<EvmState>| {
            executor.lane_contract_changed = false;
            executor.ctx.header_hash = Some(B256::repeat_byte(tag));
            for state in states {
                executor.commit_state(state);
            }
            executor.verify_payment_lane(0).expect("an empty block cannot violate");
            cache_get(B256::repeat_byte(tag)).is_some()
        };

        assert!(inherits(0x11, vec![touched(Address::repeat_byte(0xaa))]), "an unrelated account");
        assert!(
            inherits(
                0x22,
                vec![shape(
                    deployed.clone(),
                    Some(EvmStorageSlot::new(U256::ZERO, revm::state::TransactionId::ZERO))
                )]
            ),
            "a getter transaction: touched, slots read but unchanged"
        );
        assert!(
            !inherits(
                0x33,
                vec![
                    shape(
                        deployed.clone(),
                        Some(EvmStorageSlot::new_changed(
                            U256::ZERO,
                            U256::from(1),
                            revm::state::TransactionId::ZERO
                        )),
                    ),
                    shape(
                        deployed,
                        Some(EvmStorageSlot::new(U256::from(1), revm::state::TransactionId::ZERO))
                    ),
                ]
            ),
            "a getter after a governance write must not restore inheritance"
        );
        assert!(
            !inherits(
                0x44,
                vec![shape(AccountInfo::default().with_code_hash(B256::repeat_byte(0xcd)), None)]
            ),
            "a code replacement, which changes what the getters mean"
        );
    }

    /// The miner's inheritance in `finalize_payload` skips on any bundle entry for the lane
    /// contract, so loading the config must not leave one.
    #[test]
    fn lane_getters_leave_no_bundle_record() {
        use crate::consensus::payment_lane::{LaneParentState, PAYMENT_LANE_CONTRACT};
        use alloy_evm::Evm as _;
        use revm::database::{states::bundle_state::BundleRetention, State};

        let mut db = validator_set_db();
        // PUSH1 0x20 PUSH1 0x00 RETURN: one zero word.
        db.insert_account_info(
            PAYMENT_LANE_CONTRACT,
            AccountInfo::default()
                .with_code(Bytecode::new_raw(Bytes::from_static(&hex!("60206000f3")))),
        );
        let state = State::builder().with_database(db).with_bundle_update().build();
        let mut executor = executor_over(state);

        let ret = executor
            .call_lane_getter(PAYMENT_LANE_CONTRACT, Bytes::new())
            .expect("the getter returns a word");
        assert_eq!(ret.len(), 32);

        let db = executor.evm.db_mut();
        db.merge_transitions(BundleRetention::Reverts);
        assert!(db.take_bundle().account(&PAYMENT_LANE_CONTRACT).is_none());
    }

    #[test]
    fn lane_meta_refuses_to_read_a_mutated_state() {
        use crate::consensus::payment_lane::state::LaneState;
        use alloy_primitives::B256;

        let mut executor = executor();
        executor.db_at_parent_state = false;

        let err = LaneState::resolve(&mut executor, B256::repeat_byte(0x33), 30_000_000)
            .expect_err("must refuse");
        assert!(
            err.to_string().contains("after this block mutated state"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn payment_lane_diagnostics_use_independent_amsterdam_maxima() {
        use crate::consensus::payment_lane::{meta::LaneMeta, state::LaneState, Budget, LaneType};

        let mut executor = executor();
        executor.lane = LaneState::for_test(
            LaneMeta { ratio: 500, listed: Default::default() },
            Budget { payment_lane_quota: 10, payment_lane_used: 16 },
            200,
        );
        assert_eq!(executor.payment_lane_usage(), (16, 0));

        // Billed receipt gas must not hide a reservation in either dimension.
        for (execution, state, expected) in
            [(4, 12, (12, 6)), (12, 4, (12, 6)), (3, 7, (7, 7)), (10, 12, (12, 0))]
        {
            let gas = executor.amsterdam_gas.insert(Default::default());
            gas.record(execution, state, LaneType::PaymentLane).unwrap();
            gas.record(20, 30, LaneType::GeneralLane).unwrap();
            assert_eq!(executor.payment_lane_usage(), expected);
        }
    }

    #[test]
    fn a_pool_transaction_may_not_eat_the_idle_payment_lane() {
        use crate::{
            consensus::payment_lane::{meta::LaneMeta, state::LaneState, Budget},
            node::evm::LaneAdmission,
        };
        use alloy_consensus::TxLegacy;
        use alloy_primitives::{Signature, TxKind, U256};
        use reth_ethereum_primitives::TransactionSigned;
        use reth_primitives_traits::Recovered;

        let listed = Address::repeat_byte(0x2a);
        let pool_tx = |to: Address, value: u64, gas_limit: u64| {
            let tx = TxLegacy {
                to: TxKind::Call(to),
                value: U256::from(value),
                gas_limit,
                ..Default::default()
            };
            let signed = TransactionSigned::new_unhashed(
                tx.into(),
                Signature::new(U256::ZERO, U256::ZERO, false),
            );
            Recovered::new_unchecked(signed, Address::repeat_byte(0x99))
        };

        let mut executor = executor();
        executor.lane = LaneState::for_test(
            LaneMeta { ratio: 500, listed: Arc::new([listed].into_iter().collect()) },
            Budget { payment_lane_quota: 1_500_000, payment_lane_used: 21_000 },
            30_000_000,
        );

        // 1_479_000 remains reserved, leaving 96_000 for general traffic.
        let shared = 1_575_000;
        let general = |gas| pool_tx(Address::repeat_byte(0x11), 0, gas);
        assert!(executor.lane_admits_pool_tx(&general(96_000), shared.into()).unwrap());
        assert!(!executor.lane_admits_pool_tx(&general(96_001), shared.into()).unwrap());

        assert!(executor.lane_admits_pool_tx(&pool_tx(listed, 1, shared), shared.into()).unwrap());
    }

    /// `Parent` reads the parent env; `Current` reads the current env.
    #[test]
    fn parent_env_call_observes_the_parent_shuffle_window() {
        assert_ne!(
            window_address(EPOCH_BLOCK - 1),
            window_address(EPOCH_BLOCK),
            "fixture is useless unless the two windows differ"
        );

        let mut executor = executor();

        let (validators, _) = executor
            .get_current_validators(EPOCH_BLOCK - 1, CallBlockEnv::Parent)
            .expect("parent-env call");
        assert_eq!(validators, vec![window_address(EPOCH_BLOCK - 1)], "must observe the parent");

        let (validators, _) = executor
            .get_current_validators(EPOCH_BLOCK - 1, CallBlockEnv::Current)
            .expect("current-env call");
        assert_eq!(validators, vec![window_address(EPOCH_BLOCK)], "must observe the current env");
    }

    /// On a cache miss, the miner resolves validators from parent state and env.
    #[test]
    fn the_miner_reads_the_parents_window_on_a_cache_miss() {
        use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};

        let client = MockEthProvider::default();
        client.add_account(
            VALIDATOR_CONTRACT,
            ExtendedAccount::new(0, alloy_primitives::U256::ZERO)
                .with_bytecode(Bytes::from_static(WINDOW_REPORTING_VALIDATOR_SET)),
        );
        // A fresh hash forces the miss; `epoch_num` makes EPOCH_BLOCK the next epoch block.
        let parent = reth_primitives_traits::SealedHeader::new(
            header_at(EPOCH_BLOCK - 1),
            alloy_primitives::B256::random(),
        );
        let snap = crate::consensus::parlia::Snapshot::new(
            vec![Address::with_last_byte(1)],
            EPOCH_BLOCK - 1,
            parent.hash(),
            MAXWELL_EPOCH_LENGTH,
            None,
        );

        let resolved = crate::node::miner::util::epoch_validators_for_next_block(
            &client,
            &Arc::new(BscChainSpec::from(bsc_mainnet())),
            &snap,
            &parent,
        )
        .expect("state read on cache miss");

        assert_eq!(
            resolved.map(|(validators, _)| validators),
            Some(vec![window_address(EPOCH_BLOCK - 1)]),
            "the miner must evaluate at the parent, not at the epoch block"
        );
        // And file it under the parent, per VALIDATOR_CACHE's invariant.
        assert_eq!(
            VALIDATOR_CACHE.lock().unwrap().get(&parent.hash()).unwrap().0,
            vec![window_address(EPOCH_BLOCK - 1)],
        );
    }

    #[test]
    fn parent_env_call_requires_a_parent_header() {
        let mut executor = executor();
        executor.inner_ctx.parent_header = None;
        let err = executor
            .get_current_validators(EPOCH_BLOCK - 1, CallBlockEnv::Parent)
            .expect_err("must not silently fall back to the current env");
        assert!(err.to_string().contains("parent header"), "unexpected error: {err}");
    }

    /// A geth validator may seal `[coinbase 0-gas tx -> StakeCredit, deposit]`: go-bsc runs the
    /// first as a normal tx, since StakeCredit is not in its system-tx whitelist. Import must
    /// do the same, or the injected tx takes the head of the system-tx queue and the deposit
    /// fails to match it.
    #[test]
    fn coinbase_zero_gas_tx_to_stake_credit_executes_inline() {
        use crate::{node::evm::util::set_nonce, system_contracts::STAKE_CREDIT_CONTRACT};
        use alloy_consensus::TxLegacy;
        use alloy_evm::block::BlockExecutor;
        use alloy_primitives::{Signature, TxKind};
        use reth_ethereum_primitives::{Transaction, TransactionSigned};
        use reth_primitives_traits::Recovered;

        let mut executor = executor();
        let coinbase = header_at(EPOCH_BLOCK).beneficiary;
        let signed = |tx: Transaction| {
            let tx = TransactionSigned::new_unhashed(
                tx,
                Signature::new(Default::default(), Default::default(), false),
            );
            Recovered::new_unchecked(tx, coinbase)
        };

        let injected = signed(Transaction::Legacy(TxLegacy {
            chain_id: Some(56),
            nonce: 0,
            gas_price: 0,
            gas_limit: 21_000,
            to: TxKind::Call(STAKE_CREDIT_CONTRACT),
            ..Default::default()
        }));
        let deposit_call = executor.system_contracts.distribute_to_validator(coinbase, 0);
        let deposit = signed(set_nonce(deposit_call.clone(), 1));

        executor.execute_transaction(&injected).expect("the injected tx executes");
        executor.execute_transaction(&deposit).expect("the deposit is queued");

        let (receipts, gas_used, queued) =
            (executor.receipts().len(), executor.gas_used, executor.system_txs.len());

        executor
            .transact_system_tx(deposit_call, coinbase)
            .expect("the deposit matches the head of the system-tx queue");
        assert_eq!(receipts, 1, "the injected tx must get a receipt inline");
        assert_eq!(gas_used, 21_000);
        assert_eq!(queued, 1, "only the deposit is a system tx");
    }

    /// Queues `block_tx(deposit)` as the block's system tx, then matches the deposit against it.
    fn match_deposit_against(
        block_tx: impl FnOnce(Transaction) -> Transaction,
    ) -> Result<(), reth_evm::execute::BlockExecutionError> {
        use alloy_evm::block::BlockExecutor;
        use alloy_primitives::Signature;
        use reth_ethereum_primitives::TransactionSigned;
        use reth_primitives_traits::Recovered;

        let mut executor = executor();
        let coinbase = header_at(EPOCH_BLOCK).beneficiary;
        let deposit_call = executor.system_contracts.distribute_to_validator(coinbase, 0);
        let tx = TransactionSigned::new_unhashed(
            block_tx(deposit_call.clone()),
            Signature::new(Default::default(), Default::default(), false),
        );
        executor
            .execute_transaction(&Recovered::new_unchecked(tx, coinbase))
            .expect("the block tx is queued");
        assert_eq!(executor.system_txs.len(), 1, "the block tx must be queued as a system tx");

        executor.transact_system_tx(deposit_call, coinbase)
    }

    /// go-bsc matches system txs by `p.signer.Hash`, which hashes a legacy tx with the configured
    /// chain id even when it is unprotected, so a validator may seal the deposit pre-EIP-155.
    #[test]
    fn unprotected_legacy_system_tx_matches_its_eip155_template() {
        use alloy_consensus::TxLegacy;

        let unprotected = |tx| match tx {
            Transaction::Legacy(legacy) => {
                Transaction::Legacy(TxLegacy { chain_id: None, ..legacy })
            }
            other => other,
        };
        match_deposit_against(unprotected).expect("go-bsc accepts an unprotected system tx");
        match_deposit_against(|tx| tx).expect("the protected form still matches");
    }

    /// Only a missing chain id is filled in: a protected tx for another chain, or the same call as
    /// a typed tx, has a different signing hash on go-bsc too.
    #[test]
    fn system_tx_with_another_signing_domain_is_unexpected() {
        use alloy_consensus::{Transaction as _, TxEip1559, TxLegacy};

        let other_chain = |tx| match tx {
            Transaction::Legacy(legacy) => {
                Transaction::Legacy(TxLegacy { chain_id: Some(97), ..legacy })
            }
            other => other,
        };
        let typed = |tx: Transaction| {
            Transaction::Eip1559(TxEip1559 {
                chain_id: 56,
                nonce: tx.nonce(),
                gas_limit: tx.gas_limit(),
                to: tx.kind(),
                value: tx.value(),
                input: tx.input().clone(),
                ..Default::default()
            })
        };

        let cases = [
            ("other chain", match_deposit_against(other_chain)),
            ("typed", match_deposit_against(typed)),
        ];
        for (name, result) in cases {
            let err = result.expect_err(name);
            assert!(err.to_string().contains("unexpected system tx"), "{name}: {err}");
        }
    }

    type TypedTransaction = reth_ethereum_primitives::Transaction;

    /// Installs `code` at `contract`, queues `call` as the block's system tx, then matches and
    /// executes it. Returns the result and the receipt count afterwards.
    fn run_system_tx_against(
        contract: Address,
        code: &'static [u8],
        call: impl FnOnce(&SystemContract<Arc<BscChainSpec>>, Address) -> TypedTransaction,
    ) -> (Result<(), reth_evm::execute::BlockExecutionError>, usize) {
        use alloy_evm::block::BlockExecutor;
        use alloy_primitives::Signature;
        use reth_ethereum_primitives::TransactionSigned;
        use reth_primitives_traits::Recovered;

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            contract,
            AccountInfo::default().with_code(Bytecode::new_raw(Bytes::from_static(code))),
        );
        let mut executor = executor_over(db);
        let coinbase = header_at(EPOCH_BLOCK).beneficiary;
        let system_call = call(&executor.system_contracts, coinbase);
        let tx = TransactionSigned::new_unhashed(
            system_call.clone(),
            Signature::new(Default::default(), Default::default(), false),
        );
        executor
            .execute_transaction(&Recovered::new_unchecked(tx, coinbase))
            .expect("the block tx is queued");

        let result = executor.transact_system_tx(system_call, coinbase);
        (result, executor.receipts().len())
    }

    /// go-bsc's `applyMessage` returns a reverting or halting mandatory system tx as an error,
    /// which Finalize propagates, so the block is invalid. It must not commit a failed receipt.
    #[test]
    fn failing_mandatory_system_tx_invalidates_the_block() {
        const REVERT: &[u8] = &[0x60, 0x00, 0x60, 0x00, 0xfd]; // PUSH1 0 PUSH1 0 REVERT
        const HALT: &[u8] = &[0xfe]; // INVALID
        let deposit = |contracts: &SystemContract<_>, coinbase| {
            contracts.distribute_to_validator(coinbase, 0)
        };

        for (name, code) in [("revert", REVERT), ("halt", HALT)] {
            let (result, receipts) = run_system_tx_against(VALIDATOR_CONTRACT, code, deposit);
            let err = result.expect_err(name);
            assert!(err.to_string().contains("system tx to"), "{name}: {err}");
            assert_eq!(receipts, 0, "{name}: no receipt may be recorded");
        }

        let (result, receipts) = run_system_tx_against(VALIDATOR_CONTRACT, &[0x00], deposit);
        result.expect("a succeeding deposit is committed");
        assert_eq!(receipts, 1);
    }

    /// go-bsc only logs a failed slash and keeps finalizing, so a reverting slash is not an error.
    #[test]
    fn failing_slash_system_tx_does_not_invalidate_the_block() {
        use crate::system_contracts::SLASH_CONTRACT;

        let (result, _) = run_system_tx_against(
            SLASH_CONTRACT,
            &[0x60, 0x00, 0x60, 0x00, 0xfd],
            |contracts, coinbase| contracts.slash(coinbase),
        );
        result.expect("a failed slash is tolerated");
    }
}
