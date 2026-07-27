use super::{
    config::{revm_spec_by_timestamp_and_block_number, BscExecutionMode},
    error::{BscBlockExecutionError, BscBlockValidationError},
    executor::BscBlockExecutor,
    util::set_nonce,
};
use crate::{
    consensus::{
        parlia::{
            constants::COLLECT_ADDITIONAL_VOTES_REWARD_RATIO, snapshot::DEFAULT_TURN_LENGTH,
            util::is_breathe_block, VoteAddress, VoteAttestation, DIFF_INTURN,
            FF_REWARD_DISTRIBUTION_INTERVAL,
        },
        MAX_SYSTEM_REWARD, SYSTEM_ADDRESS, SYSTEM_REWARD_PERCENT,
    },
    evm::{precompiles, transaction::BscTxEnv},
    node::{
        evm::{
            pre_execution::{CallBlockEnv, TURN_LENGTH_CACHE},
            ResultAndState,
        },
        miner::signer::{is_signer_initialized, sign_system_transaction},
    },
    system_contracts::{
        feynman_fork::{
            get_top_validators_by_voting_power, ElectedValidators, ValidatorElectionInfo,
        },
        SLASH_CONTRACT, STAKE_HUB_CONTRACT, SYSTEM_REWARD_CONTRACT,
    },
};
use alloy_consensus::{
    Header, SignableTransaction, Transaction as AlloyTransaction, TxLegacy, TxReceipt,
};
use alloy_primitives::{hex, Address, BlockNumber, ChainId, TxKind, B256, U256};
use bit_set::BitSet;
use reth_chainspec::{EthChainSpec, EthereumHardforks, Hardforks};
use reth_ethereum_primitives::{Transaction, TransactionSigned};
use reth_evm::{
    eth::receipt_builder::{ReceiptBuilder, ReceiptBuilderCtx},
    execute::BlockExecutionError,
    Evm, FromRecoveredTx, FromTxWithEncoded, IntoTxEnv,
};
use reth_primitives_traits::{GotExpected, SignerRecoverable};
use revm::{
    context::{BlockEnv, TxEnv},
    context_interface::block::Block,
    state::{Account as RevmAccount, EvmState},
    Database as _,
};
use std::collections::HashMap;
use tracing::warn;

#[inline]
fn turn_length_matches(
    turn_length_from_header: Option<u8>,
    expected_turn_length: Option<u8>,
) -> bool {
    matches!(
        (turn_length_from_header, expected_turn_length),
        (Some(header), Some(expected)) if header == expected
    )
}

/// The hash go-bsc's `applyTransaction` matches a block's system tx by: `p.signer.Hash`, whose
/// legacy signing hash always appends the configured chain id (`LegacyTx.sigHash`), so an
/// unprotected pre-EIP-155 system tx matches the EIP-155 template. Alloy's `signature_hash` drops
/// the EIP-155 fields when `chain_id` is `None`, so hash such a tx with the template's chain id;
/// every other tx keeps its own signing hash.
fn system_tx_signer_hash(tx: &TransactionSigned, chain_id: Option<ChainId>) -> B256 {
    match tx.as_legacy() {
        Some(legacy) if legacy.tx().chain_id.is_none() => {
            TxLegacy { chain_id, ..legacy.tx().clone() }.signature_hash()
        }
        _ => tx.signature_hash(),
    }
}

impl<'a, EVM, Spec, R: ReceiptBuilder> BscBlockExecutor<'a, EVM, Spec, R>
where
    EVM: Evm<
        DB: alloy_evm::block::StateDB,
        Tx: FromRecoveredTx<R::Transaction>
                + FromRecoveredTx<TransactionSigned>
                + FromTxWithEncoded<TransactionSigned>,
        BlockEnv = crate::evm::block_env::BscBlockEnv,
    >,
    Spec: EthereumHardforks
        + crate::hardforks::BscHardforks
        + EthChainSpec
        + Hardforks
        + Clone
        + 'static,
    R: ReceiptBuilder<Transaction = TransactionSigned, Receipt: TxReceipt>,
    <R as ReceiptBuilder>::Transaction: Unpin + From<TransactionSigned>,
    <EVM as alloy_evm::Evm>::Tx: FromTxWithEncoded<<R as ReceiptBuilder>::Transaction>,
    BscTxEnv: IntoTxEnv<<EVM as alloy_evm::Evm>::Tx>,
    R::Transaction: Into<TransactionSigned>,
{
    /// post check the new block, post check some parlia field and the system txs.
    /// depends on parlia, header and snapshot.
    pub(crate) fn post_check_new_block(
        &mut self,
        block: &BlockEnv,
    ) -> Result<(), BlockExecutionError> {
        tracing::debug!(
            "Start to post check new block, block_number: {}, mode: {:?}",
            block.number(),
            self.ctx.mode
        );
        self.verify_validators(
            self.inner_ctx.current_validators.clone(),
            self.inner_ctx.header.clone(),
        )?;
        self.verify_turn_length(self.inner_ctx.header.clone())?;

        // check the system txs.
        let header_difficulty = self
            .inner_ctx
            .header
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing header in execution context"))?
            .difficulty;
        if header_difficulty != DIFF_INTURN {
            tracing::debug!("Start to slash spoiled validator, block_number: {}, block_difficulty: {:?}, diff_inturn: {:?}", 
                block.number(), header_difficulty, DIFF_INTURN);
            let snap =
                self.inner_ctx.snap.as_ref().ok_or_else(|| {
                    BlockExecutionError::msg("Missing snapshot in execution context")
                })?;
            let spoiled_validator = snap.inturn_validator();
            let signed_recently = if self.spec.is_plato_active_at_block(block.number().to()) {
                snap.sign_recently(spoiled_validator)
            } else {
                snap.recent_proposers.iter().any(|(_, v)| *v == spoiled_validator)
            };
            if !signed_recently {
                self.slash_spoiled_validator(block.beneficiary(), spoiled_validator)?;
                let block_hash = self.inner_ctx.header.as_ref().map(|h| h.hash_slow());
                tracing::info!(
                    target: "bsc::evm",
                    block_number = %block.number(),
                    block_hash = ?block_hash,
                    spoiled_validator = ?spoiled_validator,
                    backoff_validator = ?block.beneficiary(),
                    "Slash spoiled validator"
                );
            }
        }

        self.distribute_incoming(block.beneficiary())?;

        if self.spec.is_plato_active_at_block(block.number().to()) {
            self.distribute_finality_reward()?;
        }

        // update validator set after Feynman upgrade
        let header_number = self.evm.block().number().to::<u64>();
        let header_timestamp = self.evm.block().timestamp().to::<u64>();
        let header_beneficiary = self.evm.block().beneficiary();
        let parent_header = self
            .inner_ctx
            .parent_header
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing parent header in execution context"))?
            .clone();
        if self.spec.is_feynman_active_at_timestamp(header_number, header_timestamp) &&
            is_breathe_block(parent_header.timestamp, header_timestamp) &&
            !self.spec.is_feynman_transition_at_timestamp(
                header_number,
                header_timestamp,
                parent_header.timestamp,
            )
        {
            let max_elected_validators =
                self.inner_ctx.max_elected_validators.unwrap_or(U256::from(21));
            let validators_election_info =
                self.inner_ctx.validators_election_info.clone().unwrap_or_default();

            self.update_validator_set_v2(
                max_elected_validators,
                validators_election_info.clone(),
                header_beneficiary,
            )?;
            tracing::debug!("Update validator set, block_number: {}, max_elected_validators: {}, validators_election_info: {:?}", 
                header_number, max_elected_validators, validators_election_info);
        }

        if !self.system_txs.is_empty() {
            tracing::error!(
                "Remaining system txs after block execution, block_number: {}, len: {}",
                block.number(),
                self.system_txs.len()
            );
            for tx in self.system_txs.iter() {
                tracing::error!("remaining system tx: {:?}", tx);
            }
            return Err(BscBlockExecutionError::Validation(
                BscBlockValidationError::UnexpectedSystemTx,
            )
            .into());
        }

        let header = self
            .inner_ctx
            .header
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing header in execution context"))?
            .clone();

        // Notes: here we get the current block's snapshot (after applying this block's header) to
        // prepare cache. This is important because epoch_num may change during block
        // application
        let current_snap = self
            .snapshot_provider
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Snapshot provider is not available"))?
            .snapshot_by_hash_at(&header.hash_slow(), header.number)
            .ok_or(BlockExecutionError::msg(
                "Failed to get current snapshot from snapshot provider",
            ))?;

        // Use epoch_num from current snapshot (after apply) for epoch boundary check
        let epoch_length = current_snap.epoch_num;
        let is_next_epoch = (header.number + 1).is_multiple_of(epoch_length);
        if is_next_epoch {
            // cache validators
            // cache it on pre block.
            // for verify validators in post-check of fullnode mode and prepare new header in miner
            // mode.
            self.get_current_validators_with_cache(
                header.number,
                header.hash_slow(),
                CallBlockEnv::Current, // unchanged: this block's own env
            )?;
        }

        {
            // cache turnlength
            let is_bohr = self.spec.is_bohr_active_at_timestamp(header.number, header.timestamp);
            tracing::debug!(
                "Check turn length cache update: block_number={}, epoch_length={}, is_next_epoch={}, is_bohr={}",
                header.number, epoch_length, is_next_epoch, is_bohr
            );

            if is_next_epoch && is_bohr {
                let turn_length = self.get_turn_length(header.number, header.timestamp)?;
                let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
                cache.insert(header.hash_slow(), turn_length);
                tracing::debug!("Succeed to update turn length cache, block_number: {}, block_hash: {}, epoch_length: {}, turn_length: {}", 
                    header.number, header.hash_slow(), epoch_length, turn_length);
            }
        }
        self.verify_payment_lane(self.gas_used)?;

        tracing::trace!("Succeed to finalize new block, block_number: {}", block.number());
        Ok(())
    }

    fn verify_validators(
        &mut self,
        current_validators: Option<(Vec<Address>, HashMap<Address, VoteAddress>)>,
        header: Option<Header>,
    ) -> Result<(), BlockExecutionError> {
        let header_ref = header
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing header in execution context"))?;
        let epoch_length = self
            .inner_ctx
            .snap
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing snapshot in execution context"))?
            .epoch_num;
        if !header_ref.number.is_multiple_of(epoch_length) {
            tracing::trace!(
                "Skip verify validator, block_number {} is not an epoch boundary, epoch_length: {}",
                header_ref.number,
                epoch_length
            );
            return Ok(());
        }

        let (mut validators, mut vote_addrs_map) = current_validators
            .ok_or(BlockExecutionError::msg("Invalid current validators data"))?;
        validators.sort();

        let validator_num = validators.len();
        if self.spec.is_luban_transition_at_block(header_ref.number) {
            vote_addrs_map = validators
                .iter()
                .copied()
                .zip(vec![VoteAddress::default(); validator_num])
                .collect::<HashMap<_, _>>();
        }

        let validator_bytes: Vec<u8> = validators
            .into_iter()
            .flat_map(|v| {
                let mut bytes = v.to_vec();
                if self.spec.is_luban_active_at_block(header_ref.number) {
                    bytes.extend_from_slice(vote_addrs_map[&v].as_ref());
                }
                bytes
            })
            .collect();

        let expected = self
            .parlia
            .get_validator_bytes_from_header(header_ref, epoch_length)
            .ok_or_else(|| BlockExecutionError::msg("Missing validator bytes in epoch header"))?;
        if !validator_bytes.as_slice().eq(expected.as_slice()) {
            warn!("validator bytes: {:?}", hex::encode(validator_bytes));
            warn!("expected: {:?}", hex::encode(expected));
            return Err(BlockExecutionError::msg("Invalid validators"));
        }
        tracing::debug!(
            "Succeed to verify validators, block_number: {}, epoch_length: {}",
            header_ref.number,
            epoch_length
        );

        Ok(())
    }

    fn verify_turn_length(&mut self, header: Option<Header>) -> Result<(), BlockExecutionError> {
        let header_ref = header
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing header in execution context"))?;
        let epoch_length = self
            .inner_ctx
            .snap
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing snapshot in execution context"))?
            .epoch_num;
        if !header_ref.number.is_multiple_of(epoch_length) ||
            !self.spec.is_bohr_active_at_timestamp(header_ref.number, header_ref.timestamp)
        {
            tracing::trace!("Skip verify turn length, block_number {} is not an epoch boundary, epoch_length: {}", header_ref.number, epoch_length);
            return Ok(());
        }
        let turn_length_from_header =
            self.parlia.get_turn_length_from_header(header_ref, epoch_length).map_err(|err| {
                BscBlockExecutionError::Validation(BscBlockValidationError::ParliaConsensusError {
                    error: Box::new(err),
                })
            })?;
        let expected_turn_length = self.inner_ctx.expected_turn_length;
        if turn_length_matches(turn_length_from_header, expected_turn_length) {
            tracing::debug!("Succeed to verify turn length, block_number: {}", header_ref.number);
            return Ok(())
        }

        tracing::warn!(
            "Failed to verify turn length, block_number: {}, turn_length_from_header: {:?}, expected_turn_length: {:?}, epoch_length: {}",
            header_ref.number,
            turn_length_from_header,
            expected_turn_length,
            epoch_length
        );
        Err(BscBlockExecutionError::Validation(
            BscBlockValidationError::MismatchingEpochTurnLengthError,
        )
        .into())
    }

    pub(crate) fn get_turn_length(
        &mut self,
        header_number: BlockNumber,
        header_timestamp: u64,
    ) -> Result<u8, BlockExecutionError> {
        if self.spec.is_bohr_active_at_timestamp(header_number, header_timestamp) {
            let (to, data) = self.system_contracts.get_turn_length();
            let bz = self.eth_call(to, data)?;

            let turn_length = self
                .system_contracts
                .unpack_data_into_turn_length(bz.as_ref())
                .ok_or_else(|| BlockExecutionError::msg("Failed to decode system contract output"))?
                .to::<u8>();
            return Ok(turn_length);
        }

        Ok(DEFAULT_TURN_LENGTH)
    }

    fn slash_spoiled_validator(
        &mut self,
        validator: Address,
        spoiled_val: Address,
    ) -> Result<(), BlockExecutionError> {
        self.transact_system_tx(self.system_contracts.slash(spoiled_val), validator)?;

        Ok(())
    }

    pub(crate) fn transact_system_tx(
        &mut self,
        transaction: Transaction,
        sender: Address,
    ) -> Result<(), BlockExecutionError> {
        // Record system contract call
        self.executor_metrics.system_contract_calls_total.increment(1);

        // Start timing for system contract duration
        let start_time = std::time::Instant::now();

        let account = self
            .evm
            .db_mut()
            .basic(sender)
            .map_err(BlockExecutionError::other)?
            .unwrap_or_default();

        let transaction = set_nonce(transaction, account.nonce);

        // Unreachable today — `finish` skips the finalization and contract-init steps that lead
        // here — but simulation must never sign, so guard rather than trust the callers.
        if self.ctx.mode == BscExecutionMode::Simulation {
            debug_assert!(false, "system tx attempted during simulation: {transaction:?}");
            tracing::warn!(
                target: "bsc::evm",
                "Skipping system transaction in simulation mode: {:?}",
                transaction.to()
            );
            return Ok(());
        }

        let signed_tx = if self.ctx.mode == BscExecutionMode::Import {
            let hash = transaction.signature_hash();
            if self.system_txs.is_empty() ||
                hash != system_tx_signer_hash(&self.system_txs[0], transaction.chain_id())
            {
                // slash tx could fail and not in the block
                if let Some(to) = transaction.to() {
                    if to == SLASH_CONTRACT &&
                        (self.system_txs.is_empty() ||
                            self.system_txs[0].to().unwrap_or_default() != SLASH_CONTRACT)
                    {
                        warn!("slash validator failed");
                        return Ok(());
                    }
                }
                warn!("unexpected transaction: {:?}", transaction);
                for tx in self.system_txs.iter() {
                    warn!("left system tx: {:?}", tx);
                }
                self.executor_metrics.system_contract_errors_total.increment(1);
                return Err(BscBlockExecutionError::Validation(
                    BscBlockValidationError::UnexpectedSystemTx,
                )
                .into());
            }
            Some(self.system_txs.remove(0))
        } else if is_signer_initialized() {
            match sign_system_transaction(transaction.clone()) {
                Ok(signed) => Some(signed),
                Err(e) => {
                    tracing::warn!("Failed to sign system transaction: {}", e);
                    self.executor_metrics.system_contract_errors_total.increment(1);
                    return Err(BscBlockExecutionError::FailedToSignSystemTransaction {
                        error: e.to_string(),
                    }
                    .into());
                }
            }
        } else {
            tracing::warn!("Global signer not initialized for mining mode");
            self.executor_metrics.system_contract_errors_total.increment(1);
            return Err(BscBlockExecutionError::GlobalSignerNotInitializedForMiningMode.into());
        };

        // The complement of the branch above: this node signed the transaction rather than
        // taking it from the block, so it has to be recorded into the block being assembled.
        if self.ctx.mode != BscExecutionMode::Import {
            if let Some(signed) = signed_tx.clone() {
                let recovered = signed
                    .clone()
                    .try_into_recovered_unchecked()
                    .unwrap_or_else(|_| panic!("Failed to recover system transaction signature"));
                self.shared_ctx.inner.borrow_mut().assembled_system_txs.push(recovered);

                if transaction.to() == Some(STAKE_HUB_CONTRACT) {
                    if let Some(net) = crate::shared::get_network_handle() {
                        let tx_to_broadcast = signed.clone();
                        tokio::spawn(async move {
                            if let Some(txh) = net.transactions_handle().await {
                                txh.broadcast_transactions(std::iter::once(tx_to_broadcast));
                                tracing::info!(
                                    target: "bsc::evn",
                                    "Broadcasted StakeHub system tx to public network"
                                );
                            }
                        });
                    }
                }
            }
        }

        // Create TxEnv first (before moving transaction)
        let tx_to = transaction.to();
        let tx_input = transaction.input();
        let tx_selector =
            if tx_input.len() >= 4 { Some(hex::encode(&tx_input[..4])) } else { None };
        let tx_input_len = tx_input.len();
        let tx_env = BscTxEnv {
            base: TxEnv {
                caller: sender,
                kind: TxKind::Call(
                    tx_to.ok_or_else(|| BlockExecutionError::msg("System tx has no recipient"))?,
                ),
                nonce: account.nonce,
                gas_limit: u64::MAX / 2,
                value: transaction.value(),
                data: tx_input.clone(),
                gas_price: 0,
                chain_id: Some(self.spec.chain().id()),
                gas_priority_fee: None,
                access_list: Default::default(),
                blob_hashes: Vec::new(),
                max_fee_per_blob_gas: 0,
                tx_type: 0,
                authorization_list: Default::default(),
            },
            is_system_transaction: true,
        };

        let block_number = self.evm.block().number().to::<u64>();
        let timestamp = self.evm.block().timestamp().to::<u64>();
        let spec =
            revm_spec_by_timestamp_and_block_number(self.spec.clone(), timestamp, block_number);
        let tx_hash = signed_tx.as_ref().map(|tx| tx.tx_hash()).copied();

        precompiles::push_precompile_trace_context(
            precompiles::PrecompileTraceContext::from_parts(
                block_number,
                spec,
                true,
                tx_hash,
                tx_to,
                tx_selector.clone(),
                tx_input_len,
            ),
        );
        struct PrecompileTracePopGuard;
        impl Drop for PrecompileTracePopGuard {
            fn drop(&mut self) {
                precompiles::pop_precompile_trace_context();
            }
        }
        let _precompile_trace_pop_guard = PrecompileTracePopGuard;

        let result_and_state =
            self.evm.transact(tx_env.into_tx_env()).map_err(BlockExecutionError::other)?;
        let ResultAndState { result, state } = result_and_state;
        // go-bsc's `applyMessage` returns the revert/halt as an error, and Finalize propagates it
        // for every mandatory system tx, invalidating the block. Fail before anything is
        // committed or reported to the state hook. Slash is the exception: go-bsc only logs its
        // failure.
        if !result.is_success() && tx_to != Some(SLASH_CONTRACT) {
            self.executor_metrics.system_contract_errors_total.increment(1);
            warn!("system tx failed: {:?}", result);
            return Err(BscBlockExecutionError::Validation(
                BscBlockValidationError::SystemTxFailed { to: tx_to.unwrap_or_default() },
            )
            .into());
        }
        // NOTE(reth-v2.4.1): manual state-hook streaming removed; state hook is DB-level now.

        let gas_used = result.tx_gas_used();
        self.gas_used += gas_used;

        // Record system transaction gas usage
        self.executor_metrics.system_tx_gas_used_total.increment(gas_used);

        let tx_type = {
            use alloy_consensus::TxType;
            signed_tx.as_ref().map(|tx| tx.tx_type()).unwrap_or(TxType::Legacy)
        };
        self.receipts.push(self.receipt_builder.build_receipt(ReceiptBuilderCtx {
            tx_type,
            evm: &self.evm,
            result,
            state: &state,
            cumulative_gas_used: self.receipts.last().map_or(0, |r| r.cumulative_gas_used()) +
                gas_used,
        }));
        self.commit_state(state);
        self.advance_bal_index()?;

        // Record system contract execution duration
        let duration = start_time.elapsed();
        self.executor_metrics.system_contract_duration_seconds.record(duration.as_secs_f64());

        Ok(())
    }

    fn distribute_incoming(&mut self, validator: Address) -> Result<(), BlockExecutionError> {
        let system_info = self
            .evm
            .db_mut()
            .basic(SYSTEM_ADDRESS)
            .map_err(BlockExecutionError::other)?
            .unwrap_or_default();
        let mut block_reward = system_info.balance.to::<u128>();

        if block_reward == 0 {
            return Ok(());
        }

        // Zero out SYSTEM_ADDRESS balance.
        //
        // These balance writes bypass the EVM, so - like the system-contract upgrades in
        // `executor.rs` - they must reach the state hook. The DB-level state hook streams every
        // `commit` to the incremental state-root computation (sparse trie / `StateRootTask`), so
        // `db.commit` alone carries them into the committed root.
        {
            let mut system_account = RevmAccount::from(system_info);
            system_account.mark_touch();
            system_account.info.balance = U256::ZERO;
            let mut changes: EvmState = Default::default();
            changes.insert(SYSTEM_ADDRESS, system_account);
            self.commit_state(changes);
        }

        // Credit validator with the block reward
        {
            let validator_info = self
                .evm
                .db_mut()
                .basic(validator)
                .map_err(BlockExecutionError::other)?
                .unwrap_or_default();
            let mut validator_account = RevmAccount::from(validator_info);
            validator_account.mark_touch();
            validator_account.info.balance =
                validator_account.info.balance.saturating_add(U256::from(block_reward));
            let mut changes: EvmState = Default::default();
            changes.insert(validator, validator_account);
            self.commit_state(changes);
        }

        let system_reward_balance = self
            .evm
            .db_mut()
            .basic(SYSTEM_REWARD_CONTRACT)
            .map_err(BlockExecutionError::other)?
            .unwrap_or_default()
            .balance;

        // Kepler introduced a max system reward limit, so we need to pay the system reward to the
        // system contract if the limit is not exceeded.
        if !self.spec.is_kepler_active_at_timestamp(
            self.evm.block().number().to(),
            self.evm.block().timestamp().to(),
        ) && system_reward_balance < U256::from(MAX_SYSTEM_REWARD)
        {
            let reward_to_system = block_reward >> SYSTEM_REWARD_PERCENT;
            if reward_to_system > 0 {
                // send reward to SYSTEM_REWARD_CONTRACT from miner.
                let tx = self.system_contracts.distribute_to_system(reward_to_system);
                self.transact_system_tx(tx, validator)?;
                tracing::debug!(
                    "Distribute to system, block_number: {}, reward_to_system: {}",
                    self.evm.block().number(),
                    reward_to_system
                );

                // Track system rewards distribution
                self.rewards_metrics.system_rewards_distributed_total.increment(1);
                // Note: Truncating to u64 for metrics (large rewards unlikely)
                self.rewards_metrics
                    .system_rewards_amount_wei_total
                    .increment(reward_to_system.min(u64::MAX as u128) as u64);
            }

            block_reward -= reward_to_system;
        }

        // send all left gas fees to VALIDATOR_CONTRACT for distributing & burning.
        let tx = self.system_contracts.distribute_to_validator(validator, block_reward);
        self.transact_system_tx(tx, validator)?;
        tracing::debug!(
            "Distribute to validator, block_number: {}, block_reward: {}",
            self.evm.block().number(),
            block_reward
        );

        // Track validator rewards distribution
        self.rewards_metrics.validator_rewards_distributed_total.increment(1);
        // Note: Truncating to u64 for metrics (large rewards unlikely)
        self.rewards_metrics
            .validator_rewards_amount_wei_total
            .increment(block_reward.min(u64::MAX as u128) as u64);

        Ok(())
    }

    fn distribute_finality_reward(&mut self) -> Result<(), BlockExecutionError> {
        // distribute finality reward per FF_REWARD_DISTRIBUTION_INTERVAL blocks.
        let block_number = self.evm.block().number().to::<u64>();
        if !block_number.is_multiple_of(FF_REWARD_DISTRIBUTION_INTERVAL) {
            return Ok(());
        }

        let validator = self.evm.block().beneficiary();
        let accumulated_weights = self.finality_reward_weights()?;
        let mut validators: Vec<Address> = accumulated_weights.keys().copied().collect();
        validators.sort();
        let weights: Vec<U256> = validators.iter().map(|val| accumulated_weights[val]).collect();

        self.transact_system_tx(
            self.system_contracts.distribute_finality_reward(validators, weights),
            validator,
        )?;
        tracing::debug!(
            "Distribute finality reward, block_number: {}, validator: {}",
            self.evm.block().number(),
            validator
        );

        Ok(())
    }

    fn finality_reward_weights(&self) -> Result<HashMap<Address, U256>, BlockExecutionError> {
        let block_number = self.evm.block().number().to::<u64>();
        let mut accumulated_weights: HashMap<Address, U256> = HashMap::new();

        let start = (block_number - FF_REWARD_DISTRIBUTION_INTERVAL).max(1);

        // The parent hash corresponds to the last height in this half-open interval.
        let mut target_hash = self.ctx.base.parent_hash;
        for number in (start..block_number).rev() {
            let header = self.ctx.header_by_hash(&target_hash, number).ok_or_else(|| {
                BlockExecutionError::msg(format!("Header not found for block hash: {target_hash}"))
            })?;
            debug_assert_eq!(header.number, number);
            let snap = self
                .snapshot_provider
                .as_ref()
                .ok_or_else(|| BlockExecutionError::msg("Snapshot provider is not available"))?
                .snapshot_by_hash_at(&header.parent_hash, header.number.saturating_sub(1))
                .ok_or(BlockExecutionError::msg("Failed to get snapshot from snapshot provider"))?;

            if let Some(attestation) =
                self.parlia.get_vote_attestation_from_header(&header, snap.epoch_num).map_err(|err| {
                    tracing::error!("Failed to distribute finality reward due to can not get vote attestation from header, block_number: {}, error: {:?}", header.number, err);
                    BscBlockExecutionError::Validation(BscBlockValidationError::ParliaConsensusError { error: err.into() })
                })?
            {
                self.process_attestation(&attestation, &header, &mut accumulated_weights)?;
            }
            target_hash = header.parent_hash;
        }

        Ok(accumulated_weights)
    }

    fn process_attestation(
        &self,
        attestation: &VoteAttestation,
        parent_header: &Header,
        accumulated_weights: &mut std::collections::HashMap<Address, U256>,
    ) -> Result<(), BlockExecutionError> {
        let justified_header = self
            .ctx
            .header_by_hash(&attestation.data.target_hash, attestation.data.target_number)
            .ok_or_else(|| {
                BlockExecutionError::msg(format!(
                    "Header not found, block_hash: {}",
                    attestation.data.target_hash
                ))
            })?;
        let parent = self
            .ctx
            .header_by_hash(
                &justified_header.parent_hash,
                justified_header.number.saturating_sub(1),
            )
            .ok_or_else(|| {
                BlockExecutionError::msg(format!(
                    "Header not found, block_hash: {}",
                    justified_header.parent_hash
                ))
            })?;
        let snapshot = self
            .snapshot_provider
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Snapshot provider is not available"))?
            .snapshot_by_hash_at(&parent.hash_slow(), parent.number)
            .ok_or_else(|| {
                BlockExecutionError::msg(format!(
                    "Snapshot not found for block hash: {}",
                    parent.hash_slow()
                ))
            })?;
        let validators = &snapshot.validators;
        let mut validators_bit_set = BitSet::new();
        let vote_address_set = attestation.vote_address_set;
        for i in 0..64 {
            if (vote_address_set & (1u64 << i)) != 0 {
                validators_bit_set.insert(i);
            }
        }

        if validators_bit_set.len() > validators.len() {
            return Err(BscBlockExecutionError::Validation(
                BscBlockValidationError::InvalidAttestationVoteCount(GotExpected {
                    got: validators_bit_set.len() as u64,
                    expected: validators.len() as u64,
                }),
            )
            .into());
        }

        let mut valid_vote_count = 0;
        for (index, validator) in validators.iter().enumerate() {
            if validators_bit_set.contains(index) {
                *accumulated_weights.entry(*validator).or_insert(U256::ZERO) += U256::from(1);
                valid_vote_count += 1;
            }
        }

        let quorum = (validators.len() * 2).div_ceil(3); // ceil div
        if valid_vote_count > quorum {
            let reward =
                ((valid_vote_count - quorum) * COLLECT_ADDITIONAL_VOTES_REWARD_RATIO) / 100;
            *accumulated_weights.entry(parent_header.beneficiary).or_insert(U256::ZERO) +=
                U256::from(reward);
        }

        Ok(())
    }

    fn update_validator_set_v2(
        &mut self,
        max_elected_validators: U256,
        validators_election_info: Vec<ValidatorElectionInfo>,
        validator: Address,
    ) -> Result<(), BlockExecutionError> {
        let ElectedValidators { validators, voting_powers, vote_addrs } =
            get_top_validators_by_voting_power(validators_election_info, max_elected_validators);

        // No validators registered in StakeHub yet — possible on fresh dev chains where
        // every fork is active from genesis and nobody has staked. Calling
        // updateValidatorSetV2 with empty arrays makes the ValidatorSet contract abort
        // on an INVALID opcode, consuming the entire system-tx gas limit and poisoning
        // the block's gasUsed. An empty election means "keep the current set", so skip
        // the call. Real networks always have registered validators past Feynman.
        if validators.is_empty() {
            tracing::debug!(
                "Skip updateValidatorSetV2: no validators registered in StakeHub"
            );
            return Ok(());
        }

        self.transact_system_tx(
            self.system_contracts.update_validator_set_v2(validators, voting_powers, vote_addrs),
            validator,
        )?;

        Ok(())
    }

    /// generate system txs and apply them, used by miner.
    pub(crate) fn finalize_new_block(
        &mut self,
        block: &BlockEnv,
    ) -> Result<(), BlockExecutionError> {
        tracing::debug!(
            "Start to finalize new block, block_number: {}, mode: {:?}",
            block.number(),
            self.ctx.mode
        );
        let snap = self
            .inner_ctx
            .snap
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing snapshot in execution context"))?;
        let epoch_length = snap.epoch_num;
        let expected_validator = snap.inturn_validator();
        if block.beneficiary() != expected_validator {
            let signed_recently = if self.spec.is_plato_active_at_block(block.number().to()) {
                snap.sign_recently(expected_validator)
            } else {
                snap.recent_proposers.iter().any(|(_, v)| *v == expected_validator)
            };
            if !signed_recently {
                // Note: If this is a backoff (offturn) validator trying to slash the inturn
                // validator, this block may not become part of the canonical chain.
                // The inturn validator's block has higher difficulty
                // (DIFF_INTURN=2) and will be preferred by fork choice rules.
                // This slash attempt will only succeed if the inturn validator truly failed to
                // produce a block.
                self.slash_spoiled_validator(block.beneficiary(), expected_validator)?;
                let block_hash = self.inner_ctx.header.as_ref().map(|h| h.hash_slow());
                tracing::trace!(
                    target: "bsc::evm",
                    block_number = %block.number(),
                    block_hash = ?block_hash,
                    spoiled_validator = ?expected_validator,
                    backoff_validator = ?block.beneficiary(),
                    "Try slash spoiled validator by miner"
                );
            }
        }

        self.distribute_incoming(block.beneficiary())?;

        if self.spec.is_plato_active_at_block(block.number().to()) {
            self.distribute_finality_reward()?;
        }

        // update validator set after Feynman upgrade
        let header_number = self.evm.block().number().to::<u64>();
        let header_timestamp = self.evm.block().timestamp().to::<u64>();
        let header_beneficiary = self.evm.block().beneficiary();
        let parent_header = self
            .inner_ctx
            .parent_header
            .as_ref()
            .ok_or_else(|| BlockExecutionError::msg("Missing parent header in execution context"))?
            .clone();
        if self.spec.is_feynman_active_at_timestamp(header_number, header_timestamp) &&
            is_breathe_block(parent_header.timestamp, header_timestamp) &&
            !self.spec.is_feynman_transition_at_timestamp(
                header_number,
                header_timestamp,
                parent_header.timestamp,
            )
        {
            let max_elected_validators =
                self.inner_ctx.max_elected_validators.unwrap_or(U256::from(21));
            let validators_election_info =
                self.inner_ctx.validators_election_info.clone().unwrap_or_default();

            self.update_validator_set_v2(
                max_elected_validators,
                validators_election_info.clone(),
                header_beneficiary,
            )?;
            tracing::debug!("Update validator set, block_number: {}, max_elected_validators: {}, validators_election_info: {:?}", 
                header_number, max_elected_validators, validators_election_info);
        }

        // TODO: remove post cache later.
        // Use epoch_num from current snapshot (after apply) for epoch boundary check
        let is_next_epoch = (header_number + 1).is_multiple_of(epoch_length);
        if is_next_epoch {
            // cache validators
            tracing::debug!(
                "Check validator cache update: block_number={}, epoch_length={}, is_next_epoch={}",
                header_number,
                epoch_length,
                is_next_epoch
            );
            let (validators, vote_addresses) =
                self.get_current_validators(header_number, CallBlockEnv::Current)?;
            self.shared_ctx.inner.borrow_mut().current_validators =
                Some((validators, vote_addresses));
        }

        {
            // cache turnlength
            let is_bohr = self.spec.is_bohr_active_at_timestamp(header_number, header_timestamp);
            tracing::debug!(
                "Check turn length cache update: block_number={}, epoch_length={}, is_next_epoch={}, is_bohr={}",
                header_number, epoch_length, is_next_epoch, is_bohr
            );

            if is_next_epoch && is_bohr {
                let turn_length = self.get_turn_length(header_number, header_timestamp)?;
                self.shared_ctx.inner.borrow_mut().turn_length = Some(turn_length);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{turn_length_matches, FF_REWARD_DISTRIBUTION_INTERVAL};
    use crate::{
        chainspec::{bsc_testnet, BscChainSpec},
        consensus::parlia::{
            provider::EnhancedDbSnapshotProvider, Snapshot, SnapshotProvider, VoteAttestation,
            VoteData, EXTRA_SEAL_LEN, EXTRA_VANITY_LEN,
        },
        node::evm::config::BscEvmConfig,
        shared, BscBlock,
    };
    use alloy_consensus::Header;
    use alloy_primitives::{Address, U256};
    use reth_db::{init_db, mdbx::DatabaseArguments};
    use reth_evm::ConfigureEvm;
    use reth_primitives_traits::SealedBlock;
    use revm::database::State;
    use std::{collections::HashMap, sync::Arc};

    #[test]
    fn replay_finality_weights_include_both_ends_of_the_interval() -> eyre::Result<()> {
        if !shared::in_header_test_child()? {
            return Ok(());
        }
        let chain = Arc::new(BscChainSpec::from(bsc_testnet()));
        let dir = tempfile::tempdir()?;
        let db = init_db(dir.path(), DatabaseArguments::new(Default::default()))?;
        let snapshots = EnhancedDbSnapshotProvider::new(db, 256, chain.clone());
        let [a, b, c] = [1, 2, 3].map(Address::with_last_byte);
        let end = 60_000_400;
        let start = end - FF_REWARD_DISTRIBUTION_INTERVAL;
        // Seed the two ancestors needed to resolve the earliest vote target and its snapshot.
        let mut headers = HashMap::<u64, Header>::new();
        let mut parent_hash = Default::default();
        for number in start - 2..end {
            let mut header = Header {
                number,
                parent_hash,
                timestamp: 1_800_000_000 + number,
                beneficiary: if number == end - 1 { a } else { b },
                ..Default::default()
            };
            if number == start || number == end - 1 {
                // Header verification checks signatures separately. Reward accounting reads
                // only the participants and the justified block from each encoded vote.
                let vote = VoteAttestation {
                    vote_address_set: if number == start { 0b011 } else { 0b111 },
                    agg_signature: Default::default(),
                    data: VoteData {
                        source_number: number - 2,
                        source_hash: headers[&(number - 2)].hash_slow(),
                        target_number: number - 1,
                        target_hash: parent_hash,
                    },
                    extra: Default::default(),
                };
                let mut extra = vec![0; EXTRA_VANITY_LEN];
                extra.extend_from_slice(&alloy_rlp::encode(vote));
                extra.extend_from_slice(&[0; EXTRA_SEAL_LEN]);
                header.extra_data = extra.into();
            }
            parent_hash = header.hash_slow();
            snapshots.insert(Snapshot::new(vec![a, b, c], number, parent_hash, 1000, None));
            headers.insert(number, header);
        }
        shared::set_replay_header_provider(move |n| headers.get(&n).cloned())?;
        let block = SealedBlock::seal_slow(BscBlock {
            header: Header {
                number: end,
                parent_hash,
                timestamp: 1_800_000_000 + end,
                ..Default::default()
            },
            body: Default::default(),
        });
        let config = BscEvmConfig::new(chain);
        let mut state = State::builder().with_bundle_update().build();
        let mut executor = config.executor_for_block(&mut state, &block)?;
        executor.snapshot_provider = Some(Arc::new(snapshots));
        // Both a and b vote twice, c votes once. Only the last vote exceeds quorum,
        // so its proposer (a) earns one additional unit.
        assert_eq!(
            executor.finality_reward_weights()?,
            HashMap::from([(a, U256::from(3)), (b, U256::from(2)), (c, U256::from(1)),])
        );
        Ok(())
    }

    #[test]
    fn turn_length_match_requires_both_values_present_and_equal() {
        assert!(turn_length_matches(Some(8), Some(8)));
        assert!(!turn_length_matches(Some(8), Some(7)));
        assert!(!turn_length_matches(None, Some(8)));
        assert!(!turn_length_matches(Some(8), None));
        assert!(!turn_length_matches(None, None));
    }
}
