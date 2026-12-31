//! CAS20 journal access, gas accounting and frame-wide errors.
//! Mirrors go-bsc's contracts_stateful.go and cas20_gas.go.

use super::{access_list, observer::CallStats};
use crate::hardforks::bsc::BscHardfork;
use alloy_evm::EvmInternals;
use alloy_primitives::{Address, Bytes, Log, B256, U256};
use reth_revm::native_reads;
use revm::{
    bytecode::Bytecode,
    context::journaled_state::JournalLoadError,
    context_interface::cfg::GasParams,
    interpreter::{GasTracker, SStoreResult, StateLoad},
};
use std::sync::LazyLock;

// Preserve Jenner pricing until Amsterdam explicitly activates.
pub(crate) static STORAGE_GAS: LazyLock<GasParams> =
    LazyLock::new(|| GasParams::new_spec(BscHardfork::Jenner.into()));
pub(crate) static AMSTERDAM_GAS: LazyLock<GasParams> =
    LazyLock::new(|| GasParams::new_spec(BscHardfork::Amsterdam.into()));

// Every charge mirrors an existing EVM cost, so nothing a CAS20 call does is cheaper
// than the same work through bytecode (BEP-702 3.14). The values are go-bsc's `params`.
pub(crate) const WARM_STORAGE_READ_COST: u64 = 100;
pub(crate) const COPY_GAS: u64 = 3;
pub(crate) const MEMORY_GAS: u64 = 3;
pub(crate) const KECCAK256_GAS: u64 = 30;
pub(crate) const KECCAK256_WORD_GAS: u64 = 6;
pub(crate) const LOG_GAS: u64 = 375;
pub(crate) const LOG_TOPIC_GAS: u64 = 375;
pub(crate) const LOG_DATA_GAS: u64 = 8;
pub(crate) const CREATE_DATA_GAS: u64 = 200;
pub(crate) const CREATE_GAS: u64 = 32000;
pub(crate) const ECRECOVER_GAS: u64 = 3000;

/// A warm CALL plus the copy of one calldata word into the callee's input.
pub(crate) const CALLDATA_WORD_GAS: u64 = COPY_GAS + MEMORY_GAS;

pub(crate) type LoadResult<T> = Result<StateLoad<T>, JournalLoadError<String>>;

/// What a CAS20 call needs from the state: the journal, so every read warms and
/// every write is checkpointed with the frame, plus the block fields it consults.
pub trait Cas20State {
    /// Tracers observe attempted accesses even if the gas check prevents a journal load.
    fn trace_account(&self, _address: Address) {}
    fn trace_storage(&self, _address: Address, _key: U256) {}
    fn sload(&mut self, address: Address, key: U256, skip_cold_load: bool) -> LoadResult<U256>;
    fn sstore(
        &mut self,
        address: Address,
        key: U256,
        value: U256,
    ) -> Result<StateLoad<SStoreResult>, String>;
    /// Loads the account, warming it, and answers its code hash. A missing account
    /// answers the empty-code hash, which is all the callers distinguish.
    fn load_code_hash(&mut self, address: Address, skip_cold_load: bool) -> LoadResult<B256>;
    /// Unconditional lookup for RPC and code deposit after the account access was paid.
    fn code_hash(&mut self, address: Address) -> Result<StateLoad<B256>, String> {
        self.trace_account(address);
        self.load_code_hash(address, false).map_err(JournalLoadError::unwrap_db_error)
    }
    fn set_code(&mut self, address: Address, code: Bytecode) -> Result<(), String>;
    fn log(&mut self, log: Log);
    fn block_timestamp(&self) -> u64;
    fn chain_id(&self) -> u64;
}

impl Cas20State for EvmInternals<'_> {
    fn trace_account(&self, address: Address) {
        access_list::account(address);
        native_reads::account(address);
    }

    fn trace_storage(&self, address: Address, key: U256) {
        access_list::storage(address, key);
        native_reads::storage(address, key);
    }

    fn sload(&mut self, address: Address, key: U256, skip_cold_load: bool) -> LoadResult<U256> {
        // A slot read can also bring its owning account into the journal.
        let mut account = self
            .load_account_mut_skip_cold_load(address, skip_cold_load)
            .map_err(|e| e.map(|err| err.to_string()))?;
        account
            .data
            .sload(key, skip_cold_load)
            .map(|load| load.map(|slot| slot.present_value()))
            .map_err(|e| e.map(|err| err.to_string()))
    }

    fn sstore(
        &mut self,
        address: Address,
        key: U256,
        value: U256,
    ) -> Result<StateLoad<SStoreResult>, String> {
        self.trace_storage(address, key);
        EvmInternals::sstore(self, address, key, value).map_err(|e| e.to_string())
    }

    fn load_code_hash(&mut self, address: Address, skip_cold_load: bool) -> LoadResult<B256> {
        if skip_cold_load {
            return self
                .load_account_mut_skip_cold_load(address, true)
                .map(|load| load.map(|account| *account.code_hash()))
                .map_err(|e| e.map(|err| err.to_string()));
        }
        let acc = self.load_account(address).map_err(|e| e.to_string())?;
        Ok(StateLoad::new(acc.data.info.code_hash, acc.is_cold))
    }

    fn set_code(&mut self, address: Address, code: Bytecode) -> Result<(), String> {
        self.trace_account(address);
        self.touch_account(address).map_err(|e| e.to_string())?;
        EvmInternals::set_code(self, address, code).map_err(|e| e.to_string())
    }

    fn log(&mut self, log: Log) {
        EvmInternals::log(self, log)
    }

    fn block_timestamp(&self) -> u64 {
        EvmInternals::block_timestamp(self).saturating_to()
    }

    fn chain_id(&self) -> u64 {
        EvmInternals::chain_id(self)
    }
}

/// Frame gas budget; an unaffordable charge exhausts it.
#[derive(Debug)]
pub(crate) struct Meter {
    pub(crate) tracker: GasTracker,
    pub(crate) refund: i64,
}

impl Meter {
    pub(crate) fn new(limit: u64) -> Self {
        Self { tracker: GasTracker::new(limit, limit, 0), refund: 0 }
    }

    pub(crate) fn used(&self) -> u64 {
        self.tracker.limit().saturating_sub(self.tracker.remaining())
    }

    pub(crate) fn left(&self) -> u64 {
        self.tracker.remaining()
    }

    pub(crate) fn exhaust(&mut self) {
        self.tracker.spend_all();
    }

    fn charge(&mut self, cost: u64) -> bool {
        if !self.tracker.record_regular_cost(cost) {
            self.exhaust();
            return false;
        }
        true
    }
}

/// Shared accounting and errors for all contexts within one EVM frame.
pub(crate) struct Frame<'a> {
    pub(crate) amsterdam: bool,
    pub(crate) state: &'a mut dyn Cas20State,
    pub(crate) gas: Meter,
    /// What the call has done so far, for the observer; never consulted by the logic.
    pub(crate) stats: CallStats,
    out_of_gas: bool,
    /// Outranks out_of_gas at the exit: the frame had no business writing at all,
    /// whatever it could afford.
    write_protected: bool,
    /// A database failure. It is treated as out-of-gas for control flow and turned
    /// into a fatal precompile error at the exit, which aborts the transaction the
    /// way a database error inside the interpreter would.
    pub(crate) fatal: Option<String>,
}

impl<'a> Frame<'a> {
    pub(crate) fn new(state: &'a mut dyn Cas20State, gas_limit: u64) -> Self {
        Self {
            amsterdam: false,
            state,
            gas: Meter::new(gas_limit),
            stats: CallStats::default(),
            out_of_gas: false,
            write_protected: false,
            fatal: None,
        }
    }

    pub(crate) fn is_out_of_gas(&self) -> bool {
        self.out_of_gas
    }

    pub(crate) fn is_write_protected(&self) -> bool {
        self.write_protected
    }

    fn fail(&mut self, err: String) {
        self.fatal.get_or_insert(err);
        self.out_of_gas = true;
    }

    pub(crate) fn sstore(
        &mut self,
        address: Address,
        key: U256,
        value: U256,
    ) -> Option<StateLoad<SStoreResult>> {
        self.stats.sstores += 1;
        match self.state.sstore(address, key, value) {
            Ok(v) => Some(v),
            Err(e) => {
                self.fail(e);
                None
            }
        }
    }

    pub(crate) fn code_hash(&mut self, address: Address) -> Option<StateLoad<B256>> {
        match self.state.code_hash(address) {
            Ok(v) => Some(v),
            Err(e) => {
                self.fail(e);
                None
            }
        }
    }

    pub(crate) fn set_code(&mut self, address: Address, code: Bytecode) {
        if let Err(e) = self.state.set_code(address, code) {
            self.fail(e);
        }
    }
}

/// The environment handed to one CAS20 entry point.
pub(crate) struct Ctx<'f, 'a> {
    pub(crate) frame: &'f mut Frame<'a>,
    /// The callee address and the storage root of its state.
    pub(crate) self_addr: Address,
    /// msg.sender for this frame.
    pub(crate) caller: Address,
    /// True inside a STATICCALL or any read-only ancestor frame.
    pub(crate) read_only: bool,
    /// False for CALLCODE and DELEGATECALL, which would make self_addr something
    /// other than the genuine callee.
    pub(crate) direct_call: bool,
    /// The wei attached to the frame.
    pub(crate) value: U256,
    /// Per-frame, not stored: outside the bootstrap window the zero admin count
    /// freezes role mutation on its own (BEP-702 3.4).
    pub(crate) admin_renounced: bool,
}

impl<'f, 'a> Ctx<'f, 'a> {
    /// read_only is carried across: dropping it would let initCalls write during a
    /// STATICCALL.
    pub(crate) fn spawn_bootstrap(&mut self, self_addr: Address, caller: Address) -> Ctx<'_, 'a> {
        Ctx {
            frame: &mut *self.frame,
            self_addr,
            caller,
            read_only: self.read_only,
            direct_call: true,
            value: U256::ZERO,
            admin_renounced: false,
        }
    }

    /// An exhausted frame hands nothing back, whatever it had left when the
    /// charge it could not cover arrived; the meter says so from here on.
    pub(crate) fn mark_out_of_gas(&mut self) {
        self.frame.out_of_gas = true;
        self.frame.gas.exhaust();
    }

    pub(crate) fn out_of_gas(&self) -> bool {
        self.frame.out_of_gas
    }

    pub(crate) fn gas_left(&self) -> u64 {
        self.frame.gas.left()
    }

    pub(crate) fn block_time(&self) -> u64 {
        self.frame.state.block_timestamp()
    }

    pub(crate) fn chain_id(&self) -> u64 {
        self.frame.state.chain_id()
    }

    /// The handlers each check read_only first; this is what makes a missing check
    /// fail closed instead of writing inside a STATICCALL.
    pub(crate) fn mark_write_protected(&mut self) {
        self.frame.write_protected = true;
    }

    pub(crate) fn gas_params(&self) -> &'static GasParams {
        if self.frame.amsterdam {
            &AMSTERDAM_GAS
        } else {
            &STORAGE_GAS
        }
    }

    pub(crate) fn charge_state_gas(&mut self, cost: u64) -> bool {
        if self.out_of_gas() {
            return false;
        }
        if !self.frame.gas.tracker.record_state_cost(cost) {
            self.mark_out_of_gas();
            return false;
        }
        true
    }

    /// Where every CAS20 charge arrives. False means stop before the operation the
    /// charge pays for, as the interpreter checks gas before an opcode.
    pub(crate) fn charge_gas(&mut self, cost: u64) -> bool {
        if self.out_of_gas() {
            return false;
        }
        if !self.frame.gas.charge(cost) {
            self.mark_out_of_gas();
            return false;
        }
        true
    }

    /// The result must be honoured: an Approval log fits inside the 2,300 gas the
    /// EIP-2200 sentry leaves behind, so a refused write could still emit its event.
    pub(crate) fn add_log(&mut self, topics: Vec<B256>, data: Vec<u8>) -> bool {
        if self.read_only {
            self.mark_write_protected();
            return false;
        }
        if !self.charge_log(topics.len(), data.len()) {
            return false;
        }
        self.frame.state.log(Log::new_unchecked(self.self_addr, topics, Bytes::from(data)));
        true
    }

    /// What the reference contract pays to route one entry of an announce bundle or
    /// an initCalls array: a warm CALL plus the copy of that entry into the callee's
    /// input. Without it a shared tail could be dispatched N×M times for the price
    /// of one.
    pub(crate) fn charge_internal_dispatch(&mut self, call: &[u8]) -> bool {
        self.frame.stats.internal_calls += 1;
        self.frame.stats.internal_call_bytes += call.len() as u64;
        let words = (call.len() as u64).div_ceil(32);
        self.charge_gas(WARM_STORAGE_READ_COST + words * CALLDATA_WORD_GAS)
    }

    pub(crate) fn charge_calldata(&mut self, input: &[u8]) -> bool {
        let words = (input.len() as u64).div_ceil(32);
        if words == 0 {
            return true;
        }
        self.charge_gas(words * CALLDATA_WORD_GAS)
    }

    pub(crate) fn charge_keccak(&mut self, size: usize) -> bool {
        let words = (size as u64).div_ceil(32);
        let paid = self.charge_gas(KECCAK256_GAS + KECCAK256_WORD_GAS * words);
        if paid {
            self.frame.stats.keccaks += 1;
        }
        paid
    }

    pub(crate) fn charge_log(&mut self, topics: usize, data_len: usize) -> bool {
        self.charge_gas(LOG_GAS + LOG_TOPIC_GAS * topics as u64 + LOG_DATA_GAS * data_len as u64)
    }

    /// Pay the warm price before touching state. If the surcharge is unaffordable,
    /// revm may still serve a warm entry, including one from the transaction access list.
    fn metered_read<T>(
        &mut self,
        warm_cost: u64,
        cold_extra: u64,
        read: impl FnOnce(&mut dyn Cas20State, bool) -> LoadResult<T>,
    ) -> Option<T> {
        if !self.charge_gas(warm_cost) {
            return None;
        }
        let skip_cold_load = self.gas_left() < cold_extra;
        let load = match read(self.frame.state, skip_cold_load) {
            Ok(load) => load,
            Err(JournalLoadError::ColdLoadSkipped) => {
                self.mark_out_of_gas();
                return None;
            }
            Err(JournalLoadError::DBError(err)) => {
                self.frame.fail(err);
                return None;
            }
        };
        if load.is_cold && !self.charge_gas(cold_extra) {
            return None;
        }
        Some(load.data)
    }

    pub(crate) fn charge_account_access(&mut self, addr: Address) -> Option<B256> {
        if self.out_of_gas() {
            return None;
        }
        self.frame.state.trace_account(addr);
        let extra = self.gas_params().cold_account_additional_cost();
        self.metered_read(WARM_STORAGE_READ_COST, extra, |state, skip| {
            state.load_code_hash(addr, skip)
        })
    }

    pub(crate) fn sload(&mut self, address: Address, key: U256) -> Option<U256> {
        if self.out_of_gas() {
            return None;
        }
        self.frame.stats.sloads += 1;
        self.frame.state.trace_storage(address, key);
        // CAS20 storage reads keep the Jenner schedule on both forks.
        let warm = STORAGE_GAS.warm_storage_read_cost();
        self.metered_read(warm, STORAGE_GAS.cold_storage_cost() - warm, |state, skip| {
            state.sload(address, key, skip)
        })
    }

    /// The creation cost is owed even at a prefunded address: balance alone does not
    /// make an account a contract.
    pub(crate) fn charge_code_write(&mut self, addr: Address, code: &[u8]) -> bool {
        if self.read_only {
            self.mark_write_protected();
            return false;
        }
        let mut cost = CREATE_DATA_GAS * code.len() as u64;
        let Some(hash) = self.frame.code_hash(addr) else { return false };
        if self.frame.amsterdam {
            let params = self.gas_params();
            let mut state_cost = params.code_deposit_state_gas(code.len());
            let mut execution_cost = 0;
            if had_no_code(hash.data) {
                execution_cost = params.tx_create_access_cost();
                state_cost += params.create_state_gas();
            }
            return self.charge_gas(execution_cost) &&
                self.charge_state_gas(state_cost) &&
                self.charge_keccak(code.len());
        }
        if had_no_code(hash.data) {
            cost += CREATE_GAS;
        }
        self.charge_gas(cost) && self.charge_keccak(code.len())
    }

    /// EIP-2200's reentrancy guard, which is what makes transfer()/send() safe: a
    /// CAS20 token writes state without SSTORE, so it applies the check itself.
    pub(crate) fn sstore_sentry(&self) -> bool {
        self.gas_left() > STORAGE_GAS.call_stipend()
    }
}

/// No code at all is the condition under which writing code owes the
/// account-creation cost.
pub(crate) fn had_no_code(code_hash: B256) -> bool {
    code_hash == B256::ZERO || code_hash == alloy_primitives::KECCAK256_EMPTY
}
