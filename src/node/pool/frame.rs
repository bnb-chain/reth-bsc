//! Admission of sender-paid native transfers on the isolated Parlia chain.
use super::{blacklist, BlacklistedAddressError, BscEvmConfig, BscHardfork};
use crate::{chainspec::BscChainSpec, hardforks::BscHardforks};
use alloy_consensus::{Header, TxEip8141};
use alloy_eips::eip8141::{FrameMode, MAX_VERIFY_GAS, MAX_VERIFY_STATE_GAS};
use evm2::registry::HandlerError;
use reth_bsc_evm::hardfork::FRAME_TEST_CHAIN_ID;
use reth_chainspec::{EthChainSpec, ForkCondition};
use reth_ethereum_primitives::TransactionSigned as EthTxSigned;
use reth_evm::{database::StateProviderDatabase, ConfigureEvm, FromRecoveredTx};
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use reth_provider::{BlockReaderIdExt, ChainSpecProvider, StateProvider, StateProviderFactory};
use reth_transaction_pool::{
    error::{InvalidPoolTransactionError, PoolTransactionError},
    validate::ValidTransaction,
    EthPooledTransaction, EthTransactionValidator, PoolTransaction, TransactionOrigin,
    TransactionValidationOutcome, TransactionValidator,
};

type Outcome = TransactionValidationOutcome<EthPooledTransaction>;
type Pooled<V> = <V as TransactionValidator>::Transaction;
pub(super) type Validate<V> =
    fn(&V, TransactionOrigin, Pooled<V>) -> TransactionValidationOutcome<Pooled<V>>;

pub(super) fn configured(config: &BscEvmConfig) -> bool {
    let chain = config.chain_spec();
    chain.chain_id() == FRAME_TEST_CHAIN_ID &&
        matches!(
            chain.bsc_fork_activation(BscHardfork::LocalFrames),
            ForkCondition::Timestamp(_)
        )
}

pub(super) fn unsupported<T: PoolTransaction>(tx: T) -> TransactionValidationOutcome<T> {
    TransactionValidationOutcome::Invalid(tx, InvalidTransactionError::TxTypeNotSupported.into())
}

#[derive(Debug, thiserror::Error)]
#[error("EIP-8141: {0}")]
struct FramePolicy(&'static str);

impl PoolTransactionError for FramePolicy {
    fn is_bad_transaction(&self) -> bool {
        false
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// Limit work before opening state. Execution also supports sponsored and linked
// transfers, but the pool accepts only a single sender-paid transfer.
fn check_shape(tx: &TxEip8141) -> Result<(), FramePolicy> {
    let [proof, verify, body] = tx.frames.as_slice() else {
        return Err(FramePolicy("expected one sender-paid transfer"));
    };
    if !tx.blob_versioned_hashes.is_empty() ||
        tx.validate().is_err() ||
        proof.protocol_signature_len(tx.sender) == 0 ||
        !proof.proof().is_some_and(|p| p.uses_signing_hash()) ||
        verify.mode != FrameMode::Verify ||
        !verify.allowed_scope().is_execution_and_payment() ||
        verify.resolved_target(tx.sender) != tx.sender ||
        !verify.data.is_empty() ||
        body.mode != FrameMode::Sender ||
        body.flags != 0 ||
        !body.data.is_empty() ||
        body.value.is_zero()
    {
        return Err(FramePolicy("invalid sender-paid transfer"));
    }
    if proof.limits.execution.saturating_add(verify.limits.execution) > MAX_VERIFY_GAS ||
        proof.limits.state.saturating_add(verify.limits.state) > MAX_VERIFY_STATE_GAS
    {
        return Err(FramePolicy("verification gas budget exceeded"));
    }
    Ok(())
}

type EthValidator<C> = EthTransactionValidator<C, EthPooledTransaction, BscEvmConfig>;

impl<C> super::BscTxValidator<EthValidator<C>>
where
    C: ChainSpecProvider<ChainSpec = BscChainSpec>
        + StateProviderFactory
        + BlockReaderIdExt<Header = Header>,
    EthValidator<C>: TransactionValidator<Transaction = EthPooledTransaction>,
{
    /// Wrap the Ethereum validator with BSC's chain-specific pool rules.
    pub fn from_eth(
        inner: EthValidator<C>,
        osaka_activated: bool,
        osaka_timestamp: Option<u64>,
    ) -> Self {
        let frames = configured(inner.evm_config());
        let mut validator = Self::new(inner, osaka_activated, osaka_timestamp);
        if frames {
            validator.frame_validator = Some(validate);
        }
        validator
    }
}

fn validate<Client>(
    validator: &EthValidator<Client>,
    origin: TransactionOrigin,
    mut tx: EthPooledTransaction,
) -> Outcome
where
    Client: ChainSpecProvider<ChainSpec = BscChainSpec>
        + StateProviderFactory
        + BlockReaderIdExt<Header = Header>,
{
    let EthTxSigned::Eip8141(frame) = tx.transaction.inner() else {
        return unsupported(tx);
    };
    if frame.sender != tx.sender() {
        return Outcome::Invalid(
            tx,
            InvalidPoolTransactionError::other(FramePolicy("sender mismatch")),
        );
    }
    if let Err(reason) = check_shape(frame) {
        return Outcome::Invalid(tx, InvalidPoolTransactionError::other(reason));
    }
    if blacklist::check_tx_basic_blacklist(
        tx.sender(),
        Some(frame.frames[2].resolved_target(frame.sender)),
    ) {
        return Outcome::Invalid(tx, InvalidPoolTransactionError::other(BlacklistedAddressError()));
    }
    // The generic pool rounds the total cap down to a per-gas price. Use the
    // signed cap for the local RPC fee limit and pending balance accounting.
    tx.cost = frame.fees.max_fee;
    if let Err(reason) = validator.validate_stateless(origin, &tx) {
        return Outcome::Invalid(tx, reason);
    }
    let client = validator.client();
    let head = match client.latest_header() {
        Ok(Some(head)) => head,
        Ok(None) => return Outcome::Error(*tx.hash(), "canonical head unavailable".into()),
        Err(err) => return Outcome::Error(*tx.hash(), Box::new(err)),
    };
    let config = validator.evm_config();
    let Ok(env) = config.evm_env(&head);
    if env.spec != BscHardfork::LocalFrames {
        return unsupported(tx);
    }
    let state = match client.state_by_block_hash(head.hash()) {
        Ok(state) => state,
        Err(err) => return Outcome::Error(*tx.hash(), Box::new(err)),
    };
    let sender = match state.basic_account(&frame.sender) {
        Ok(account) => account.unwrap_or_default(),
        Err(err) => return Outcome::Error(*tx.hash(), Box::new(err)),
    };
    if sender.balance < frame.fees.max_fee {
        return Outcome::Invalid(
            tx,
            InvalidPoolTransactionError::other(FramePolicy("insufficient fee balance")),
        );
    }
    // Always authenticate the supplied witness. Different witnesses can have
    // the same RPC transaction ID. Prefix simulation discards nonce and escrow.
    let native = FromRecoveredTx::from_recovered_tx(tx.clone_into_consensus());
    let mut evm = config
        .evm_with_env(StateProviderDatabase::new(state.as_ref().into_evm_state_provider()), env);
    match evm.inner.validate_frame_prefix(&native, 2) {
        Ok(prefix) if prefix.sender_approved && prefix.payer == frame.sender => {}
        Err(
            err @ (HandlerError::Database(_) | HandlerError::Fatal(_) | HandlerError::External(_)),
        ) => {
            return Outcome::Error(*tx.hash(), Box::new(err));
        }
        _ => {
            return Outcome::Invalid(
                tx,
                InvalidPoolTransactionError::other(FramePolicy("sender authorization failed")),
            )
        }
    }
    Outcome::Valid {
        balance: sender.balance,
        state_nonce: sender.nonce,
        bytecode_hash: sender.bytecode_hash,
        transaction: ValidTransaction::Valid(tx),
        propagate: match origin {
            TransactionOrigin::External => true,
            TransactionOrigin::Local => {
                validator.local_transactions_config().propagate_local_transactions
            }
            TransactionOrigin::Private => false,
        },
        authorities: None,
    }
}
