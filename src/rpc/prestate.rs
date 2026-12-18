//! BSC prestate compatibility. Normalize CAS20 account emptiness and restore code hashes
//! on debug traces without changing journal flags or state.

use crate::evm::precompiles::cas20::is_cas20_precompile;
use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{keccak256, Bytes, B256};
use alloy_rpc_types::{
    eth::{Bundle, StateContext, TransactionRequest},
    trace::{
        common::TraceResult,
        geth::{
            mux::MuxConfig, AccountState, GethDebugBuiltInTracerType, GethDebugTracerConfig,
            GethDebugTracerType, GethDebugTracingCallOptions, GethDebugTracingOptions, GethTrace,
            PreStateFrame,
        },
    },
};
use evm2_inspectors::tracing::DebugTrace;
use jsonrpsee::{core::RpcResult, proc_macros::rpc, ResponseStream};
use reth::rpc::api::{
    prestate::{normalize_prestate_config, with_prestate_config},
    DebugApiServer,
};
use reth_rpc_eth_api::{helpers::TraceExt, BoundedCallMany};

pub const METHODS: &[&str] = &[
    "debug_traceBlock",
    "debug_traceBlockByHash",
    "debug_traceBlockByNumber",
    "debug_traceTransaction",
    "debug_traceCall",
    "debug_traceCallMany",
    "debug_traceBadBlock",
];

#[rpc(server, namespace = "debug")]
pub trait BscPrestateApi {
    #[method(name = "traceBlock")]
    async fn debug_trace_block(
        &self,
        rlp_block: Bytes,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<Vec<TraceResult<DebugTrace, String>>>;
    #[method(name = "traceBlockByHash", streaming)]
    async fn debug_trace_block_by_hash(
        &self,
        block: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<ResponseStream>;
    #[method(name = "traceBlockByNumber", streaming)]
    async fn debug_trace_block_by_number(
        &self,
        block: BlockNumberOrTag,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<ResponseStream>;
    #[method(name = "traceTransaction")]
    async fn debug_trace_transaction(
        &self,
        tx_hash: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<DebugTrace>;
    #[method(name = "traceCall")]
    async fn debug_trace_call(
        &self,
        request: TransactionRequest,
        block_id: Option<BlockId>,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<DebugTrace>;
    #[method(name = "traceCallMany")]
    async fn debug_trace_call_many(
        &self,
        bundles: BoundedCallMany<Vec<Bundle<TransactionRequest>>>,
        state_context: Option<StateContext>,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<Vec<Vec<DebugTrace>>>;
    #[method(name = "traceBadBlock")]
    async fn debug_trace_bad_block(
        &self,
        block_hash: B256,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<Vec<TraceResult<DebugTrace, String>>>;
}

pub struct BscPrestateApiImpl<Debug>(pub Debug);

impl<Debug> BscPrestateApiImpl<Debug>
where
    Self: BscPrestateApiServer,
{
    /// Builds the debug module with Go-compatible raw prestate option decoding.
    pub fn into_rpc(self) -> jsonrpsee::RpcModule<Self> {
        with_prestate_config(BscPrestateApiServer::into_rpc(self))
    }
}

impl<Eth> BscPrestateApiServer for BscPrestateApiImpl<reth_rpc::DebugApi<Eth>>
where
    Eth: TraceExt,
    reth_evm::EvmEnvFor<Eth::Evm>: reth_rpc_eth_types::BlockOverridesExt,
    reth_rpc::DebugApi<Eth>: DebugApiServer<TransactionRequest>,
{
    async fn debug_trace_block(
        &self,
        rlp_block: Bytes,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<Vec<TraceResult<DebugTrace, String>>> {
        let mut opts = opts.unwrap_or_default();
        let plan = Plan::prepare(&mut opts)?;
        let mut result = DebugApiServer::debug_trace_block(&self.0, rlp_block, Some(opts)).await?;
        for trace in &mut result {
            if let TraceResult::Success { result, .. } = trace {
                plan.apply_debug(result);
            }
        }
        Ok(result)
    }
    async fn debug_trace_block_by_hash(
        &self,
        block: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<ResponseStream> {
        let mut opts = opts.unwrap_or_default();
        let plan = Plan::prepare(&mut opts)?;
        self.0
            .debug_trace_block_stream_with(block.into(), opts, move |trace| plan.apply_debug(trace))
            .await
            .map_err(Into::into)
    }
    async fn debug_trace_block_by_number(
        &self,
        block: BlockNumberOrTag,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<ResponseStream> {
        let mut opts = opts.unwrap_or_default();
        let plan = Plan::prepare(&mut opts)?;
        self.0
            .debug_trace_block_stream_with(block.into(), opts, move |trace| plan.apply_debug(trace))
            .await
            .map_err(Into::into)
    }
    async fn debug_trace_transaction(
        &self,
        tx_hash: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<DebugTrace> {
        let mut opts = opts.unwrap_or_default();
        let plan = Plan::prepare(&mut opts)?;
        let mut result =
            DebugApiServer::debug_trace_transaction(&self.0, tx_hash, Some(opts)).await?;
        plan.apply_debug(&mut result);
        Ok(result)
    }
    async fn debug_trace_call(
        &self,
        request: TransactionRequest,
        block_id: Option<BlockId>,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<DebugTrace> {
        let mut opts = opts.unwrap_or_default();
        let plan = Plan::prepare(&mut opts.tracing_options)?;
        let mut result =
            DebugApiServer::debug_trace_call(&self.0, request, block_id, Some(opts)).await?;
        plan.apply_debug(&mut result);
        Ok(result)
    }
    async fn debug_trace_call_many(
        &self,
        bundles: BoundedCallMany<Vec<Bundle<TransactionRequest>>>,
        state_context: Option<StateContext>,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<Vec<Vec<DebugTrace>>> {
        let mut opts = opts.unwrap_or_default();
        let plan = Plan::prepare(&mut opts.tracing_options)?;
        let mut result =
            DebugApiServer::debug_trace_call_many(&self.0, bundles, state_context, Some(opts))
                .await?;
        for trace in result.iter_mut().flatten() {
            plan.apply_debug(trace);
        }
        Ok(result)
    }
    async fn debug_trace_bad_block(
        &self,
        block_hash: B256,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<Vec<TraceResult<DebugTrace, String>>> {
        let mut opts = opts.unwrap_or_default();
        let plan = Plan::prepare(&mut opts.tracing_options)?;
        let mut result =
            DebugApiServer::debug_trace_bad_block(&self.0, block_hash, Some(opts)).await?;
        for trace in &mut result {
            if let TraceResult::Success { result, .. } = trace {
                plan.apply_debug(result);
            }
        }
        Ok(result)
    }
}

#[derive(Default)]
enum Plan {
    #[default]
    None,
    Prestate {
        hide_code: bool,
        include_empty: bool,
    },
    Mux(Vec<(GethDebugTracerType, Plan)>),
}

impl Plan {
    fn prepare(opts: &mut GethDebugTracingOptions) -> RpcResult<Self> {
        match &opts.tracer {
            Some(tracer) => Self::prepare_config(tracer, &mut opts.tracer_config),
            None => Ok(Self::None),
        }
    }

    fn prepare_config(
        tracer: &GethDebugTracerType,
        config: &mut GethDebugTracerConfig,
    ) -> RpcResult<Self> {
        match tracer {
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::PreStateTracer) => {
                normalize_prestate_config(&mut config.0)?;
                let include_empty = config
                    .0
                    .get("includeEmpty")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or_default();
                let hide_code = config
                    .0
                    .get("disableCode")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or_default();
                // Go checks emptiness before disableCode. Fetch code before filtering CAS20
                // markers.
                if hide_code {
                    config.0["disableCode"] = false.into();
                }
                Ok(Self::Prestate { hide_code, include_empty })
            }
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::MuxTracer) => {
                let Ok(mut mux) = serde_json::from_value::<MuxConfig>(config.0.clone()) else {
                    return Ok(Self::None);
                };
                let plans = mux
                    .0
                    .iter_mut()
                    .map(|(tracer, config)| {
                        Self::prepare_config(tracer, config.get_or_insert_with(Default::default))
                            .map(|plan| (tracer.clone(), plan))
                    })
                    .collect::<RpcResult<Vec<_>>>()?;
                config.0 = serde_json::to_value(mux).expect("serializable tracer configuration");
                Ok(Self::Mux(plans))
            }
            _ => Ok(Self::None),
        }
    }

    fn apply_debug(&self, trace: &mut DebugTrace) {
        if let DebugTrace::Geth(trace) = trace {
            self.apply(trace);
        }
    }

    fn apply(&self, trace: &mut GethTrace) {
        match (self, trace) {
            (Self::Prestate { hide_code, include_empty }, GethTrace::PreStateTracer(frame)) => {
                let pre = match frame {
                    PreStateFrame::Default(pre) => &mut pre.0,
                    PreStateFrame::Diff(diff) => &mut diff.pre,
                };
                if !include_empty {
                    pre.retain(|address, state| {
                        !is_cas20_precompile(*address) || !empty_account(state)
                    });
                }
                for account in pre.values_mut() {
                    normalize_code(account, *hide_code);
                }
                if let PreStateFrame::Diff(diff) = frame {
                    for account in diff.post.values_mut() {
                        normalize_code(account, *hide_code);
                    }
                }
            }
            (Self::Mux(plans), GethTrace::MuxTracer(frame)) => {
                for (tracer, plan) in plans {
                    if let Some(trace) = frame.0.get_mut(tracer) {
                        plan.apply(trace);
                    }
                }
            }
            _ => {}
        }
    }
}

/// evm2 supplies bytecode without its hash. A post-state diff can also contain explicit
/// empty bytecode when code was cleared, while unchanged code is absent.
fn normalize_code(account: &mut AccountState, hide_code: bool) {
    if let Some(code) = &account.code {
        account.code_hash.get_or_insert_with(|| keccak256(code));
        if hide_code {
            account.code = None;
        }
    }
}

fn empty_account(state: &AccountState) -> bool {
    state.balance.is_none_or(|balance| balance.is_zero()) &&
        state.nonce.unwrap_or_default() == 0 &&
        state.code.as_ref().is_none_or(|code| code.is_empty())
}

#[cfg(test)]
mod tests;
