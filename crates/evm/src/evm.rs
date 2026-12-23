//! Native EVM adapter used by the BSC executor and RPCs.

use crate::{
    env::BscEvmEnv,
    hardfork::BscHardfork,
    system::bsc_tx_registry,
    types::{BscEvmTypes, BscRuntime},
};
use alloy_consensus::{transaction::Recovered, TxEip8141};
use alloy_eips::eip8141::{Frame, FrameReceipt};
use alloy_primitives::{Address, Bytes, Log, U256};
use evm2::{
    ethereum::{eip8141::FrameGas, TxEnvelope},
    evm::{
        precompile::PrecompileProvider, AccountInfo, Cache, DynDatabase, InterpreterRunner,
        PendingState,
    },
    interpreter::{GasTracker, InstrStop, Interpreter, Message, MessageKind, MessageResult},
    precompiles::{MovePrecompileError, PrecompileId},
    ExecutedTx, ExecutionConfig, Inspector, TxResult, TxResultWithState,
};
use reth_evm::{execute::map_handler_error, BlockExecutionError, Evm, FrameValidationResult};
use std::sync::Arc;

/// BSC EVM with consensus guards retained when RPC installs an inspector.
#[derive(Debug)]
pub struct BscEvm<'a> {
    /// Request-local metadata used by block finalization.
    pub env: BscEvmEnv,
    /// Native execution state. Install inspectors through this wrapper's [`Evm`] implementation.
    pub inner: evm2::Evm<'a, BscEvmTypes>,
    installed_inspector: Option<InstalledInspector>,
}

impl<'a> BscEvm<'a> {
    /// Constructs the EVM with the chain's fork-specific precompile provider.
    pub fn new(
        env: BscEvmEnv,
        db: impl DynDatabase + 'a,
        precompiles: impl PrecompileProvider<BscEvmTypes> + 'a,
        is_system_contract: fn(&Address) -> bool,
    ) -> Self {
        let mut inner = evm2::Evm::new_with_execution_config_and_ext(
            ExecutionConfig::for_spec_and_version(env.spec, env.version),
            env.spec,
            env.block,
            bsc_tx_registry(env.spec.into()),
            db,
            precompiles,
            BscRuntime { is_system_contract, ..Default::default() },
        );
        if env.spec >= BscHardfork::Pasteur {
            // Empty STATICCALLs never reach an interpreter runner. Install a frame-only
            // observer for those, keeping per-opcode inspection disabled during import.
            inner.set_inspector(GuardedInspector(evm2::NoopInspector::default()));
            inner.set_interpreter_runner(CoinbaseGuard);
        }
        Self { inner, env, installed_inspector: None }
    }

    /// Returns the opcode-visible block environment.
    pub fn block(&self) -> &evm2::env::BlockEnv<BscEvmTypes> {
        self.inner.block()
    }

    /// Executes an explicitly constructed Parlia system transaction with a detached result.
    pub fn transact_system_transaction(
        &mut self,
        tx: &Recovered<TxEnvelope>,
    ) -> Result<TxResultWithState<BscEvmTypes>, BlockExecutionError> {
        let previous = core::mem::replace(&mut self.inner.ext_mut().system_transaction, true);
        let result = Evm::transact(&mut self.inner, tx);
        self.inner.ext_mut().system_transaction = previous;
        result
    }
}

impl Evm for BscEvm<'_> {
    type EvmTypes = BscEvmTypes;
    type Transaction = TxEnvelope;

    fn transact(
        &mut self,
        tx: &Recovered<TxEnvelope>,
    ) -> Result<TxResultWithState<BscEvmTypes>, BlockExecutionError> {
        Evm::transact(&mut self.inner, tx)
    }
    fn transact_commit(
        &mut self,
        tx: &Recovered<TxEnvelope>,
    ) -> Result<TxResult<BscEvmTypes>, BlockExecutionError> {
        Evm::transact_commit(&mut self.inner, tx)
    }
    fn transact_result(
        &mut self,
        tx: &Recovered<TxEnvelope>,
    ) -> Result<TxResult<BscEvmTypes>, BlockExecutionError> {
        Evm::transact_result(&mut self.inner, tx)
    }
    fn transact_with_inspector<I: Inspector<BscEvmTypes> + 'static>(
        &mut self,
        tx: &Recovered<TxEnvelope>,
        inspector: I,
    ) -> Result<(I, TxResultWithState<BscEvmTypes>), BlockExecutionError> {
        let previous = core::mem::replace(&mut self.inner.ext_mut().trace_replay, true);
        let result = Evm::transact_with_inspector(&mut self.inner, tx, GuardedInspector(inspector));
        self.inner.ext_mut().trace_replay = previous;
        result.map(|(GuardedInspector(inspector), result)| (inspector, result))
    }
    fn transact_result_with_inspector<I: Inspector<BscEvmTypes>>(
        &mut self,
        tx: &Recovered<TxEnvelope>,
        inspector: &mut I,
    ) -> Result<TxResult<BscEvmTypes>, BlockExecutionError> {
        let previous = core::mem::replace(&mut self.inner.ext_mut().trace_replay, true);
        let result = Evm::transact_result_with_inspector(
            &mut self.inner,
            tx,
            &mut GuardedInspector(inspector),
        );
        self.inner.ext_mut().trace_replay = previous;
        result
    }

    fn validate_frame_prefix_with_inspector<I: Inspector<BscEvmTypes>>(
        &mut self,
        tx: &Recovered<TxEnvelope>,
        prefix_end: usize,
        inspector: I,
    ) -> (I, Result<FrameValidationResult, BlockExecutionError>) {
        // Validation uses the ordinary fork-gated registry, without RPC replay fee credits.
        let (GuardedInspector(inspector), result) = Evm::validate_frame_prefix_with_inspector(
            &mut self.inner,
            tx,
            prefix_end,
            GuardedInspector(inspector),
        );
        (inspector, result)
    }

    fn set_inspector<I: Inspector<BscEvmTypes> + 'static>(&mut self, inspector: I) {
        let previous_trace_replay = self
            .installed_inspector
            .as_ref()
            .map_or(self.inner.ext().trace_replay, |installed| installed.previous_trace_replay);
        self.installed_inspector = Some(InstalledInspector {
            previous_trace_replay,
            unwrap: GuardedInspector::<I>::unwrap,
        });
        self.inner.ext_mut().trace_replay = true;
        self.inner.set_inspector(GuardedInspector(inspector));
    }
    unsafe fn with_inspector<I, R>(&mut self, f: impl FnOnce(&mut I) -> R) -> Option<R>
    where
        I: Inspector<BscEvmTypes> + 'static,
    {
        // SAFETY: the caller guarantees I has no lifetime parameters; the guard adds none.
        unsafe {
            Evm::with_inspector::<GuardedInspector<I>, R>(&mut self.inner, |guard| f(&mut guard.0))
        }
    }
    fn take_inspector(&mut self) -> Option<Box<dyn Inspector<BscEvmTypes> + '_>> {
        let installed = self.installed_inspector.take()?;
        self.inner.ext_mut().trace_replay = installed.previous_trace_replay;
        let inspector = self.inner.clear_inspector()?;
        if self.env.spec >= BscHardfork::Pasteur {
            self.inner.set_inspector(GuardedInspector(evm2::NoopInspector::default()));
        }
        Some((installed.unwrap)(inspector))
    }
    fn state_db_mut(&mut self) -> &mut dyn DynDatabase {
        Evm::state_db_mut(&mut self.inner)
    }
    fn commit_state(&mut self, state: &PendingState) {
        Evm::commit_state(&mut self.inner, state)
    }
    fn take_state_cache(&mut self) -> Cache {
        Evm::take_state_cache(&mut self.inner)
    }
    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        Evm::precompile_ids(&self.inner)
    }
    fn has_precompile(&self, address: &Address) -> bool {
        Evm::has_precompile(&self.inner, address)
    }
    fn account_info(
        &mut self,
        address: &Address,
    ) -> Result<Option<AccountInfo>, BlockExecutionError> {
        Evm::account_info(&mut self.inner, address)
    }
    fn move_precompiles(
        &mut self,
        moves: impl IntoIterator<Item = (Address, Address)>,
    ) -> Result<(), MovePrecompileError> {
        Evm::move_precompiles(&mut self.inner, moves)
    }
    fn transact_and_discard<R>(
        &mut self,
        tx: &Recovered<TxEnvelope>,
        observe: impl FnOnce(&ExecutedTx<'_, '_, BscEvmTypes>) -> R,
    ) -> Result<R, BlockExecutionError> {
        let executed = self.inner.transact(tx).map_err(map_handler_error)?;
        Ok(observe(&executed))
    }
}

/// Only bytecode execution at the beneficiary is forbidden; value transfers and precompiles
/// retain their normal behavior. The runner avoids per-opcode inspection on the import path.
#[derive(Debug)]
struct CoinbaseGuard;

impl InterpreterRunner<BscEvmTypes> for CoinbaseGuard {
    fn run<'frame, 'host>(
        &self,
        interpreter: &mut Interpreter<'frame, 'host, BscEvmTypes>,
        host: &mut evm2::Evm<'host, BscEvmTypes>,
    ) -> Option<InstrStop> {
        (interpreter.message().destination == host.block().beneficiary)
            .then_some(InstrStop::PrecompileError)
    }
}

#[derive(Debug)]
struct InstalledInspector {
    previous_trace_replay: bool,
    unwrap: UnwrapInspector,
}

type UnwrapInspector =
    for<'a> fn(Box<dyn Inspector<BscEvmTypes> + 'a>) -> Box<dyn Inspector<BscEvmTypes> + 'a>;

struct GuardedInspector<I>(I);

impl<I: Inspector<BscEvmTypes> + 'static> GuardedInspector<I> {
    fn unwrap(
        inspector: Box<dyn Inspector<BscEvmTypes> + '_>,
    ) -> Box<dyn Inspector<BscEvmTypes> + '_> {
        if evm2::evm::NonStaticAny::type_id(&*inspector) != core::any::TypeId::of::<Self>() {
            return inspector;
        }
        // SAFETY: the type ID matches the guard, which only wraps a 'static inspector.
        let guarded = unsafe { Box::from_raw(Box::into_raw(inspector).cast::<Self>()) };
        Box::new(guarded.0)
    }
}

impl<I: Inspector<BscEvmTypes>> Inspector<BscEvmTypes> for GuardedInspector<I> {
    fn inspector_config(&self) -> evm2::InspectorConfig {
        self.0.inspector_config()
    }

    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, BscEvmTypes>) {
        self.0.initialize_interp(interp);
        if interp.host().config_spec_id() >= BscHardfork::Pasteur &&
            interp.message().destination == interp.host().block().beneficiary
        {
            interp.set_stop(InstrStop::PrecompileError);
        }
    }
    fn step(&mut self, interp: &mut Interpreter<'_, '_, BscEvmTypes>) {
        self.0.step(interp);
    }
    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, BscEvmTypes>) {
        self.0.step_end(interp);
    }
    fn log(&mut self, log: &Log, host: &mut evm2::Evm<'_, BscEvmTypes>) {
        self.0.log(log, host);
    }
    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, BscEvmTypes>,
        message: &mut Message<BscEvmTypes>,
    ) -> Option<MessageResult<BscEvmTypes>> {
        let result = self.0.call(interp, message);
        // Go enters Run even on an empty STATICCALL. Ordinary value transfers skip Run.
        let host = interp.host();
        if message.kind == MessageKind::StaticCall &&
            message.code.is_empty() &&
            host.config_spec_id() >= BscHardfork::Pasteur &&
            message.destination == host.block().beneficiary &&
            message.depth <= host.initial_call_depth() + evm2::constants::CALL_DEPTH_LIMIT &&
            !host.precompiles().contains(&message.call_target)
        {
            let mut gas = GasTracker::new_with_execution_gas_and_reservoir(
                message.gas_limit,
                message.reservoir,
            );
            gas.spend_all();
            return Some(MessageResult::<BscEvmTypes> {
                stop: InstrStop::PrecompileError,
                gas,
                ..Default::default()
            })
        }
        result
    }
    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, BscEvmTypes>,
        message: &Message<BscEvmTypes>,
        result: &mut MessageResult<BscEvmTypes>,
    ) {
        self.0.call_end(interp, message, result);
    }
    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, BscEvmTypes>,
        message: &mut Message<BscEvmTypes>,
    ) -> Option<MessageResult<BscEvmTypes>> {
        self.0.create(interp, message)
    }
    fn create_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, BscEvmTypes>,
        message: &Message<BscEvmTypes>,
        result: &mut MessageResult<BscEvmTypes>,
    ) {
        self.0.create_end(interp, message, result);
    }
    fn selfdestruct(
        &mut self,
        contract: &Address,
        target: &Address,
        value: &U256,
        host: &mut evm2::Evm<'_, BscEvmTypes>,
    ) {
        self.0.selfdestruct(contract, target, value, host);
    }

    fn frame_transaction_start(
        &mut self,
        tx: &Arc<TxEip8141>,
        gas: &FrameGas,
        host: &mut evm2::Evm<'_, BscEvmTypes>,
    ) {
        self.0.frame_transaction_start(tx, gas, host);
    }

    fn frame_start(&mut self, index: usize, frame: &Frame, host: &mut evm2::Evm<'_, BscEvmTypes>) {
        self.0.frame_start(index, frame, host);
    }

    fn frame_end(
        &mut self,
        index: usize,
        receipt: &FrameReceipt,
        output: &Bytes,
        stop: InstrStop,
        host: &mut evm2::Evm<'_, BscEvmTypes>,
    ) {
        self.0.frame_end(index, receipt, output, stop, host);
    }

    fn frame_transaction_end(
        &mut self,
        result: &TxResult<BscEvmTypes>,
        host: &mut evm2::Evm<'_, BscEvmTypes>,
    ) {
        self.0.frame_transaction_end(result, host);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hardfork::BscHardfork, SYSTEM_ADDRESS};
    use alloy_consensus::TxLegacy;
    use alloy_primitives::{address, Bytes, TxKind};
    use evm2::{bytecode::Bytecode, env::BlockEnv, evm::InMemoryDB, Precompiles};

    const VALIDATOR: Address = address!("1111111111111111111111111111111111111111");
    const CONTRACT: Address = address!("0000000000000000000000000000000000001000");
    const USER: Address = address!("2222222222222222222222222222222222222222");

    fn evm(db: InMemoryDB) -> BscEvm<'static> {
        evm_at(db, BscHardfork::Pasteur)
    }

    fn evm_at(db: InMemoryDB, fork: BscHardfork) -> BscEvm<'static> {
        BscEvm::new(
            BscEvmEnv::new(
                fork,
                BlockEnv::<BscEvmTypes> {
                    beneficiary: VALIDATOR,
                    gas_limit: U256::from(30_000_000),
                    ..Default::default()
                },
                56,
                0,
            ),
            db,
            Precompiles::base(evm2::SpecId::OSAKA),
            |to| *to == CONTRACT,
        )
    }

    fn db() -> InMemoryDB {
        let mut db = InMemoryDB::default();
        for who in [VALIDATOR, USER] {
            db.insert_account_info(
                &who,
                AccountInfo::default().with_balance(U256::from(1_000_000)),
            );
        }
        db
    }

    fn system_tx() -> Recovered<TxEnvelope> {
        Recovered::new_unchecked(
            TxEnvelope::Legacy(TxLegacy {
                gas_limit: i64::MAX as u64,
                chain_id: Some(999),
                nonce: 999,
                to: TxKind::Call(CONTRACT),
                value: U256::from(7),
                ..Default::default()
            }),
            VALIDATOR,
        )
    }

    #[derive(Default)]
    struct Noop;
    impl Inspector<BscEvmTypes> for Noop {
        fn inspector_config(&self) -> evm2::InspectorConfig {
            evm2::InspectorConfig::without_steps()
        }
    }

    #[test]
    fn parlia_transfer_bypasses_tx_checks_but_increments_actual_nonce() {
        let mut evm = evm(db());
        let result = evm.transact_commit(&system_tx()).unwrap();
        assert!(result.status);
        assert_eq!(result.tx_gas_used(), 0);
        assert_eq!(result.refunded, 0);
        let validator = evm.account_info(&VALIDATOR).unwrap().unwrap();
        assert_eq!(validator.nonce, 1);
        assert_eq!(validator.balance, U256::from(999_993));
        assert_eq!(evm.account_info(&CONTRACT).unwrap().unwrap().balance, U256::from(7));
        assert!(evm.account_info(&SYSTEM_ADDRESS).unwrap().is_none());
    }

    #[test]
    fn system_revert_keeps_nonce_without_value_or_fees() {
        let mut db = db();
        db.insert_account_info(
            &CONTRACT,
            AccountInfo::default()
                .with_code(Bytecode::new_legacy(Bytes::from_static(&[0x60, 0, 0x60, 0, 0xfd]))),
        );
        let mut evm = evm(db);
        let result = evm.transact_commit(&system_tx()).unwrap();
        assert!(!result.status);
        assert_eq!(result.refunded, 0);
        let validator = evm.account_info(&VALIDATOR).unwrap().unwrap();
        assert_eq!(validator.nonce, 1);
        assert_eq!(validator.balance, U256::from(1_000_000));
        assert_eq!(evm.account_info(&CONTRACT).unwrap().unwrap().balance, U256::ZERO);
        assert!(evm.account_info(&SYSTEM_ADDRESS).unwrap().is_none());
    }

    #[test]
    fn system_storage_clear_receives_no_refund() {
        let mut db = db();
        db.insert_account_info(
            &CONTRACT,
            AccountInfo::default()
                .with_code(Bytecode::new_legacy(Bytes::from_static(&[0x60, 0, 0x60, 0, 0x55, 0]))),
        );
        db.insert_account_storage(&CONTRACT, &U256::ZERO, &U256::from(1));
        let mut evm = evm(db);
        let result = evm.transact_commit(&system_tx()).unwrap();
        assert!(result.status);
        assert_eq!(result.refunded, 0);
        assert_eq!(result.tx_gas_used(), 5006);
    }

    #[test]
    fn explicit_system_mode_does_not_leak_to_next_transaction() {
        let mut evm = evm(db());
        let tx = Recovered::new_unchecked(system_tx().into_inner(), USER);
        let result = evm.transact_system_transaction(&tx).unwrap();
        evm.commit_state(&result.pending_state);
        assert!(!evm.inner.ext().system_transaction);
        assert!(evm.transact(&tx).is_err(), "ordinary oversized transaction must fail");
    }

    #[test]
    fn trace_replay_credits_value_without_destroying_previous_balance() {
        let mut evm = evm(db());
        let (_, result) = evm.transact_with_inspector(&system_tx(), Noop).unwrap();
        assert!(result.result.status);
        evm.commit_state(&result.pending_state);
        let validator = evm.account_info(&VALIDATOR).unwrap().unwrap();
        assert_eq!(validator.balance, U256::from(1_000_000));
        assert_eq!(validator.nonce, 1);
        assert!(!evm.inner.ext().trace_replay);
    }

    #[test]
    fn staticcall_to_empty_coinbase_obeys_pasteur_with_and_without_tracing() {
        for (fork, success) in [(BscHardfork::Mendel, 1), (BscHardfork::Pasteur, 0)] {
            for inspected in [false, true] {
                let mut state = db();
                // STATICCALL(gas(), coinbase(), 0, 0, 0, 0), return the success word.
                let code = alloy_primitives::hex!("6000600060006000415afa60005260206000f3");
                state.insert_account_info(
                    &CONTRACT,
                    AccountInfo::default()
                        .with_code(Bytecode::new_legacy(Bytes::copy_from_slice(&code))),
                );
                let mut evm = evm_at(state, fork);
                let tx = Recovered::new_unchecked(
                    TxEnvelope::Legacy(TxLegacy {
                        chain_id: Some(56),
                        gas_limit: 100_000,
                        gas_price: 1,
                        to: TxKind::Call(CONTRACT),
                        ..Default::default()
                    }),
                    USER,
                );
                let result = if inspected {
                    evm.transact_with_inspector(&tx, Noop).unwrap().1
                } else {
                    evm.transact(&tx).unwrap()
                };
                assert!(result.result.status);
                assert_eq!(
                    result.result.output.as_ref(),
                    U256::from(success).to_be_bytes::<32>(),
                    "{fork:?}, inspected={inspected}"
                );
            }
        }
    }

    #[test]
    fn coinbase_bytecode_guard_applies_with_and_without_inspection() {
        for inspected in [false, true] {
            let mut db = db();
            db.insert_account_info(
                &VALIDATOR,
                AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[
                    0x60, 1, 0x60, 0, 0x55, 0,
                ]))),
            );
            let mut evm = evm(db);
            let tx = Recovered::new_unchecked(
                TxEnvelope::Legacy(TxLegacy {
                    chain_id: Some(56),
                    gas_limit: 100_000,
                    gas_price: 1,
                    to: TxKind::Call(VALIDATOR),
                    ..Default::default()
                }),
                USER,
            );
            let result = if inspected {
                evm.transact_with_inspector(&tx, Noop).unwrap().1
            } else {
                evm.transact(&tx).unwrap()
            };
            assert_eq!(result.result.stop, InstrStop::PrecompileError, "inspected={inspected}");
            assert_eq!(result.result.tx_gas_used(), 100_000);
            evm.commit_state(&result.pending_state);
            assert_eq!(
                evm.inner.overlay_db_mut().get_storage(&VALIDATOR, &U256::ZERO).unwrap(),
                U256::ZERO
            );
        }
    }

    #[test]
    fn borrowed_inspection_preserves_pasteur_guard_and_discards_changes() {
        let mut db = db();
        db.insert_account_info(
            &VALIDATOR,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0x00]))),
        );
        let mut evm = evm(db);
        let tx = Recovered::new_unchecked(
            TxEnvelope::Legacy(TxLegacy {
                chain_id: Some(56),
                gas_limit: 100_000,
                gas_price: 1,
                to: TxKind::Call(VALIDATOR),
                ..Default::default()
            }),
            USER,
        );
        let result = evm.transact_result_with_inspector(&tx, &mut Noop).unwrap();
        assert_eq!(result.stop, InstrStop::PrecompileError);
        assert_eq!(evm.account_info(&USER).unwrap().unwrap().nonce, 0);
        assert!(!evm.inner.ext().trace_replay);
    }

    #[test]
    fn frame_prefix_cannot_bypass_the_disabled_registry() {
        use evm2::registry::HandlerError;
        use reth_evm::BlockValidationError;

        let mut evm = evm_at(db(), BscHardfork::Hooke);
        let tx = Recovered::new_unchecked(
            TxEnvelope::Eip8141(TxEip8141 { sender: USER, chain_id: 56, ..Default::default() }),
            USER,
        );
        evm.set_inspector(Noop);
        let (_, result) = evm.validate_frame_prefix_with_inspector(&tx, 1, Noop);
        let assert_disabled = |error: BlockExecutionError| {
            let Some(BlockValidationError::Other(reason)) = error.as_validation() else {
                panic!("unexpected frame error: {error:?}");
            };
            assert_eq!(
                reason.downcast_ref::<HandlerError>(),
                Some(&HandlerError::UnsupportedTransactionType(6))
            );
        };
        assert_disabled(result.unwrap_err());
        assert!(evm.take_inspector().is_some());
        assert_disabled(evm.transact_result_with_inspector(&tx, &mut Noop).unwrap_err());
        assert!(!evm.inner.ext().trace_replay);
        assert_eq!(evm.account_info(&USER).unwrap().unwrap().nonce, 0);
    }

    #[test]
    fn inspector_lifecycle_restores_trace_mode_and_exposes_original_type() {
        assert_eq!(GuardedInspector(Noop).inspector_config(), Noop.inspector_config());
        for trace_replay in [false, true] {
            let mut evm = evm(db());
            evm.inner.ext_mut().trace_replay = trace_replay;
            evm.set_inspector(Noop);
            evm.set_inspector(Noop);
            // SAFETY: Noop has no lifetime parameters.
            assert_eq!(unsafe { evm.with_inspector::<Noop, _>(|_| 7) }, Some(7));
            // SAFETY: GuardedInspector<Noop> has no lifetime parameters.
            assert_eq!(unsafe { evm.with_inspector::<GuardedInspector<Noop>, _>(|_| 7) }, None);
            let inspector = evm.take_inspector().unwrap();
            assert_eq!(
                evm2::evm::NonStaticAny::type_id(&*inspector),
                core::any::TypeId::of::<Noop>()
            );
            drop(inspector);
            assert_eq!(evm.inner.ext().trace_replay, trace_replay);
            assert!(evm.take_inspector().is_none());
        }
    }
}
