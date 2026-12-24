//! BSC transaction rules for evm2.
//!
//! Block finalization, protocol system transactions, and fork-specific precompiles are supplied
//! by the block executor. This registry executes ordinary transactions with BSC fee settlement
//! and authorization rules.

pub mod env;
pub mod evm;
pub mod hardfork;
pub mod system;
pub mod types;

use alloy_consensus::Transaction;
use alloy_eips::eip8141::{
    Frame, FrameMode, DEFAULT_ACCOUNT, LEANSPHINCS_VERIFIER, SECP256K1_VERIFIER,
};
use alloy_primitives::{address, Address, U256};
use evm2::{
    ethereum::{
        self, eip1559, eip2930, eip4844, eip7702,
        eip8141::{FrameHandler, PreparedFrameTx},
        legacy, LazyTxEip7702, PreparedTx, TxEnvelope,
    },
    evm::handler::{GasSettlement, TxHandlerHooks},
    registry::{handler, HandlerError, HandlerResult, TxRegistry, TxRequest},
    Evm, EvmFeatures, EvmTypes, SpecId, TxResult,
};

/// BSC fee collector; Parlia distributes these fees during block finalization.
pub const SYSTEM_ADDRESS: Address = address!("fffffffffffffffffffffffffffffffffffffffe");

/// Nano authorities that cannot receive EIP-7702 delegations.
pub const NANO_BLACKLIST: [Address; 3] = [
    address!("489A8756C18C0b8B24EC2a2b9FF3D4d447F79BEc"),
    address!("Fd6042Df3D74ce9959922FeC559d7995F3933c55"),
    address!("db789Eb5BDb4E559beD199B8b82dED94e1d056C9"),
];

/// Builds the registry for ordinary BSC transactions under the inherited Ethereum specification.
pub fn bsc_user_tx_registry<T: EvmTypes<Tx = TxEnvelope>>(
    spec: SpecId,
) -> TxRegistry<T, TxResult<T>> {
    let mut registry = TxRegistry::new().with_handler(
        0,
        TxEnvelope::as_legacy,
        handler(legacy::prepare_with_hooks::<T, BscHooks>, legacy::execute_prepared::<T, BscHooks>),
    );
    if spec.enables(SpecId::BERLIN) {
        registry.register(
            1,
            TxEnvelope::as_eip2930,
            handler(
                eip2930::prepare_with_hooks::<T, BscHooks>,
                eip2930::execute_prepared::<T, BscHooks>,
            ),
        );
    }
    if spec.enables(SpecId::LONDON) {
        registry.register(
            2,
            TxEnvelope::as_eip1559,
            handler(
                eip1559::prepare_with_hooks::<T, BscHooks>,
                eip1559::execute_prepared::<T, BscHooks>,
            ),
        );
    }
    if spec.enables(SpecId::CANCUN) {
        registry.register(
            3,
            TxEnvelope::as_eip4844,
            handler(
                eip4844::prepare_with_hooks::<T, BscHooks>,
                eip4844::execute_prepared::<T, BscHooks>,
            ),
        );
    }
    if spec.enables(SpecId::PRAGUE) {
        registry.register(
            4,
            TxEnvelope::as_eip7702,
            handler(eip7702::prepare_with_hooks::<T, BscHooks>, execute_authorizations::<T>),
        );
    }
    if spec.enables(SpecId::BOGOTA) {
        registry.register(6, TxEnvelope::as_eip8141, FrameHandler::<BscHooks>::new());
    }
    registry
}

struct BscHooks;

/// Limit local authorization to native proofs over the signing hash. EVM2 verifies
/// each signature and matches the claim to the account's stored verifier and key.
fn local_authorizer<T: EvmTypes>(
    host: &mut Evm<'_, T>,
    sender: Address,
    proof: &Frame,
    verify: &Frame,
) -> HandlerResult<bool> {
    let address = verify.resolved_target(sender);
    if verify.mode != FrameMode::Verify ||
        !verify.data.is_empty() ||
        !verify.value.is_zero() ||
        host.precompiles().contains(&address) ||
        proof.protocol_signature_len(sender) == 0 ||
        !proof.proof().is_some_and(|claim| claim.uses_signing_hash())
    {
        return Ok(false);
    }
    let verifier = proof.resolved_target(sender);
    let mut account = host.state_mut().account(&address)?;
    if account.is_empty_code_hash() {
        return Ok(verifier == SECP256K1_VERIFIER &&
            proof.proof().is_some_and(|claim| claim.key == address.into_word().as_slice()));
    }
    let code = account.load_code()?;
    Ok(matches!(verifier, SECP256K1_VERIFIER | LEANSPHINCS_VERIFIER) &&
        code.is_ecdsa_disabled() &&
        code.eip7702_address() == Some(DEFAULT_ACCOUNT))
}

impl<T: EvmTypes<Tx = TxEnvelope>> TxHandlerHooks<T> for BscHooks {
    fn before_frame_execution(
        host: &mut Evm<'_, T>,
        envelope: &TxEnvelope,
        _prepared: &PreparedFrameTx,
    ) -> HandlerResult<()> {
        let tx = envelope.as_eip8141().ok_or(HandlerError::WrongTransactionType { expected: 6 })?;
        let unsupported = HandlerError::UnsupportedTransactionType(6);
        if host.version().chain_id != hardfork::FRAME_TEST_CHAIN_ID ||
            !tx.blob_versioned_hashes.is_empty()
        {
            return Err(unsupported);
        }

        // The isolated profile permits a sender-paid transfer or a distinct sponsor.
        // Neither approver may execute arbitrary contract code.
        let sender = tx.sender;
        let bodies = match tx.frames.as_slice() {
            [proof, sponsor, verify, pay, rest @ ..]
                if verify.resolved_target(sender) == sender &&
                    verify.allowed_scope().is_execution() &&
                    pay.resolved_target(sender) != sender &&
                    pay.allowed_scope().is_payment() &&
                    local_authorizer(host, sender, proof, verify)? &&
                    local_authorizer(host, sender, sponsor, pay)? =>
            {
                rest
            }
            [proof, verify, rest @ ..]
                if verify.resolved_target(sender) == sender &&
                    verify.allowed_scope().is_execution_and_payment() &&
                    local_authorizer(host, sender, proof, verify)? =>
            {
                rest
            }
            _ => return Err(unsupported),
        };
        // A single transfer or a linked pair for atomic rollback tests.
        if !matches!(bodies, [_]) && !matches!(bodies, [first, _] if first.is_atomic_batch()) {
            return Err(unsupported);
        }
        for body in bodies {
            let recipient = body.resolved_target(sender);
            if body.mode != FrameMode::Sender ||
                !body.data.is_empty() ||
                body.value.is_zero() ||
                host.precompiles().contains(&recipient) ||
                !host.state_mut().account(&recipient)?.is_empty_code_hash()
            {
                return Err(unsupported);
            }
        }
        Ok(())
    }

    fn settle_frame_transaction(
        host: &mut Evm<'_, T>,
        envelope: &TxEnvelope,
        _prepared: &PreparedFrameTx,
        result: TxResult<T>,
    ) -> HandlerResult<TxResult<T>> {
        if host.feature(EvmFeatures::FEE_CHARGE) {
            let tx =
                envelope.as_eip8141().ok_or(HandlerError::WrongTransactionType { expected: 6 })?;
            let frame = result.frame.as_ref().expect("native frame result");
            // The local profile excludes blobs. BSC collects both base and priority fees,
            // capped by the amount actually escrowed during payment approval.
            let used = U256::from(result.tx_gas_used());
            let base = host.block().basefee.saturating_mul(used).min(frame.precharge);
            let tip =
                tx.fees.max_priority_fee_per_gas.saturating_mul(used).min(frame.precharge - base);
            let charged = base + tip;
            host.state_mut().account(&frame.payer)?.add_balance(frame.precharge - charged);
            host.state_mut().account(&SYSTEM_ADDRESS)?.add_balance(charged);
        }
        Ok(result)
    }

    fn settle_transaction(
        host: &mut Evm<'_, T>,
        envelope: &TxEnvelope,
        gas: GasSettlement<T>,
    ) -> HandlerResult<TxResult<T>> {
        let caller = gas.caller;
        let gas_price = gas.gas_price;
        let gas_limit = gas.gas_limit;
        let result = ethereum::finalize_gas(host, gas)?;
        if host.feature(EvmFeatures::FEE_CHARGE) {
            let gas_used = result.tx_gas_used();
            let refund = U256::from(gas_limit.saturating_sub(gas_used)) * gas_price;
            host.state_mut().account(&caller)?.add_balance(refund);
            // BSC collects the full effective fee, including the blob fee, instead of burning
            // base fees or rewarding the block beneficiary during transaction execution.
            let blob_fee = U256::from(envelope.blob_gas_used().unwrap_or_default()) *
                host.block().blob_basefee;
            let fee = (U256::from(gas_used) * gas_price).saturating_add(blob_fee);
            host.state_mut().account(&SYSTEM_ADDRESS)?.add_balance(fee);
        }
        Ok(result)
    }
}

fn execute_authorizations<T: EvmTypes<Tx = TxEnvelope>>(
    req: TxRequest<'_, '_, T, LazyTxEip7702>,
    prepared: PreparedTx,
) -> HandlerResult<TxResult<T>> {
    if !req
        .tx
        .authorizations()
        .any(|auth| auth.authority().is_some_and(|a| NANO_BLACKLIST.contains(&a)))
    {
        return eip7702::execute_prepared::<T, BscHooks>(req, prepared);
    }

    // Preparation charges intrinsic gas for the original list. Filter only the application
    // phase so rejected authorities neither warm state nor receive a nonce, code, or refund.
    // Preserve the original envelope for inspectors and settlement.
    let original = *req.tx.inner();
    let (authorization_list, authorities) = original
        .authorization_list()
        .unwrap_or_default()
        .iter()
        .zip(original.authorizations())
        .filter_map(|(signed, auth)| {
            let authority = auth.authority();
            (!authority.is_some_and(|a| NANO_BLACKLIST.contains(&a)))
                .then(|| (signed.clone(), authority))
        })
        .unzip();
    let filtered = LazyTxEip7702::from_cached_recovered_authorizations(
        alloy_consensus::TxEip7702 {
            chain_id: original.chain_id,
            nonce: original.nonce,
            gas_limit: original.gas_limit,
            max_fee_per_gas: original.max_fee_per_gas,
            max_priority_fee_per_gas: original.max_priority_fee_per_gas,
            to: original.to,
            value: original.value,
            access_list: original.access_list.clone(),
            input: original.input.clone(),
            authorization_list,
        },
        authorities,
    );
    let mut req = req;
    req.tx = alloy_consensus::transaction::Recovered::new_unchecked(&filtered, req.tx.signer());
    eip7702::execute_prepared::<T, BscHooks>(req, prepared)
}

#[cfg(test)]
mod tests;
