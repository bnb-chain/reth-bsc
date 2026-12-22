use crate::node::evm::config::BscEvmConfig;
use alloy_rpc_types_eth::TransactionRequest;
use reth_evm::EvmEnvFor;
use reth_rpc_convert::transaction::{EthTxEnvError, TryIntoTxEnv, TxEnvConverter};

/// Uses the same fork environment for RPC transaction defaults and execution.
/// A blob request without `maxFeePerBlobGas` must see the blob
/// price of the overridden environment before that default becomes a value in
/// `TxEnv`. Explicit fees, including zero, remain handled by alloy's converter.
#[derive(Debug, Clone)]
pub struct BscTxEnvConverter(pub BscEvmConfig);

impl TxEnvConverter<TransactionRequest, BscEvmConfig> for BscTxEnvConverter {
    type Error = EthTxEnvError;

    fn convert_tx_env(
        &self,
        request: TransactionRequest,
        env: &EvmEnvFor<BscEvmConfig>,
    ) -> Result<reth_evm::TxEnvFor<BscEvmConfig>, Self::Error> {
        // The shared Alloy converter also recognizes frame fields without an explicit type.
        if request.preferred_type() == alloy_consensus::TxType::Eip8141 {
            return Err(EthTxEnvError::Eip8141InvalidFields("EIP-8141 is not active on BSC"));
        }
        request.try_into_tx_env(&self.0.with_block_rules(env.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chainspec::{bsc::bsc_mainnet, BscChainSpec};
    use reth_evm::ConfigureEvm;
    use std::sync::Arc;

    #[test]
    fn rejects_explicit_and_inferred_frame_requests() {
        let config = BscEvmConfig::new(Arc::new(BscChainSpec::from(bsc_mainnet())));
        let env = config.evm_env(&Default::default()).unwrap();
        let converter = BscTxEnvConverter(config);
        for request in [
            TransactionRequest { transaction_type: Some(6), ..Default::default() },
            TransactionRequest { frames: Some(vec![]), ..Default::default() },
        ] {
            assert!(matches!(
                converter.convert_tx_env(request, &env),
                Err(EthTxEnvError::Eip8141InvalidFields("EIP-8141 is not active on BSC"))
            ));
        }
    }
}
