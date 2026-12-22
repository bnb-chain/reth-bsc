//! Optional short path for latest account queries on an RPC full node.
use crate::node::primitives::BscPrimitives;
use alloy_eips::BlockId;
use alloy_primitives::{Address, U256};
use jsonrpsee::{core::RpcResult, proc_macros::rpc};
use reth_chain_state::{BlockState, CanonicalInMemoryState};
use reth_rpc_eth_api::{helpers::EthState, FullEthApiTypes};
use std::time::Instant;

pub struct AccountDeltas<Eth>(pub Eth, pub CanonicalInMemoryState<BscPrimitives>);

#[rpc(server, namespace = "eth")]
pub trait AccountReads {
    #[method(name = "getTransactionCount")]
    async fn transaction_count(
        &self,
        address: Address,
        block_number: Option<BlockId>,
    ) -> RpcResult<U256>;

    #[method(name = "getBalance")]
    async fn balance(&self, address: Address, block_number: Option<BlockId>) -> RpcResult<U256>;
}

// The immutable parent links pin a single fork. A deleted account is a hit with
// zero values: continuing the search would resurrect the previous account.
fn recent(head: &BlockState<BscPrimitives>, address: Address) -> Option<(U256, U256)> {
    head.chain().take(4).find_map(|block| {
        let account = block.block_ref().execution_outcome().state.state().get(&address)?;
        Some(
            account
                .info
                .as_ref()
                .map(|info| (U256::from(info.nonce), info.balance))
                .unwrap_or_default(),
        )
    })
}

impl<Eth> AccountDeltas<Eth> {
    fn lookup(&self, address: Address, block: Option<BlockId>) -> Option<(U256, U256)> {
        if !block.unwrap_or_default().is_latest() {
            return None;
        }
        let result = self.1.head_state().and_then(|head| {
            let values = recent(&head, address)?;
            // Head metadata and the in-memory chain are updated separately.
            (self.1.chain_info().best_hash == head.hash()).then_some(values)
        });
        metrics::counter!("bsc.rpc.account_deltas", "result" => if result.is_some() { "hit" } else { "miss" }).increment(1);
        result
    }
}

#[async_trait::async_trait]
impl<Eth> AccountReadsServer for AccountDeltas<Eth>
where
    Eth: EthState + FullEthApiTypes + 'static,
{
    async fn transaction_count(
        &self,
        address: Address,
        block_number: Option<BlockId>,
    ) -> RpcResult<U256> {
        if let Some((nonce, _)) = self.lookup(address, block_number) {
            return Ok(nonce);
        }
        let start = Instant::now();
        let result = EthState::transaction_count(&self.0, address, block_number).await;
        metrics::histogram!("bsc.rpc.account_fallback_seconds", "method" => "nonce")
            .record(start.elapsed());
        result.map_err(Into::into)
    }

    async fn balance(&self, address: Address, block_number: Option<BlockId>) -> RpcResult<U256> {
        if let Some((_, balance)) = self.lookup(address, block_number) {
            return Ok(balance);
        }
        let start = Instant::now();
        let result = EthState::balance(&self.0, address, block_number).await;
        metrics::histogram!("bsc.rpc.account_fallback_seconds", "method" => "balance")
            .record(start.elapsed());
        result.map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_chain_state::ExecutedBlock;
    use revm::{database::BundleState, state::AccountInfo};
    use std::sync::Arc;

    fn block(
        parent: Option<Arc<BlockState<BscPrimitives>>>,
        state: BundleState,
    ) -> Arc<BlockState<BscPrimitives>> {
        let mut block = ExecutedBlock::<BscPrimitives>::default();
        Arc::make_mut(&mut block.execution_output).state = state;
        Arc::new(BlockState::with_parent(block, parent))
    }

    #[test]
    fn recent_account_never_crosses_deletion_fork_or_depth_limit() {
        let address = Address::repeat_byte(1);
        let update = |nonce| {
            BundleState::builder(1..=1)
                .state_present_account_info(
                    address,
                    AccountInfo { nonce, balance: U256::from(100 - nonce), ..Default::default() },
                )
                .build()
        };
        let base = block(None, update(7));
        let left = block(Some(base.clone()), update(8));
        let right = block(
            Some(base.clone()),
            BundleState::builder(1..=1)
                .state_original_account_info(
                    address,
                    AccountInfo { nonce: 7, ..Default::default() },
                )
                .build(),
        );
        assert_eq!(recent(&left, address), Some((U256::from(8), U256::from(92))));
        assert_eq!(recent(&right, address), Some((U256::ZERO, U256::ZERO)));
        assert_eq!(recent(&base, Address::ZERO), None);
        let mut head = base;
        for _ in 0..3 {
            head = block(Some(head), BundleState::default());
            assert_eq!(recent(&head, address).unwrap().0, U256::from(7));
        }
        assert_eq!(recent(&block(Some(head), BundleState::default()), address), None);
    }
}
