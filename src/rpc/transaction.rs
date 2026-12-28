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
        let env = self.0.with_block_rules(env.clone());
        if request.preferred_type() == alloy_consensus::TxType::Eip8141 &&
            env.spec != reth_bsc_evm::hardfork::BscHardfork::LocalFrames
        {
            return Err(EthTxEnvError::Eip8141InvalidFields("EIP-8141 is not active on BSC"));
        }
        request.try_into_tx_env(&env)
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

    #[test]
    fn local_frame_gate_tracks_the_requested_block() {
        let chain = crate::chainspec::parser::parse_genesis_json(
            r#"{"config":{"chainId":8141001,"parlia":{},"experimentalFrameTime":6},
            "gasLimit":"0x2625a00","timestamp":"0x0","alloc":{}}"#,
        )
        .unwrap();
        let converter = BscTxEnvConverter(BscEvmConfig::new(chain));
        for transaction_type in [None, Some(6)] {
            let request =
                TransactionRequest { transaction_type, frames: Some(vec![]), ..Default::default() };
            let check = |timestamp| {
                let env = converter
                    .0
                    .evm_env(&alloy_consensus::Header { timestamp, ..Default::default() })
                    .unwrap();
                converter.convert_tx_env(request.clone(), &env).unwrap_err()
            };
            assert!(matches!(
                check(5),
                EthTxEnvError::Eip8141InvalidFields("EIP-8141 is not active on BSC")
            ));
            // Once active the shared converter should validate the actual frame list.
            assert!(matches!(
                check(6),
                EthTxEnvError::Eip8141InvalidFields("expected between 1 and 64 frames")
            ));
        }
    }
}
