//! Synchronizes builder keys and issue-report endpoints from local finalized state.
use super::MiningConfig;
use alloy_consensus::BlockHeader;
use alloy_eips::{BlockId, BlockNumHash, BlockNumberOrTag};
use alloy_primitives::{Address, Bytes, B256};
use alloy_rpc_types_eth::TransactionRequest;
use alloy_sol_types::{sol, SolCall};
use eyre::{ensure, eyre, Result};
use jsonrpsee::{core::client::ClientT, http_client::HttpClientBuilder, rpc_params};
use parking_lot::RwLock;
use reth_provider::BlockReaderIdExt;
use std::{
    collections::HashMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const DEFAULT_INTERVAL: Duration = Duration::from_secs(600);
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

sol! {
    struct Builder { address addr; string url; string name; }
    function getBuilders() external view returns (Builder[]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegistryConfig {
    address: Address,
    interval: Duration,
}

impl RegistryConfig {
    pub fn new(address: Address, interval: Duration) -> Result<Self> {
        ensure!(!address.is_zero(), "enabled builder registry requires a nonzero contract address");
        Ok(Self { address, interval: if interval.is_zero() { DEFAULT_INTERVAL } else { interval } })
    }

    pub fn spawn<Eth>(
        self,
        executor: &reth_tasks::TaskExecutor,
        provider: impl BlockReaderIdExt + Send + Sync + 'static,
        eth: Eth,
        builders: &'static BuilderDirectory,
    ) where
        Eth: reth_rpc_eth_api::helpers::EthCall + 'static,
        reth_evm::BlockEnvFor<Eth::Evm>: reth_rpc_eth_types::BlockOverridesExt,
        Eth::NetworkTypes: reth_rpc_convert::RpcTypes<TransactionRequest = TransactionRequest>,
    {
        let finalized = move || {
            let header = provider
                .sealed_header_by_number_or_tag(BlockNumberOrTag::Finalized)?
                .ok_or_else(|| eyre!("finalized header unavailable"))?;
            Ok((BlockNumHash::new(header.number(), header.hash()), header.timestamp()))
        };
        let call = move |request, block| {
            let eth = eth.clone();
            async move { Ok(eth.call(request, Some(block), Default::default()).await?) }
        };
        executor.spawn_with_graceful_shutdown_signal(move |shutdown| async move {
            tokio::select! {
                biased;
                _ = shutdown => {},
                _ = self.poll(finalized, call, builders) => {},
            }
        });
    }

    async fn poll<Fut>(
        self,
        finalized: impl Fn() -> Result<(BlockNumHash, u64)>,
        call: impl Fn(TransactionRequest, BlockId) -> Fut,
        builders: &BuilderDirectory,
    ) where
        Fut: std::future::Future<Output = Result<Bytes>>,
    {
        let initial_retry = self.interval.min(Duration::from_secs(2));
        let mut retry = initial_retry;
        let mut last: Option<BlockNumHash> = None;
        loop {
            let result = match finalized() {
                Ok((block, timestamp)) => self.read_at(block, timestamp, last, &call).await,
                Err(error) => Err(error),
            };
            let delay = match result {
                Ok((block, entries)) => {
                    let count = entries.len();
                    let changed = builders.replace(entries, last.is_none());
                    let outcome = if changed { "applied" } else { "unchanged" };
                    if changed {
                        tracing::info!(height = block.number, hash = %block.hash, count, "Applied builder registry");
                    }
                    metrics::counter!("bsc_builder_registry_sync_total", "outcome" => outcome)
                        .increment(1);
                    metrics::gauge!("bsc_builder_registry_synced_block").set(block.number as f64);
                    metrics::gauge!("bsc_builder_registry_builder_count").set(count as f64);
                    metrics::gauge!("bsc_builder_registry_last_success_timestamp").set(
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs_f64(),
                    );
                    last = Some(block);
                    retry = initial_retry;
                    self.interval
                }
                Err(error) => {
                    tracing::warn!(%error, "Builder registry sync failed; keeping current builders");
                    metrics::counter!("bsc_builder_registry_sync_total", "outcome" => "error")
                        .increment(1);
                    let delay = retry;
                    retry = (retry * 2).min(Duration::from_secs(60)).min(self.interval);
                    delay
                }
            };
            tokio::time::sleep(delay).await;
        }
    }

    async fn read_at<Fut>(
        self,
        block: BlockNumHash,
        timestamp: u64,
        last: Option<BlockNumHash>,
        call: impl FnOnce(TransactionRequest, BlockId) -> Fut,
    ) -> Result<(BlockNumHash, HashMap<Address, String>)>
    where
        Fut: std::future::Future<Output = Result<Bytes>>,
    {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        ensure!(now.saturating_sub(timestamp) <= 60, "stale finalized block");
        if let Some(prev) = last {
            ensure!(
                block.number > prev.number || block == prev,
                "finalized block regressed or conflicted"
            );
        }
        let request = TransactionRequest::default()
            .to(self.address)
            .gas_limit(10_000_000)
            .input(getBuildersCall {}.abi_encode().into());
        let output =
            tokio::time::timeout(CALL_TIMEOUT, call(request, BlockId::hash_canonical(block.hash)))
                .await??;
        Ok((block, decode_builders(&output)?))
    }
}

fn decode_builders(data: &[u8]) -> Result<HashMap<Address, String>> {
    let rows = getBuildersCall::abi_decode_returns_validate(data)?;
    ensure!(getBuildersCall::abi_encode_returns(&rows) == data, "noncanonical getBuilders result");
    let mut entries = HashMap::with_capacity(rows.len());
    for Builder { addr, url, .. } in rows {
        ensure!(!addr.is_zero(), "zero builder address");
        ensure!(entries.insert(addr, url).is_none(), "duplicate builder address");
    }
    Ok(entries)
}

pub fn validate_report_url(url: &str) -> Result<()> {
    let uri: tonic::codegen::http::Uri = url.parse()?;
    ensure!(
        matches!(uri.scheme_str(), Some("https" | "http"))
            && uri.host().is_some_and(|h| !h.is_empty()),
        "builder report URL requires an HTTP(S) host"
    );
    Ok(())
}

/// Shared by both submission transports, the miner RPCs and the simulation worker.
pub struct BuilderDirectory {
    entries: RwLock<HashMap<Address, String>>,
    sentry: Option<String>,
    managed: bool,
}

impl BuilderDirectory {
    pub fn new(config: &MiningConfig) -> Self {
        let entries =
            config.allowed_builders.iter().flatten().map(|&a| (a, String::new())).collect();
        Self {
            entries: RwLock::new(entries),
            sentry: config.mev_sentry_url.as_ref().filter(|url| !url.is_empty()).cloned(),
            managed: config.builder_registry.is_some(),
        }
    }

    pub fn allows(&self, builder: &Address) -> bool {
        // In sentry mode the upstream sentry has already checked builder membership.
        // The URL selects this policy. Operators must restrict MEV ingress to trusted sentries.
        self.sentry.is_some() || self.entries.read().contains_key(builder)
    }

    pub fn add(&self, builder: Address, url: String) -> Result<()> {
        ensure!(!self.managed, "builder allowlist is managed by the registry");
        self.entries.write().insert(builder, url);
        Ok(())
    }

    pub fn remove(&self, builder: &Address) -> Result<()> {
        ensure!(!self.managed, "builder allowlist is managed by the registry");
        self.entries.write().remove(builder);
        Ok(())
    }

    fn replace(&self, entries: HashMap<Address, String>, first: bool) -> bool {
        if !first && *self.entries.read() == entries {
            return false;
        }
        *self.entries.write() = entries;
        true
    }

    fn report_url(&self, builder: &Address) -> Option<String> {
        self.sentry
            .clone()
            .or_else(|| self.entries.read().get(builder).filter(|url| !url.is_empty()).cloned())
    }

    pub(super) fn report_issue(
        &self,
        validator: Address,
        builder: Address,
        bid_hash: B256,
        message: String,
    ) {
        let Some(url) = self.report_url(&builder) else { return };
        // Slow endpoints must not accumulate unbounded tasks on the mining runtime.
        static REPORT_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
        let Ok(permit) = REPORT_SLOTS.try_acquire() else {
            metrics::counter!("bsc_builder_issue_reports_dropped_total").increment(1);
            return;
        };
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = send_issue(&url, validator, builder, bid_hash, message).await {
                tracing::warn!(%builder, %bid_hash, %error, "Failed to report bid issue");
            }
        });
    }
}

async fn send_issue(
    url: &str,
    validator: Address,
    builder: Address,
    bid_hash: B256,
    message: String,
) -> Result<()> {
    validate_report_url(url)?;
    let client = HttpClientBuilder::default().request_timeout(CALL_TIMEOUT).build(url)?;
    let issue = serde_json::json!({
        "Validator": validator, "Builder": builder, "BidHash": bid_hash, "Message": message,
    });
    client.request::<(), _>("mev_reportIssue", rpc_params![issue]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    fn rows(builders: &[(Address, &str)]) -> Vec<u8> {
        let builders = builders
            .iter()
            .map(|&(addr, url)| Builder { addr, url: url.into(), name: "builder".into() })
            .collect();
        getBuildersCall::abi_encode_returns(&builders)
    }

    #[tokio::test(start_paused = true)]
    async fn poll_rotates_builders_and_preserves_state_on_error() {
        use std::cell::{Cell, RefCell};

        let a = Address::repeat_byte(1);
        let b = Address::repeat_byte(2);
        let registry = RegistryConfig::new(Address::repeat_byte(3), Duration::ZERO).unwrap();
        let builders = BuilderDirectory::new(&MiningConfig {
            allowed_builders: Some(vec![a]),
            builder_registry: Some(registry),
            ..Default::default()
        });
        let finalized = BlockNumHash::new(100, B256::repeat_byte(4));
        let head = Cell::new(finalized);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let output = RefCell::new(Vec::new());
        let calls = Cell::new(0);
        let poll = registry.poll(
            || Ok((head.get(), now)),
            |request, block| {
                calls.set(calls.get() + 1);
                assert_eq!(block, BlockId::hash_canonical(head.get().hash));
                assert_eq!(request.to, Some(registry.address.into()));
                assert_eq!(request.gas, Some(10_000_000));
                assert_eq!(
                    request.input.input().unwrap().as_ref(),
                    &alloy_primitives::keccak256("getBuilders()")[..4]
                );
                ready(Ok(output.borrow().clone().into()))
            },
            &builders,
        );
        tokio::pin!(poll);
        // The first call immediately fails with missing return data. Retry after 2s.
        assert!(futures::poll!(&mut poll).is_pending());
        assert!(builders.allows(&a));
        assert_eq!(calls.get(), 1);
        output.replace(rows(&[(b, "https://builder.test")]));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(futures::poll!(&mut poll).is_pending());
        assert!(!builders.allows(&a) && builders.allows(&b));
        assert_eq!(builders.report_url(&b).as_deref(), Some("https://builder.test"));

        // A regressed finalized header must not replace B with an empty list.
        output.replace(rows(&[]));
        head.set(BlockNumHash::new(99, B256::ZERO));
        tokio::time::advance(DEFAULT_INTERVAL).await;
        assert!(futures::poll!(&mut poll).is_pending());
        assert_eq!(calls.get(), 2);
        assert!(builders.allows(&b));

        // At the next finalized block an encoded empty list is authoritative.
        head.set(BlockNumHash::new(101, B256::repeat_byte(5)));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(futures::poll!(&mut poll).is_pending());
        assert_eq!(calls.get(), 3);
        assert!(!builders.allows(&a) && !builders.allows(&b));
        assert!(builders.add(a, String::new()).is_err());
        assert!(builders.remove(&b).is_err());
    }

    #[test]
    fn rejects_invalid_snapshots() {
        let a = Address::repeat_byte(1);
        for invalid in
            [vec![], vec![0; 64], rows(&[(Address::ZERO, "")]), rows(&[(a, ""), (a, "")])]
        {
            assert!(decode_builders(&invalid).is_err());
        }
    }

    #[tokio::test]
    async fn reports_simulation_issue_to_current_endpoint() {
        let server =
            jsonrpsee::server::ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut module = jsonrpsee::RpcModule::new(tx);
        module
            .register_method("mev_reportIssue", |params, tx, _| {
                tx.try_send(params.one::<serde_json::Value>().unwrap()).unwrap();
            })
            .unwrap();
        let handle = server.start(module);
        let builders = BuilderDirectory::new(&MiningConfig::default());
        let validator = Address::repeat_byte(1);
        let builder = Address::repeat_byte(2);
        let hash = B256::repeat_byte(3);
        builders.replace(HashMap::from([(builder, url)]), true);
        builders.report_issue(validator, builder, hash, "invalid payment".into());
        let issue = tokio::time::timeout(CALL_TIMEOUT, rx.recv()).await.unwrap().unwrap();
        assert_eq!(
            issue,
            serde_json::json!({
                "Validator": validator, "Builder": builder, "BidHash": hash, "Message": "invalid payment",
            })
        );
        handle.stop().unwrap();
    }

    #[test]
    fn manual_and_sentry_admission() {
        let a = Address::repeat_byte(1);
        let config = MiningConfig::default();
        assert!(config.builder_registry.is_none());
        let manual = BuilderDirectory::new(&config);
        assert!(!manual.allows(&a));
        manual.add(a, "https://builder.test".into()).unwrap();
        assert!(manual.allows(&a));
        manual.remove(&a).unwrap();
        assert!(!manual.allows(&a));

        let sentry = BuilderDirectory::new(&MiningConfig {
            mev_sentry_url: Some("https://sentry.test".into()),
            ..config
        });
        assert!(sentry.allows(&a));
        assert_eq!(sentry.report_url(&a).as_deref(), Some("https://sentry.test"));
        assert!(RegistryConfig::new(Address::ZERO, DEFAULT_INTERVAL).is_err());
        assert!(validate_report_url("file:///tmp/report").is_err());
    }
}
