use lazy_static::lazy_static;
use std::{
    sync::{Arc, RwLock},
    time::SystemTime,
};

use super::{
    constants::{
        EXTRA_SEAL_LEN, EXTRA_VANITY_LEN, TURN_LENGTH_SIZE, VALIDATOR_BYTES_LEN_AFTER_LUBAN,
        VALIDATOR_BYTES_LEN_BEFORE_LUBAN, VALIDATOR_NUMBER_SIZE,
    },
    hash_with_chain_id,
    provider::ValidatorsInfo,
    util::set_millisecond_part_of_timestamp,
    ParliaConsensusError, Snapshot, VoteAddress, VoteAttestation, BACKOFF_TIME_OF_INITIAL,
    BACKOFF_TIME_OF_WIGGLE, DEFAULT_TURN_LENGTH, LORENTZ_BACKOFF_TIME_OF_INITIAL,
};
use crate::{
    consensus::parlia::{
        constants::K_ANCESTOR_GENERATION_DEPTH,
        go_rng::{RngSource, Shuffle},
        provider::SnapshotProvider,
        util::{calculate_millisecond_timestamp, is_breathe_block},
        vote_pool::fetch_vote_by_block_hash_and_source_number,
        VoteData, VoteSignature, SYSTEM_TXS_GAS_HARD_LIMIT, SYSTEM_TXS_GAS_OUT_OF_TURN_RESERVE,
        SYSTEM_TXS_GAS_SOFT_LIMIT,
    },
    hardforks::BscHardforks,
    node::evm::pre_execution::TURN_LENGTH_CACHE,
};
use alloy_consensus::{BlockHeader, Header};
use alloy_primitives::{Address, B256};
use alloy_rlp::Decodable;
use reth_chainspec::EthChainSpec;
use schnellru::{ByLength, LruMap};
use secp256k1::{
    ecdsa::{RecoverableSignature, RecoveryId},
    Message, SECP256K1,
};
use tracing::{debug, trace, warn};

const RECOVERED_PROPOSER_CACHE_NUM: usize = 4096;
const ADDRESS_LENGTH: usize = 20; // Ethereum address length in bytes

/// Divisor applied to the block period to cap the last-block-in-turn build window.
///
/// go-bsc uses `period / 2`. reth-bsc has used `period / 5` because trie root computation was
/// significantly slower, so the last block of a turn seals earlier and the next validator gets
/// more network lead time. At a 450ms period that is a 90ms build window against go-bsc's 225ms.
///
/// The cost is measurable: the last block of every turn fills to ~20% of the gas limit where its
/// neighbours reach 95-99%, worth roughly 5% of chain throughput at `turn_length = 16`. Whether 5
/// is still right depends on how long the state root actually takes, and that has changed — hence
/// the dial.
const LAST_BLOCK_PERIOD_DIVISOR: u64 = 5;

/// Effective last-block-in-turn period divisor, overridable with
/// `BSC_MINING_LAST_BLOCK_PERIOD_DIVISOR`.
///
/// Clamped to `1..=20`: 1 disables the cap (the last block gets a full period, like any other
/// block), 20 leaves a 22ms window at a 450ms period. Read once and cached, so it must be set
/// before the first block is built.
fn last_block_period_divisor() -> u64 {
    static DIVISOR: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *DIVISOR.get_or_init(|| {
        let value = std::env::var("BSC_MINING_LAST_BLOCK_PERIOD_DIVISOR")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(LAST_BLOCK_PERIOD_DIVISOR)
            .clamp(1, 20);
        tracing::info!(
            target: "bsc::miner",
            divisor = value,
            default = LAST_BLOCK_PERIOD_DIVISOR,
            "Last-block-in-turn period divisor"
        );
        value
    })
}

/// Applies left-over reservation and mining-time cap to raw delay.
#[inline]
fn apply_mining_delay_with_leftover(
    mut delay_ms: u64,
    period_ms: u64,
    period_divisor: u64,
    last_block_in_turn: bool,
    enforce_min_delay: bool,
    left_over_ms: u64,
) -> u64 {
    if left_over_ms >= period_ms {
        warn!("Delay invalid argument: left_over_ms={}, period_ms={}", left_over_ms, period_ms);
    } else if left_over_ms >= delay_ms {
        delay_ms = 0;
    } else {
        delay_ms -= left_over_ms;
    }

    // Unlike go-bsc (which uses `period / 2`), reth-bsc defaults to `period / 5` for the
    // last-block-in-turn cap because trie root computation is significantly slower and needs
    // more reserved time to avoid spilling into the next validator's slot. Tunable via
    // `BSC_MINING_LAST_BLOCK_PERIOD_DIVISOR`; see [`LAST_BLOCK_PERIOD_DIVISOR`].
    let mut time_for_mining_ms = period_ms / period_divisor.max(1);
    if !last_block_in_turn {
        time_for_mining_ms = period_ms;
    }
    if delay_ms > time_for_mining_ms {
        delay_ms = time_for_mining_ms;
    }

    // A zero window makes the payload job return immediately with an empty candidate, and on
    // BSC an empty block carries no system transaction, so peers reject it
    // (`BscBlockValidationError::UnexpectedSystemTx`). This is not limited to validator
    // switches: after any stall the parent timestamp is old enough that `delay_ms` collapses
    // to 0 for ORDINARY in-turn blocks too, and the validator then seals invalid empty blocks
    // that the network refuses — with `turn_length = 16` that is 15 blocks in 16, and the chain
    // cannot restart on its own. Every locally built block therefore gets a floor; bid
    // simulation passes `false` because it only re-executes an already-built bid.
    if delay_ms == 0 && enforce_min_delay {
        delay_ms = 50;
    }

    delay_ms
}

lazy_static! {
    // recovered proposer cache map by block_number: proposer_address
    static ref RECOVERED_PROPOSER_CACHE: RwLock<LruMap<B256, Address, ByLength>> = RwLock::new(LruMap::new(ByLength::new(RECOVERED_PROPOSER_CACHE_NUM as u32)));
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Parlia<ChainSpec> {
    pub spec: Arc<ChainSpec>,
    pub epoch: u64, // The epoch number
}

impl<ChainSpec> Parlia<ChainSpec>
where
    ChainSpec: EthChainSpec + BscHardforks + 'static,
{
    pub fn new(chain_spec: Arc<ChainSpec>, epoch: u64) -> Self {
        Self { spec: chain_spec, epoch }
    }

    /// Get chain spec
    pub fn chain_spec(&self) -> &ChainSpec {
        &self.spec
    }

    /// Get epoch length from header
    pub fn get_epoch_length(&self, header: &Header) -> u64 {
        if self.spec.is_maxwell_active_at_timestamp(header.number(), header.timestamp()) {
            return crate::consensus::parlia::snapshot::MAXWELL_EPOCH_LENGTH;
        }
        if self.spec.is_lorentz_active_at_timestamp(header.number(), header.timestamp()) {
            return crate::consensus::parlia::snapshot::LORENTZ_EPOCH_LENGTH;
        }
        self.epoch
    }

    /// Get validator bytes from header extra data
    pub fn get_validator_bytes_from_header(
        &self,
        header: &Header,
        epoch_length: u64,
    ) -> Option<Vec<u8>> {
        let extra_len = header.extra_data.len();
        if extra_len <= EXTRA_VANITY_LEN + EXTRA_SEAL_LEN {
            return None;
        }

        let is_luban_active = self.spec.is_luban_active_at_block(header.number);
        let is_epoch = header.number.is_multiple_of(epoch_length);

        if is_luban_active {
            if !is_epoch {
                return None;
            }

            let count = header.extra_data[EXTRA_VANITY_LEN] as usize;
            let start = EXTRA_VANITY_LEN + VALIDATOR_NUMBER_SIZE;
            let end = start + count * VALIDATOR_BYTES_LEN_AFTER_LUBAN;

            let mut extra_min_len = end + EXTRA_SEAL_LEN;
            let is_bohr_active =
                self.spec.is_bohr_active_at_timestamp(header.number, header.timestamp);
            if is_bohr_active {
                extra_min_len += TURN_LENGTH_SIZE;
            }
            if count == 0 || extra_len < extra_min_len {
                return None;
            }
            Some(header.extra_data[start..end].to_vec())
        } else {
            if is_epoch &&
                !(extra_len - EXTRA_VANITY_LEN - EXTRA_SEAL_LEN)
                    .is_multiple_of(VALIDATOR_BYTES_LEN_BEFORE_LUBAN)
            {
                return None;
            }

            Some(header.extra_data[EXTRA_VANITY_LEN..extra_len - EXTRA_SEAL_LEN].to_vec())
        }
    }

    /// Get turn length from header
    pub fn get_turn_length_from_header(
        &self,
        header: &Header,
        epoch_length: u64,
    ) -> Result<Option<u8>, ParliaConsensusError> {
        if !header.number.is_multiple_of(epoch_length) ||
            !self.spec.is_bohr_active_at_timestamp(header.number, header.timestamp)
        {
            return Ok(None);
        }

        if header.extra_data.len() <= EXTRA_VANITY_LEN + EXTRA_SEAL_LEN {
            return Err(ParliaConsensusError::InvalidHeaderExtraLen {
                header_extra_len: header.extra_data.len() as u64,
            });
        }

        let num = header.extra_data[EXTRA_VANITY_LEN] as usize;
        let pos = EXTRA_VANITY_LEN + 1 + num * VALIDATOR_BYTES_LEN_AFTER_LUBAN;

        if header.extra_data.len() <= pos {
            return Err(ParliaConsensusError::ExtraInvalidTurnLength);
        }

        let turn_length = header.extra_data[pos];
        Ok(Some(turn_length))
    }

    /// Get vote attestation from header
    pub fn get_vote_attestation_from_header(
        &self,
        header: &Header,
        epoch_length: u64,
    ) -> Result<Option<VoteAttestation>, ParliaConsensusError> {
        let extra_len = header.extra_data.len();
        if extra_len <= EXTRA_VANITY_LEN + EXTRA_SEAL_LEN {
            return Ok(None);
        }

        if !self.spec.is_luban_active_at_block(header.number()) {
            return Ok(None);
        }

        let mut raw_attestation_data = if !header.number().is_multiple_of(epoch_length) {
            &header.extra_data[EXTRA_VANITY_LEN..extra_len - EXTRA_SEAL_LEN]
        } else {
            let validator_count =
                header.extra_data[EXTRA_VANITY_LEN + VALIDATOR_NUMBER_SIZE - 1] as usize;
            let mut start = EXTRA_VANITY_LEN +
                VALIDATOR_NUMBER_SIZE +
                validator_count * VALIDATOR_BYTES_LEN_AFTER_LUBAN;
            let is_bohr_active =
                self.spec.is_bohr_active_at_timestamp(header.number, header.timestamp);
            if is_bohr_active {
                start += TURN_LENGTH_SIZE;
            }
            let end = extra_len - EXTRA_SEAL_LEN;
            if end <= start {
                return Ok(None);
            }
            &header.extra_data[start..end]
        };
        if raw_attestation_data.is_empty() {
            return Ok(None);
        }
        tracing::trace!(
            "try debug attestation data, attestation_data_len: {:?}, header_number: {:?}",
            raw_attestation_data.len(),
            header.number()
        );

        Ok(Some(
            Decodable::decode(&mut raw_attestation_data)
                .map_err(|_| ParliaConsensusError::ExtraInvalidAttestation)?,
        ))
    }

    pub fn recover_proposer(&self, header: &Header) -> Result<Address, ParliaConsensusError> {
        let hash = header.hash_slow();

        {
            // Check cache first
            let mut cache = RECOVERED_PROPOSER_CACHE.write().unwrap();
            if let Some(proposer) = cache.get(&hash) {
                return Ok(*proposer);
            }
        }

        let extra_data = &header.extra_data;
        if extra_data.len() < EXTRA_VANITY_LEN + EXTRA_SEAL_LEN {
            return Err(ParliaConsensusError::ExtraSignatureMissing);
        }

        let signature_offset = extra_data.len() - EXTRA_SEAL_LEN;
        let recovery_byte = extra_data[signature_offset + EXTRA_SEAL_LEN - 1] as i32;
        let signature_bytes = &extra_data[signature_offset..signature_offset + EXTRA_SEAL_LEN - 1];

        let recovery_id = RecoveryId::try_from(recovery_byte).map_err(|err| {
            tracing::error!(
                "Failed to create RecoveryId from recovery_byte {}: {}",
                recovery_byte,
                err
            );
            ParliaConsensusError::RecoverECDSAInnerError
        })?;
        let signature =
            RecoverableSignature::from_compact(signature_bytes, recovery_id).map_err(|err| {
                tracing::error!(
                    "Failed to recover signature from signature_bytes (len={}), recovery_id={}: {}",
                    signature_bytes.len(),
                    recovery_byte,
                    err
                );
                ParliaConsensusError::RecoverECDSAInnerError
            })?;

        let message = Message::from_digest_slice(
            hash_with_chain_id(header, self.spec.chain().id()).as_slice(),
        )
        .map_err(|err| {
            tracing::error!("Failed to create Message from hash digest: {}", err);
            ParliaConsensusError::RecoverECDSAInnerError
        })?;
        let public = &SECP256K1.recover_ecdsa(&message, &signature).map_err(|err| {
            tracing::error!(
                "Failed to recover ECDSA public key from message and signature: {}",
                err
            );
            ParliaConsensusError::RecoverECDSAInnerError
        })?;

        let proposer = Address::from_slice(
            &alloy_primitives::keccak256(&public.serialize_uncompressed()[1..])[12..],
        );

        {
            // Update cache
            let mut cache = RECOVERED_PROPOSER_CACHE.write().unwrap();
            cache.insert(hash, proposer);
        }

        Ok(proposer)
    }

    pub fn present_millis_timestamp(&self) -> u64 {
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64
    }

    fn get_validator_len_from_header(
        &self,
        header: &Header,
    ) -> Result<usize, ParliaConsensusError> {
        let is_epoch = header.number.is_multiple_of(self.get_epoch_length(header));

        let extra_len = header.extra_data.len();

        if !is_epoch {
            // Keep parity with go-bsc:
            // - pre-Luban non-epoch blocks must not carry validator bytes (len must be 0)
            // - post-Luban non-epoch blocks may contain attestation bytes, so validator bytes len
            //   is always 0
            if self.spec.is_luban_active_at_block(header.number) {
                return Ok(0);
            }
            return Ok(extra_len - EXTRA_VANITY_LEN - EXTRA_SEAL_LEN);
        }

        if !self.spec.is_luban_active_at_block(header.number) {
            return Ok(extra_len - EXTRA_VANITY_LEN - EXTRA_SEAL_LEN);
        }

        let count = header.extra_data[EXTRA_VANITY_LEN + VALIDATOR_NUMBER_SIZE - 1] as usize;
        Ok(count * VALIDATOR_BYTES_LEN_AFTER_LUBAN)
    }

    fn check_header_extra_len(&self, header: &Header) -> Result<(), ParliaConsensusError> {
        let extra_len = header.extra_data.len();
        if extra_len < EXTRA_VANITY_LEN {
            return Err(ParliaConsensusError::ExtraVanityMissing);
        }
        if extra_len < EXTRA_VANITY_LEN + EXTRA_SEAL_LEN {
            return Err(ParliaConsensusError::ExtraSignatureMissing);
        }

        if !header.number.is_multiple_of(self.get_epoch_length(header)) {
            return Ok(());
        }

        if self.spec.is_luban_active_at_block(header.number) {
            let count = header.extra_data[EXTRA_VANITY_LEN + VALIDATOR_NUMBER_SIZE - 1] as usize;
            let expect = EXTRA_VANITY_LEN +
                VALIDATOR_NUMBER_SIZE +
                EXTRA_SEAL_LEN +
                count * VALIDATOR_BYTES_LEN_AFTER_LUBAN;
            if count == 0 || extra_len < expect {
                tracing::warn!("Invalid header extra len, block_number: {}, extra_len: {}, expect: {}, count: {}, epoch_length: {}", 
                    header.number, extra_len, expect, count, self.get_epoch_length(header));
                return Err(ParliaConsensusError::InvalidHeaderExtraLen {
                    header_extra_len: extra_len as u64,
                });
            }
        } else {
            let validator_bytes_len = extra_len - EXTRA_VANITY_LEN - EXTRA_SEAL_LEN;
            if validator_bytes_len / VALIDATOR_BYTES_LEN_BEFORE_LUBAN == 0 ||
                !validator_bytes_len.is_multiple_of(VALIDATOR_BYTES_LEN_BEFORE_LUBAN)
            {
                return Err(ParliaConsensusError::InvalidHeaderExtraLen {
                    header_extra_len: extra_len as u64,
                });
            }
        }

        Ok(())
    }

    pub fn check_header_extra(&self, header: &Header) -> Result<(), ParliaConsensusError> {
        self.check_header_extra_len(header)?;

        let is_epoch = header.number.is_multiple_of(self.get_epoch_length(header));
        let validator_bytes_len = self.get_validator_len_from_header(header)?;
        if (!is_epoch && validator_bytes_len != 0) || (is_epoch && validator_bytes_len == 0) {
            return Err(ParliaConsensusError::InvalidHeaderExtraValidatorBytesLen {
                is_epoch,
                validator_bytes_len,
            });
        }

        Ok(())
    }

    pub fn parse_validators_from_header(
        &self,
        header: &Header,
        epoch_length: u64,
    ) -> Result<ValidatorsInfo, ParliaConsensusError> {
        let val_bytes =
            self.get_validator_bytes_from_header(header, epoch_length).ok_or_else(|| {
                ParliaConsensusError::InvalidHeaderExtraLen {
                    header_extra_len: header.extra_data.len() as u64,
                }
            })?;

        if val_bytes.is_empty() {
            return Err(ParliaConsensusError::InvalidHeaderExtraValidatorBytesLen {
                is_epoch: true,
                validator_bytes_len: 0,
            });
        }

        if self.spec.is_luban_active_at_block(header.number) {
            self.parse_validators_after_luban(&val_bytes)
        } else {
            self.parse_validators_before_luban(&val_bytes)
        }
    }

    fn parse_validators_after_luban(
        &self,
        validator_bytes: &[u8],
    ) -> Result<ValidatorsInfo, ParliaConsensusError> {
        let count = validator_bytes.len() / VALIDATOR_BYTES_LEN_AFTER_LUBAN;
        let mut consensus_addrs = Vec::with_capacity(count);
        let mut vote_addrs = Vec::with_capacity(count);

        for i in 0..count {
            let consensus_start = i * VALIDATOR_BYTES_LEN_AFTER_LUBAN;
            let consensus_end = consensus_start + ADDRESS_LENGTH;
            let consensus_address =
                Address::from_slice(&validator_bytes[consensus_start..consensus_end]);
            consensus_addrs.push(consensus_address);

            let vote_start = consensus_start + ADDRESS_LENGTH;
            let vote_end = consensus_start + VALIDATOR_BYTES_LEN_AFTER_LUBAN;
            let vote_address = VoteAddress::from_slice(&validator_bytes[vote_start..vote_end]);
            vote_addrs.push(vote_address);
        }

        Ok(ValidatorsInfo { consensus_addrs, vote_addrs: Some(vote_addrs) })
    }

    fn parse_validators_before_luban(
        &self,
        validator_bytes: &[u8],
    ) -> Result<ValidatorsInfo, ParliaConsensusError> {
        let count = validator_bytes.len() / VALIDATOR_BYTES_LEN_BEFORE_LUBAN;
        let mut consensus_addrs = Vec::with_capacity(count);

        for i in 0..count {
            let start = i * VALIDATOR_BYTES_LEN_BEFORE_LUBAN;
            let end = start + VALIDATOR_BYTES_LEN_BEFORE_LUBAN;
            let address = Address::from_slice(&validator_bytes[start..end]);
            consensus_addrs.push(address);
        }

        Ok(ValidatorsInfo { consensus_addrs, vote_addrs: None })
    }

    /// return the back off milliseconds of the validator, 0 if the validator is in turn.
    pub fn back_off_time(&self, snap: &Snapshot, parent: &Header, header: &Header) -> u64 {
        let validator = header.beneficiary;

        tracing::trace!(
            target: "bsc::consensus::back_off_time",
            block_number = header.number,
            validator = ?validator,
            snapshot_block = snap.block_number,
            recent_proposers_count = snap.recent_proposers.len(),
            recent_proposers = ?snap.recent_proposers,
            "Calculating back_off_time"
        );

        if snap.is_inturn(validator) {
            return 0;
        }

        let mut delay = BACKOFF_TIME_OF_INITIAL;
        let is_parent_lorentz =
            self.spec.is_lorentz_active_at_timestamp(parent.number, parent.timestamp);
        if is_parent_lorentz {
            delay = LORENTZ_BACKOFF_TIME_OF_INITIAL;
        }
        let mut validators = snap.validators.clone();

        if self.spec.is_planck_active_at_block(header.number) {
            let counts = snap.count_recent_proposers();

            tracing::trace!(
                target: "bsc::consensus::back_off_time",
                block_number = header.number,
                counts = ?counts,
                "Counted recent proposers"
            );

            if snap.sign_recently_by_counts(validator, &counts) {
                // The backOffTime does not matter when a validator has signed recently.
                return 0;
            }

            let inturn_addr = snap.inturn_validator();
            if snap.sign_recently_by_counts(inturn_addr, &counts) {
                trace!(
                    "in turn validator({:?}) has recently signed, skip initialBackOffTime",
                    inturn_addr
                );
                delay = 0
            }

            // Exclude the recently signed validators and inturn validator
            validators.retain(|addr| {
                !(snap.sign_recently_by_counts(*addr, &counts) ||
                    self.spec.is_bohr_active_at_timestamp(header.number, header.timestamp) &&
                        *addr == inturn_addr)
            });

            tracing::trace!(
                target: "bsc::consensus::back_off_time",
                block_number = header.number,
                validators_after_filter = ?validators,
                validators_count = validators.len(),
                "Filtered validators"
            );
        }

        let is_bohr = self.spec.is_bohr_active_at_timestamp(header.number, header.timestamp);
        let mut rng = if is_bohr {
            let turn_length = snap.turn_length.unwrap_or(DEFAULT_TURN_LENGTH);
            let seed = header.number as i64 / turn_length as i64;
            tracing::trace!(
                target: "bsc::consensus::back_off_time",
                block_number = header.number,
                header_timestamp = header.timestamp,
                parent_timestamp = parent.timestamp,
                is_bohr = true,
                turn_length = turn_length,
                seed = seed,
                "RNG seed (Bohr)"
            );
            RngSource::new(seed)
        } else {
            let seed = snap.block_number as i64;
            tracing::trace!(
                target: "bsc::consensus::back_off_time",
                block_number = header.number,
                header_timestamp = header.timestamp,
                parent_timestamp = parent.timestamp,
                is_bohr = false,
                seed = seed,
                "RNG seed (pre-Bohr)"
            );
            RngSource::new(seed)
        };

        let mut back_off_steps: Vec<u64> = (0..validators.len() as u64).collect();
        tracing::trace!(
            target: "bsc::consensus::back_off_time",
            block_number = header.number,
            back_off_steps_before_shuffle = ?back_off_steps,
            "Before shuffle"
        );
        back_off_steps.shuffle(&mut rng);
        tracing::trace!(
            target: "bsc::consensus::back_off_time",
            block_number = header.number,
            back_off_steps_after_shuffle = ?back_off_steps,
            "After shuffle"
        );

        // get the index of the current validator and its shuffled backoff time.
        for (idx, val) in validators.iter().enumerate() {
            if *val == validator {
                let result = if delay == 0 && is_parent_lorentz {
                    // If the in-turn validator has signed recently, the expected backoff times are
                    // [0, 2, 3, ...].
                    if back_off_steps[idx] == 0 {
                        0
                    } else {
                        LORENTZ_BACKOFF_TIME_OF_INITIAL +
                            (back_off_steps[idx] - 1) * BACKOFF_TIME_OF_WIGGLE
                    }
                } else {
                    delay + back_off_steps[idx] * BACKOFF_TIME_OF_WIGGLE
                };

                tracing::trace!(
                    target: "bsc::consensus::back_off_time",
                    block_number = header.number,
                    validator = ?validator,
                    idx = idx,
                    back_off_step = back_off_steps[idx],
                    result = result,
                    "Calculated back_off_time result"
                );

                return result;
            }
        }

        debug!("the validator is not authorized");
        0
    }

    /// - `snap.block_interval` is used as the period (milliseconds).
    /// - Applies `left_over_ms` reservation for finalization work.
    /// - Caps blocking time to `period / LAST_BLOCK_PERIOD_DIVISOR` (default 5, overridable with
    ///   `BSC_MINING_LAST_BLOCK_PERIOD_DIVISOR`) when last block in turn to reserve time for trie
    ///   root computation; otherwise a full period.
    /// - Ensures every locally built block gets at least 50ms for transaction inclusion, so a stale
    ///   parent can never produce an empty (and therefore invalid) block.
    pub fn delay_for_mining(&self, snap: &Snapshot, header: &Header, left_over_ms: u64) -> u64 {
        let period_ms = snap.block_interval;
        let last_block_in_turn = snap.last_block_in_one_turn(header.number);
        let delay_ms = self.delay_for_ramanujan_fork(snap, header);
        apply_mining_delay_with_leftover(
            delay_ms,
            period_ms,
            last_block_period_divisor(),
            last_block_in_turn,
            // Locally built blocks always need a non-zero window, not just the first of a turn.
            true,
            left_over_ms,
        )
    }

    /// Like `delay_for_mining`, but without the last-block-in-turn cap or the
    /// first-block-in-turn floor: bid simulation always gets the full block
    /// interval. The cap exists so *local* block building seals early and the
    /// next validator gets network lead time; simulating an already-built bid
    /// has a small fixed cost, so shortening its window only discards better
    /// late-arriving bids (go-bsc PR #3669).
    pub fn delay_for_bid_simulation(
        &self,
        snap: &Snapshot,
        header: &Header,
        left_over_ms: u64,
    ) -> u64 {
        let period_ms = snap.block_interval;
        let delay_ms = self.delay_for_ramanujan_fork(snap, header);
        // The divisor is inert here (`last_block_in_turn = false`), so pass the default rather
        // than reading the dial.
        apply_mining_delay_with_leftover(
            delay_ms,
            period_ms,
            LAST_BLOCK_PERIOD_DIVISOR,
            false,
            false,
            left_over_ms,
        )
    }

    /// Set `new_header.timestamp` (seconds) and `mix_hash` (Lorentz-era ms) based on
    /// `parent + block_interval + back_off_time` (with a wall-clock ceiling fallback).
    /// Returns the computed millisecond timestamp so callers can cache it and feed the
    /// same value back into `finalize_new_header`.
    pub fn prepare_timestamp(
        &self,
        parent_snap: &Snapshot,
        parent_header: &Header,
        new_header: &mut Header,
    ) -> u64 {
        let millisecond_timestamp =
            self.block_time_for_ramanujan_fork(parent_snap, parent_header, new_header);
        new_header.timestamp = millisecond_timestamp / 1000;
        if self.spec.is_lorentz_active_at_timestamp(new_header.number, new_header.timestamp) {
            set_millisecond_part_of_timestamp(millisecond_timestamp, new_header);
        } else {
            new_header.mix_hash = B256::ZERO;
        }
        millisecond_timestamp
    }

    pub fn prepare_validators(
        &self,
        snap: &Snapshot,
        validators: Option<(
            Vec<alloy_primitives::Address>,
            Vec<crate::consensus::parlia::VoteAddress>,
        )>,
        new_header: &mut Header,
    ) {
        let epoch_length = snap.epoch_num;
        if !(new_header.number).is_multiple_of(epoch_length) {
            return;
        }
        let Some((mut new_validators, vote_addresses)) = validators else {
            return;
        };

        let mut extra_data = new_header.extra_data.to_vec();
        if !self.spec.is_luban_active_at_block(new_header.number) {
            // Pre-Luban: sort and append validator addresses directly to extra data
            new_validators.sort();
            for validator in &new_validators {
                extra_data.extend_from_slice(validator.as_slice());
            }
        } else {
            // Luban active: append validator count first, then validators with vote addresses
            extra_data.push(new_validators.len() as u8);

            let mut vote_map = std::collections::HashMap::new();
            if self.spec.is_luban_transition_at_block(new_header.number) {
                // On Luban transition block, use zero BLS keys for all validators
                let zero_bls_key = VoteAddress::ZERO;
                for validator in &new_validators {
                    vote_map.insert(*validator, zero_bls_key);
                }
            } else {
                for (i, validator) in new_validators.iter().enumerate() {
                    if i < vote_addresses.len() {
                        vote_map.insert(*validator, vote_addresses[i]);
                    } else {
                        vote_map.insert(*validator, VoteAddress::ZERO);
                    }
                }
            }

            new_validators.sort();
            for validator in &new_validators {
                extra_data.extend_from_slice(validator.as_slice());
                extra_data.extend_from_slice(vote_map.get(validator).unwrap().as_slice());
            }
        }
        new_header.extra_data = alloy_primitives::Bytes::from(extra_data);
    }

    pub fn prepare_turn_length(
        &self,
        parent_snap: &Snapshot,
        new_header: &mut Header,
    ) -> Result<(), ParliaConsensusError> {
        let epoch_length = parent_snap.epoch_num;
        if !new_header.number.is_multiple_of(epoch_length) ||
            !self.spec.is_bohr_active_at_timestamp(new_header.number, new_header.timestamp)
        {
            return Ok(());
        }

        let mut cache = TURN_LENGTH_CACHE.lock().unwrap();
        let turn_length = cache
            .get(&new_header.parent_hash)
            .copied()
            .or(parent_snap.turn_length)
            .unwrap_or(DEFAULT_TURN_LENGTH);

        // Warm cache for future blocks (helps after restarts).
        cache.insert(new_header.parent_hash, turn_length);

        let mut extra_data = new_header.extra_data.to_vec();
        extra_data.push(turn_length);
        new_header.extra_data = alloy_primitives::Bytes::from(extra_data);

        Ok(())
    }

    pub fn estimate_gas_reserved_for_system_txs(
        &self,
        parent_timestamp: Option<u64>,
        current_number: u64,
        current_timestamp: u64,
        is_inturn: bool,
    ) -> u64 {
        let Some(parent_timestamp) = parent_timestamp else {
            return SYSTEM_TXS_GAS_HARD_LIMIT;
        };
        if !self.spec.is_feynman_active_at_timestamp(current_number, current_timestamp) ||
            self.spec.is_feynman_transition_at_timestamp(
                current_number,
                current_timestamp,
                parent_timestamp,
            )
        {
            return SYSTEM_TXS_GAS_HARD_LIMIT;
        }

        let mut reserved = if is_breathe_block(parent_timestamp, current_timestamp) {
            SYSTEM_TXS_GAS_HARD_LIMIT
        } else {
            SYSTEM_TXS_GAS_SOFT_LIMIT
        };
        if !is_inturn {
            reserved += SYSTEM_TXS_GAS_OUT_OF_TURN_RESERVE;
        }
        reserved
    }

    pub fn assemble_vote_attestation(
        &self,
        parent_snap: &Snapshot,
        parent_header: &Header,
        current_header: &mut Header,
        snapshot_provider: &Arc<dyn SnapshotProvider + Send + Sync>,
    ) -> Result<(), ParliaConsensusError> {
        if !self.spec.is_luban_active_at_block(current_header.number()) ||
            current_header.number() < 3
        {
            return Ok(());
        }

        // get justified number and hash from parent snapshot
        let (mut justified_number, mut justified_hash) =
            (parent_snap.vote_data.target_number, parent_snap.vote_data.target_hash);

        // If justified_hash is zero, no attestation has been produced yet.
        // Fall back to genesis as the source, matching geth's behaviour:
        // ref: https://github.com/bnb-chain/bsc/blob/583cfec3ea811fb124e6812aabd190555d5aeabc/consensus/parlia/parlia.go#L2161
        if justified_hash == B256::ZERO {
            match crate::shared::get_canonical_header_by_number(0) {
                Some(genesis) => {
                    justified_number = genesis.number;
                    justified_hash = genesis.hash_slow();
                }
                None => {
                    return Err(ParliaConsensusError::HeaderNotFound { block_hash: B256::ZERO });
                }
            }
        }
        let mut times = 1;
        if self
            .spec
            .is_fermi_active_at_timestamp(current_header.number(), current_header.timestamp())
        {
            times = K_ANCESTOR_GENERATION_DEPTH;
        }
        let mut votes = Vec::new();
        let mut target_header = parent_header.clone();
        let mut target_header_parent_snap = None;
        for _ in 0..times {
            let parent_hash = target_header.parent_hash();
            let target_hash = target_header.hash_slow();
            let snap = snapshot_provider
                .snapshot_by_hash(&parent_hash)
                .ok_or(ParliaConsensusError::SnapshotNotFound { block_hash: parent_hash })?;
            votes = fetch_vote_by_block_hash_and_source_number(target_hash, justified_number);
            let quorum = usize::div_ceil(snap.validators.len() * 2, 3);
            if votes.len() >= quorum {
                target_header_parent_snap = Some(snap);
                break;
            }

            tracing::debug!(target: "parlia::consensus", "vote count is less than 2/3 of validators, skip assemble vote attestation, number={}, parent={:?}, vote count={}, validators count={}", 
                target_header.number(), target_hash, votes.len(), snap.validators.len());
            let block_hash = parent_hash;
            if let Some(header) =
                crate::shared::get_canonical_header_by_hash_from_provider(&block_hash)
            {
                target_header = header;
            } else {
                return Err(ParliaConsensusError::HeaderNotFound { block_hash });
            }
            if target_header.number() <= justified_number {
                break;
            }
        }
        let target_header_parent_snap = match target_header_parent_snap {
            Some(snap) => snap,
            None => {
                tracing::warn!(
                    target: "parlia::consensus",
                    "cannot collect enough votes, current_block={}, target_header_number={}, justified_number={}",
                    current_header.number(),
                    target_header.number(),
                    justified_number
                );
                return Ok(());
            }
        };

        let mut attestation = VoteAttestation::new_with_vote_data(VoteData {
            source_number: justified_number,
            source_hash: justified_hash,
            target_number: target_header.number(),
            target_hash: target_header.hash_slow(),
        });
        // Check vote data from votes
        for vote in votes.iter() {
            if vote.data.hash() != attestation.data.hash() {
                tracing::debug!(target: "parlia::consensus", "vote data hash mismatch, expected={:?}, got={:?}", attestation.data, vote);
                return Err(ParliaConsensusError::FetchVoteError { address: vote.vote_address });
            }
        }

        // Prepare aggregated vote signature and vote bitset
        let mut unique_by_addr: std::collections::HashMap<VoteAddress, VoteSignature> =
            std::collections::HashMap::new();
        for vote in votes.iter() {
            // Only keep votes from validators in parent snapshot
            if target_header_parent_snap
                .validators_map
                .values()
                .any(|vi| vi.vote_addr == vote.vote_address)
            {
                // If the same address appears multiple times, keep the first one (stable and
                // deterministic)
                unique_by_addr.entry(vote.vote_address).or_insert(vote.signature);
            } else {
                tracing::debug!(target: "parlia::consensus", "skip vote not in parent snapshot, vote_address={:?}", vote.vote_address);
            }
        }
        // Build a stable sequence based on the index of validators in parent snapshot (although BLS
        // aggregation order is irrelevant, it is convenient for debugging and consistency)
        let mut ordered_unique: Vec<(u64, VoteAddress, VoteSignature)> = Vec::new();
        for info in target_header_parent_snap.validators_map.values() {
            let vote_addr = info.vote_addr;
            if let Some(sig) = unique_by_addr.get(&vote_addr) {
                ordered_unique.push((info.index, vote_addr, *sig));
            }
        }
        // Must satisfy 2/3 threshold
        let validators_len = target_header_parent_snap.validators.len();
        let quorum = usize::div_ceil(validators_len * 2, 3);
        if ordered_unique.len() < quorum {
            tracing::debug!(target: "parlia::consensus", "not enough unique votes after filtering, have={}, need={}", ordered_unique.len(), quorum);
            return Ok(()); // If not enough unique votes, do not append attestation
        }
        // Aggregate signatures
        // A malformed signature must not panic the block-production path: votes
        // are attacker-controlled up to this point, and only validator-set
        // membership has been checked above.
        let sigs: Vec<blst::min_pk::Signature> = ordered_unique
            .iter()
            .map(|(_, addr, sig)| {
                blst::min_pk::Signature::from_bytes(sig.as_slice()).map_err(|e| {
                    tracing::warn!(
                        target: "parlia::consensus",
                        vote_address = %addr,
                        error = ?e,
                        "undecodable vote signature, skipping attestation",
                    );
                    ParliaConsensusError::AggregateSignatureError
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let sigs_ref: Vec<&blst::min_pk::Signature> = sigs.iter().collect();
        let aggregate = blst::min_pk::AggregateSignature::aggregate(&sigs_ref, false)
            .map_err(|_| ParliaConsensusError::AggregateSignatureError)?;
        attestation.agg_signature.copy_from_slice(&aggregate.to_signature().to_bytes());
        // Build vote bitset (strictly equal to the number of aggregated signatures)
        for (index, vote_addr, _) in ordered_unique.iter() {
            // index in snapshot is 1-based, the vote bitset offset is index-1
            attestation.vote_address_set |= 1 << (index - 1);
            // Tolerance: if there are more than 64 validators in history, this needs to be changed
            // to a larger bit set type; currently BSC limits 64
            let _ = vote_addr; // Only used for explanation
        }
        // Strict consistency check: the number of 1s in the vote bitset must be equal to the number
        // of aggregated signatures
        let ones = attestation.vote_address_set.count_ones() as usize;
        if ones != ordered_unique.len() {
            tracing::debug!(target: "parlia::consensus", "vote bitset count mismatch, ones={}, sigs={}", ones, ordered_unique.len());
            return Err(ParliaConsensusError::InvalidAttestationVoteCount {
                got: ones as u32,
                expected: ordered_unique.len() as u32,
            });
        }
        // Append attestation to header extra field.
        let mut extra_data = current_header.extra_data.to_vec();
        let buf = alloy_rlp::encode(&attestation);
        extra_data.extend_from_slice(buf.as_ref());
        current_header.extra_data = alloy_primitives::Bytes::from(extra_data);

        // Update metric: successfully assembled vote attestation
        use crate::metrics::{BscFinalityMetrics, BscVoteMetrics};
        use once_cell::sync::Lazy;
        static VOTE_METRICS: Lazy<BscVoteMetrics> = Lazy::new(BscVoteMetrics::default);
        static FINALITY_METRICS: Lazy<BscFinalityMetrics> = Lazy::new(BscFinalityMetrics::default);
        VOTE_METRICS.votes_attested_total.increment(votes.len() as u64);

        // Record normal-path finality latency: time from the source (finalized) block's
        // millisecond timestamp to when this attestation is assembled.
        // Equivalent to chain/finalized/latency/normal in geth (measured at assembly
        // time; justified_hash == source_hash == the block now being finalized).
        if let Some(source_header) = crate::shared::get_canonical_header_by_number(justified_number)
        {
            let now_ms = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let block_ms = calculate_millisecond_timestamp(&source_header);
            FINALITY_METRICS
                .finalized_latency_normal_ms
                .set(now_ms.saturating_sub(block_ms) as f64);
        }

        debug!(
            "Succeed to assemble vote attestation, votes={}, attestation={:?}",
            votes.len(),
            attestation
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chainspec::BscChainSpec, hardforks::bsc::BscHardfork};
    use reth_chainspec::{ChainSpecBuilder, ForkCondition};

    #[test]
    fn system_gas_reserve_matches_go_bsc() {
        let spec = BscChainSpec::from(crate::chainspec::bsc::bsc_mainnet());
        let parlia = Parlia::new(Arc::new(spec), 200);
        const FEYNMAN: u64 = 1_713_419_340;
        const MIDNIGHT: u64 = 1_713_484_800;
        for (name, parent, now, budgets) in [
            ("ordinary", Some(MIDNIGHT), MIDNIGHT + 1, [1_000_000, 6_000_000]),
            ("breathe", Some(MIDNIGHT - 1), MIDNIGHT, [20_000_000, 25_000_000]),
            ("before", Some(FEYNMAN - 2), FEYNMAN - 1, [20_000_000; 2]),
            ("activation", Some(FEYNMAN - 1), FEYNMAN, [20_000_000; 2]),
            ("missing", None, MIDNIGHT + 1, [20_000_000; 2]),
        ] {
            for (is_inturn, budget) in [true, false].into_iter().zip(budgets) {
                assert_eq!(
                    parlia.estimate_gas_reserved_for_system_txs(parent, 40_000_000, now, is_inturn),
                    budget,
                    "{name}, is_inturn={is_inturn}"
                );
            }
        }
    }

    #[test]
    fn pre_luban_non_epoch_rejects_extra_validator_bytes() {
        let chain_spec = Arc::new(BscChainSpec::from(ChainSpecBuilder::mainnet().build()));
        let parlia = Parlia::new(chain_spec, 200);
        let header = Header {
            number: 1,
            timestamp: 1,
            extra_data: alloy_primitives::Bytes::from(vec![
                0u8;
                EXTRA_VANITY_LEN + EXTRA_SEAL_LEN + 1
            ]),
            ..Default::default()
        };

        assert!(matches!(
            parlia.check_header_extra(&header),
            Err(ParliaConsensusError::InvalidHeaderExtraValidatorBytesLen {
                is_epoch: false,
                validator_bytes_len: 1,
            })
        ));
    }

    #[test]
    fn post_luban_non_epoch_allows_attestation_bytes() {
        let chain_spec = Arc::new(BscChainSpec::from(
            ChainSpecBuilder::mainnet()
                .with_fork(BscHardfork::Luban, ForkCondition::Block(0))
                .build(),
        ));
        let parlia = Parlia::new(chain_spec, 200);
        let header = Header {
            number: 1,
            timestamp: 1,
            extra_data: alloy_primitives::Bytes::from(vec![
                0u8;
                EXTRA_VANITY_LEN + EXTRA_SEAL_LEN + 64
            ]),
            ..Default::default()
        };

        assert!(parlia.check_header_extra(&header).is_ok());
    }

    #[test]
    fn mining_delay_last_block_in_turn_caps_to_period_div_5() {
        // last_block_in_turn: left_over applied first (2500 - 2000 = 500),
        // then cap to period/5 = 600; 500 <= 600 so result is 500.
        assert_eq!(apply_mining_delay_with_leftover(2500, 3000, 5, true, false, 2000), 500);
    }

    #[test]
    fn mining_delay_last_block_in_turn_capped() {
        // last_block_in_turn: left_over applied first (2500 - 100 = 2400),
        // then cap to period/5 = 600; 2400 > 600 so result is 600.
        assert_eq!(apply_mining_delay_with_leftover(2500, 3000, 5, true, false, 100), 600);
    }

    #[test]
    fn mining_delay_not_last_block_uses_full_period_cap() {
        // not last_block_in_turn: left_over applied first (3500 - 200 = 3300),
        // then cap to full period = 3000; result is 3000.
        assert_eq!(apply_mining_delay_with_leftover(3500, 3000, 5, false, false, 200), 3000);
    }

    #[test]
    fn mining_delay_floor_applies_when_the_window_is_fully_consumed() {
        // left_over (600) >= delay (500), so delay = 0, then the floor kicks in: result is 50.
        assert_eq!(apply_mining_delay_with_leftover(500, 3000, 5, false, true, 600), 50);
    }

    #[test]
    fn mining_delay_floor_covers_ordinary_in_turn_blocks_not_just_the_first() {
        // Regression, observed 2026-08-26 on a 3-validator net with turn_length=16: after a
        // stall the parent timestamp is old, so the raw delay is already 0. The floor used to
        // be gated on `first_block_in_turn`, leaving 15 blocks in 16 with a ZERO build window;
        // the payload job then returned an empty candidate, and an empty BSC block carries no
        // system transaction, so peers rejected it with `UnexpectedSystemTx`. The validator
        // re-entered the same path every ~3s, signing a different block for the same height.
        assert_eq!(apply_mining_delay_with_leftover(0, 450, 5, false, true, 0), 50);
        // Same for the last block of a turn, where the period/5 cap also applies.
        assert_eq!(apply_mining_delay_with_leftover(0, 450, 5, true, true, 0), 50);
    }

    #[test]
    fn bid_simulation_delay_ignores_turn_position() {
        // Bid simulation passes last_block_in_turn/enforce_min_delay as false regardless of
        // the actual turn position (go-bsc PR #3669): a last-in-turn block gets
        // the full period cap (2500 - 100 = 2400, under the 3000 cap) instead of
        // being squeezed to period/5 = 600 like local mining.
        assert_eq!(apply_mining_delay_with_leftover(2500, 3000, 5, false, false, 100), 2400);
        // And no floor: bid simulation only re-executes an already-built bid, so a fully
        // consumed delay legitimately stays 0.
        assert_eq!(apply_mining_delay_with_leftover(500, 3000, 5, false, false, 600), 0);
    }

    #[test]
    fn last_block_period_divisor_widens_the_build_window() {
        // At a 450ms period the default divisor of 5 leaves a 90ms build window for the last
        // block of a turn; go-bsc's 2 would leave 225ms. The raw delay (330 = 450 - a 120ms
        // reserve) exceeds every cap below, so the cap is what binds.
        assert_eq!(apply_mining_delay_with_leftover(330, 450, 5, true, false, 0), 90);
        assert_eq!(apply_mining_delay_with_leftover(330, 450, 4, true, false, 0), 112);
        assert_eq!(apply_mining_delay_with_leftover(330, 450, 3, true, false, 0), 150);
        // go-bsc's value.
        assert_eq!(apply_mining_delay_with_leftover(330, 450, 2, true, false, 0), 225);
    }

    #[test]
    fn last_block_period_divisor_of_one_disables_the_cap() {
        // Divisor 1 means the last block gets a full period, i.e. the same treatment as any
        // other block: the delay passes through uncapped.
        assert_eq!(apply_mining_delay_with_leftover(330, 450, 1, true, false, 0), 330);
        assert_eq!(
            apply_mining_delay_with_leftover(330, 450, 1, true, false, 0),
            apply_mining_delay_with_leftover(330, 450, 5, false, false, 0)
        );
    }

    #[test]
    fn last_block_period_divisor_is_inert_for_non_last_blocks() {
        // Only the last block of a turn is capped, so the divisor must not affect the others.
        for divisor in [1u64, 2, 5, 20] {
            assert_eq!(apply_mining_delay_with_leftover(330, 450, divisor, false, false, 0), 330);
        }
    }

    #[test]
    fn last_block_period_divisor_zero_cannot_divide_by_zero() {
        // `last_block_period_divisor()` clamps to 1..=20, but the pure function is called
        // directly by tests and could be called with 0 in future; `.max(1)` keeps it total.
        assert_eq!(apply_mining_delay_with_leftover(330, 450, 0, true, false, 0), 330);
    }

    #[test]
    fn last_block_period_divisor_still_respects_the_floor() {
        // Widening the cap must not remove the non-zero build window guarantee.
        for divisor in [1u64, 2, 5, 20] {
            assert_eq!(apply_mining_delay_with_leftover(0, 450, divisor, true, true, 0), 50);
        }
    }
}
