use clap::{Args, CommandFactory, FromArgMatches};
use reth::{
    builder::NodeHandle,
    cli::Cli,
    consensus::FullConsensus,
    version::{default_reth_version_metadata, try_init_version_metadata},
};
use reth_bsc::{
    chainspec::{genesis_override, parser::BscChainSpecParser},
    consensus::parlia::bls_signer,
    node::{consensus::BscConsensus, evm::config::BscEvmConfig, BscNode},
    BscPrimitives,
};
use std::{num::NonZeroUsize, path::PathBuf, sync::Arc};

// We use jemalloc for performance reasons
#[cfg(all(feature = "jemalloc", unix))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// BSC-specific command line arguments
#[derive(Debug, Clone, Args)]
#[non_exhaustive]
pub struct BscCliArgs {
    /// Trust block headers for state roots and skip trie maintenance (FastNode).
    #[arg(long = "engine.skip-state-root-validation")]
    pub skip_state_root_validation: bool,

    /// Enable mining
    #[arg(long = "mining.enabled")]
    pub mining_enabled: bool,

    /// Auto-generate development keys for mining
    #[arg(long = "mining.dev")]
    pub mining_dev: bool,

    /// Target gas limit for mined blocks (e.g., 30000000 for 30M, 140000000 for 140M)
    #[arg(long = "mining.gas-limit")]
    pub mining_gas_limit: Option<u64>,

    /// Minimum gas tip for mined blocks (e.g., 1000000000 for 1G, 1000000000000 for 1T)
    #[arg(long = "mining.min-gas-tip")]
    pub mining_min_gas_tip: Option<u128>,

    /// Use reth 2.0 sparse-trie background task for state-root computation in
    /// payload build (opt-in).
    ///
    /// Env alternative: `BSC_MINING_USE_SPARSE_TRIE_STATE_ROOT=true`.
    #[arg(long = "mining.use-sparse-trie-state-root")]
    pub mining_use_sparse_trie_state_root: bool,

    /// Let a trusted upstream sentry enforce builder admission. Restrict MEV ingress to it.
    #[arg(long = "mev.delegate-admission-to-sentry", env = "BSC_MEV_DELEGATE_ADMISSION_TO_SENTRY",
          action = clap::ArgAction::Set, default_value_t = false, num_args = 0..=1,
          require_equals = true, default_missing_value = "true")]
    pub delegate_admission_to_sentry: bool,

    /// Deployed BuilderKeyRegistry proxy address.
    #[arg(
        long = "mev.builder-registry.contract-address",
        env = "BSC_BUILDER_REGISTRY_CONTRACT_ADDRESS"
    )]
    pub builder_registry_address: Option<alloy_primitives::Address>,

    /// Interval between successful registry reads (minimum 10s, zero uses the 10m default).
    #[arg(long = "mev.builder-registry.poll-interval", env = "BSC_BUILDER_REGISTRY_POLL_INTERVAL",
          default_value = "10m", value_parser = humantime::parse_duration)]
    pub builder_registry_interval: std::time::Duration,

    /// Optional HTTP(S) endpoint for simulation issue reports.
    #[arg(long = "mev.sentry-url", env = "BSC_MEV_SENTRY_URL")]
    pub mev_sentry_url: Option<String>,

    /// Accept BEP-675 builder-proposed blocks via `mev_sendBidBlock`.
    ///
    /// Env alternative: `BSC_MINING_BID_BLOCK_ENABLED=true`.
    #[arg(long = "mining.bid-block-enabled")]
    pub mining_bid_block_enabled: bool,

    /// Signature verification workers for the winning BidBlock (default 8).
    ///
    /// Env alternative: `BSC_MINING_BID_BLOCK_VERIFY_THREADS`.
    #[arg(long = "mining.bid-block-verify-threads")]
    pub mining_bid_block_verify_threads: Option<NonZeroUsize>,

    /// Port for the BEP-675 `BidBlockService` gRPC listener (default 8552; zero uses default).
    ///
    /// Env alternative: `BSC_MEV_GRPC_PORT`.
    #[arg(long = "mining.mev-grpc-port")]
    pub mining_mev_grpc_port: Option<u16>,

    /// Disable MEV gRPC. Env alternative: `BSC_MEV_GRPC_DISABLED=true`.
    #[arg(long = "mev.grpc.disable")]
    pub mev_grpc_disabled: bool,

    /// Maximum process-wide in-flight gRPC `SendBidBlock` requests.
    ///
    /// Env alternative: `BSC_MEV_GRPC_CONCURRENCY`.
    #[arg(long = "mining.mev-grpc-concurrency")]
    pub mining_mev_grpc_concurrency: Option<u32>,

    /// Total gRPC `SendBidBlock` timeout in milliseconds.
    ///
    /// Env alternative: `BSC_MEV_GRPC_REQUEST_TIMEOUT_MS`.
    #[arg(long = "mining.mev-grpc-request-timeout-ms")]
    pub mining_mev_grpc_request_timeout_ms: Option<u64>,

    /// Private key for mining (hex format, for testing only)
    /// The validator address will be automatically derived from this key
    #[arg(long = "mining.private-key")]
    pub private_key: Option<String>,

    /// Path to an Ethereum V3 keystore JSON for mining
    #[arg(long = "mining.keystore-path")]
    pub keystore_path: Option<PathBuf>,

    /// Password for the keystore file (plain string)
    #[arg(long = "mining.keystore-password")]
    pub keystore_password: Option<String>,

    /// Custom genesis file path
    #[arg(long = "genesis")]
    pub genesis_file: Option<PathBuf>,

    /// Use development chain with auto-generated validators
    #[arg(long = "bsc-dev")]
    pub dev_mode: bool,

    /// Genesis hash override for chain validation
    #[arg(long = "genesis-hash")]
    pub genesis_hash: Option<String>,

    /// Maximum number of entries the live pruner may delete per run, shared by all
    /// segments. Defaults to the chain spec value (10000 on BSC networks).
    #[arg(long = "prune.delete-limit", value_parser = clap::value_parser!(u64).range(1..))]
    pub prune_delete_limit: Option<u64>,

    // ---- BLS vote key management ----
    /// Path to a BLS keystore JSON for vote signing (used for voting/attestations)
    #[arg(long = "bls.keystore-path")]
    pub bls_keystore_path: Option<PathBuf>,

    /// Password for the BLS keystore file
    #[arg(long = "bls.keystore-password")]
    pub bls_keystore_password: Option<String>,

    /// BLS private key for vote signing (hex; NOT RECOMMENDED for production)
    #[arg(long = "bls.private-key")]
    pub bls_private_key: Option<String>,

    /// Enable Enhanced Validator Network (EVN) features like disabling TX broadcast
    /// to/from EVN peers. Validators and sentry nodes should enable this.
    /// Can also be set via env var `BSC_EVN_ENABLED=true`.
    #[arg(long = "evn.enabled")]
    pub evn_enabled: bool,

    /// EVN peers as comma-separated 32-byte NodeIDs or 64-byte enode public keys.
    /// Env alternative: `BSC_EVN_NODEIDS_WHITELIST` (comma-separated)
    #[arg(long = "evn.whitelist-nodeids", value_delimiter = ',')]
    pub evn_whitelist_nodeids: Vec<String>,

    /// Producers whose blocks should also be sent in full to EVN peers (20-byte addresses).
    /// Env alternative: `BSC_EVN_PROXYED_VALIDATORS` (comma-separated, 0x-prefixed)
    #[arg(long = "evn.proxyed-validator", value_delimiter = ',')]
    pub evn_proxyed_validators: Vec<String>,

    /// Comma-separated bytes32 NodeIDs to add in StakeHub (0x-prefixed)
    #[arg(long = "evn.add-nodeid", value_delimiter = ',')]
    pub evn_add_nodeids: Vec<String>,

    /// Comma-separated bytes32 NodeIDs to remove in StakeHub (0x-prefixed)
    #[arg(long = "evn.remove-nodeid", value_delimiter = ',')]
    pub evn_remove_nodeids: Vec<String>,

    /// Comma-separated 64-byte enode public keys of proxied peers.
    /// A Sentry forwards full blocks from any producer and verified votes to these peers.
    /// Env alternative: `BSC_PROXYED_PEER_IDS` (comma-separated)
    #[arg(long = "proxyed-peers", value_delimiter = ',')]
    pub proxyed_peer_ids: Vec<String>,

    /// Disable TX broadcast forbidden for EVN peers.
    #[arg(long = "evn.disable-tx-broadcast-forbidden")]
    pub evn_disable_tx_broadcast_forbidden: bool,

    /// Block download, ancestor recovery, and active startup catch-up tuning.
    #[command(flatten)]
    pub block_sync: reth_bsc::node::network::block_import::config::BlockSyncArgs,

    /// Disable unsolicited transaction bodies and hash announcements to all peers.
    /// Receiving transactions, fetching them, and serving explicit requests remain enabled
    /// under the existing ingress and propagation policies. Intended for validators fed by
    /// fullnodes in controlled topologies; disabled by default.
    #[arg(long = "bsc.disable-proactive-tx-broadcast")]
    pub disable_proactive_tx_broadcast: bool,

    /// Extra recipients for ordinary full transactions (comma-separated 32-byte hex NodeIDs).
    #[arg(long = "bsc.tx-broadcast-full-peers", value_delimiter = ',', value_parser = parse_full_peer)]
    pub tx_broadcast_full_peers: Vec<alloy_primitives::B256>,

    /// Forward complete blocks between explicitly trusted Sentry links before Parlia verification.
    #[arg(long = "bsc.sentry-early-block-relay")]
    pub early_block_relay: bool,

    /// Authenticated source NodeIDs (32-byte hex, comma separated).
    #[arg(long = "bsc.sentry-early-block-relay-sources", value_delimiter = ',', value_parser = parse_full_peer)]
    pub early_relay_sources: Vec<alloy_primitives::B256>,

    /// Destination NodeIDs (32-byte hex, comma separated). Never inferred from EVN membership.
    #[arg(long = "bsc.sentry-early-block-relay-targets", value_delimiter = ',', value_parser = parse_full_peer)]
    pub early_relay_targets: Vec<alloy_primitives::B256>,

    /// Enable the latest nonce and balance overlay on ordinary RPC full nodes only.
    #[arg(long = "bsc.rpc-account-deltas")]
    pub rpc_account_deltas: bool,
}

// Go-BSC accepts both v4 public keys and their Keccak-256 NodeIDs.
fn normalize_evn_id(value: &str) -> eyre::Result<String> {
    let bytes = alloy_primitives::hex::decode(value.trim())
        .map_err(|_| eyre::eyre!("invalid hex in evn.whitelist-nodeids"))?;
    match bytes.len() {
        32 => Ok(alloy_primitives::hex::encode(bytes)),
        64 => Ok(alloy_primitives::hex::encode(alloy_primitives::keccak256(bytes))),
        _ => {
            Err(eyre::eyre!("evn.whitelist-nodeids expects a 32-byte NodeID or 64-byte public key"))
        }
    }
}

fn parse_proxy_peer(value: &str) -> eyre::Result<reth_network_api::PeerId> {
    value
        .trim()
        .parse()
        .map_err(|_| eyre::eyre!("proxyed-peers expects a 64-byte enode public key"))
}

fn parse_full_peer(value: &str) -> Result<alloy_primitives::B256, &'static str> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("expected a 64-character hexadecimal NodeID");
    }
    value.parse().map_err(|_| "invalid NodeID")
}

/// BSC default for `--gpo.ignoreprice` (wei), matching geth and pre-v2.2 reth-bsc.
///
/// BSC blocks carry many legitimate zero-gas-price transactions, most of them not sent
/// by the block's coinbase, so with upstream's default threshold of 0 they dominate the
/// gas-price-oracle sample and `eth_gasPrice` / `eth_maxPriorityFeePerGas` return 0.
const BSC_DEFAULT_GPO_IGNORE_PRICE: u64 = 2;

/// Returns true if `--gpo.ignoreprice` was passed explicitly, either as
/// `--gpo.ignoreprice <value>` or `--gpo.ignoreprice=<value>`.
fn user_set_gpo_ignore_price(mut args: impl Iterator<Item = String>) -> bool {
    args.any(|arg| arg == "--gpo.ignoreprice" || arg.starts_with("--gpo.ignoreprice="))
}

fn bsc_cli_command() -> clap::Command {
    Cli::<BscChainSpecParser, BscCliArgs>::command().mut_subcommand("node", |node| {
        node.mut_arg("max_seen_tx_history", |arg| {
            // Upstream's derived long help hardcodes its own 320-entry default.
            arg.help("Max number of seen transactions to remember per peer; BSC defaults to Geth's 32768-entry history.")
                .long_help(None)
        })
    })
}

/// The upstream command owns the chain database and only passes the chain spec to
/// our components builder. Read canonical headers from static files without opening
/// the chain MDBX environment a second time.
fn init_re_execute(matches: &clap::ArgMatches) -> eyre::Result<()> {
    use eyre::WrapErr;
    use reth_bsc::{consensus::parlia::provider::EnhancedDbSnapshotProvider, shared};
    use reth_chainspec::EthChainSpec;
    use reth_cli_commands::common::EnvironmentArgs;
    use reth_db::{mdbx::DatabaseArguments, open_db_read_only};
    use reth_provider::{providers::StaticFileProviderBuilder, HeaderProvider};

    let env = EnvironmentArgs::<BscChainSpecParser>::from_arg_matches(matches)?;
    let dir = env.datadir.resolve_datadir(env.chain.chain());
    let headers = StaticFileProviderBuilder::read_only(dir.static_files())
        .with_genesis_block_number(env.chain.genesis().number.unwrap_or_default())
        .build::<BscPrimitives>()?;
    let path = dir.data_dir().join(reth_bsc::consensus::parlia::db::PARLIA_SNAPSHOTS_DIR);
    let db = open_db_read_only(&path, DatabaseArguments::new(Default::default()))
        .wrap_err_with(|| format!("Cannot open Parlia snapshots at {}", path.display()))?;
    let snapshots = EnhancedDbSnapshotProvider::new(Arc::new(db), 2048, env.chain);
    shared::set_replay_header_provider(move |number| match headers.header_by_number(number) {
        Ok(header) => header,
        Err(err) => {
            tracing::error!(number, %err, "Failed to read canonical header for replay");
            None
        }
    })?;
    shared::set_snapshot_provider(Arc::new(snapshots))
        .map_err(|_| eyre::eyre!("Snapshot provider already initialized"))
}

fn main() -> eyre::Result<()> {
    reth_bsc::node::network::bsc_network_args()
        .try_init()
        .map_err(|_| eyre::eyre!("network defaults initialized before BSC defaults"))?;

    // Override reth's global version metadata so startup/P2P logs identify
    // this binary as Reth-BSC with its own version + commit.
    {
        use std::borrow::Cow;
        // The BSC release identifier (e.g. `0.1.0-fix`), derived from the nearest
        // git tag in build.rs. This is what distinguishes patch/fix releases that
        // share a Cargo package version.
        let bsc_version = env!("RETH_BSC_VERSION");
        let git_sha_short = env!("RETH_BSC_GIT_SHA");
        let git_sha_long = env!("RETH_BSC_GIT_SHA_LONG");

        let mut md = default_reth_version_metadata();
        // Capture the upstream Reth identity before we overwrite these fields, so
        // both the BSC and upstream builds can be reported in `reth --version`.
        let upstream_reth_version = md.cargo_pkg_version.clone();
        let upstream_reth_sha = md.vergen_git_sha_long.clone();
        let build_timestamp = md.vergen_build_timestamp.clone();
        let cargo_features = md.vergen_cargo_features.clone();
        let build_profile = md.build_profile_name.clone();

        md.name_client = Cow::Borrowed("Reth-BSC");
        // Expose the BSC release id as the primary version. This flows into the
        // `reth_info{version=...}` metric and the DB client version, so `0.1.0-fix`
        // is distinguishable from `0.1.0` without a commit-to-tag lookup.
        md.cargo_pkg_version = Cow::Borrowed(bsc_version);
        md.vergen_git_sha = Cow::Borrowed(git_sha_short);
        md.vergen_git_sha_long = Cow::Borrowed(git_sha_long);
        md.short_version = Cow::Owned(format!("{bsc_version} ({git_sha_short})"));
        // Report both the BSC release/commit and the upstream Reth version/commit
        // that this binary was built against.
        // Note: the CLI prepends the client name ("Reth-BSC") to the first line,
        // so line 0 is just "Version: ..." to render as "Reth-BSC Version: ...".
        md.long_version = Cow::Owned(format!(
            "Version: {bsc_version}\n\
             Commit SHA: {git_sha_long}\n\
             Upstream Reth Version: {upstream_reth_version}\n\
             Upstream Reth Commit SHA: {upstream_reth_sha}\n\
             Build Timestamp: {build_timestamp}\n\
             Build Features: {cargo_features}\n\
             Build Profile: {build_profile}",
        ));
        md.p2p_client_version = Cow::Owned(format!(
            "reth-bsc/v{bsc_version}-{git_sha_short}/{}",
            std::env::consts::OS,
        ));
        let _ = try_init_version_metadata(md);
    }

    reth_cli_util::sigsegv_handler::install();

    // Enable backtraces unless a RUST_BACKTRACE value has already been explicitly provided.
    if std::env::var_os("RUST_BACKTRACE").is_none() {
        std::env::set_var("RUST_BACKTRACE", "1");
    }

    let matches = bsc_cli_command().get_matches();
    if let Some(replay) = matches.subcommand_matches("re-execute") {
        init_re_execute(replay)?;
    }
    Cli::<BscChainSpecParser, BscCliArgs>::from_arg_matches(&matches)?.run_with_components::<BscNode>(
        |spec| {
            (
                BscEvmConfig::new(spec.clone()),
                Arc::new(BscConsensus::new(spec))
                    as Arc<dyn FullConsensus<BscPrimitives>>,
            )
        },
        async move |mut builder, args| {
            let fastnode = args.skip_state_root_validation;
            if fastnode {
                builder.config_mut().debug.skip_state_root = true;
                BscNode::enable_fastnode();
                tracing::info!("FastNode enabled: trusting header state roots and skipping trie maintenance");
            }
            let block_sync = args.block_sync.into_config()?;
            // Set genesis hash override if provided
            if let Err(e) = genesis_override::set_genesis_hash_override(args.genesis_hash) {
                tracing::error!("Failed to set genesis hash override: {}", e);
                return Err(e);
            }

            // The pruner reads this from the node config's chain spec at launch.
            if let Some(limit) = args.prune_delete_limit {
                let mut chain = (*builder.config().chain).clone();
                chain.inner.prune_delete_limit = limit as usize;
                builder.config_mut().chain = Arc::new(chain);
                tracing::info!(limit, "Prune delete limit override set");
            }

            if builder.config().rpc.ipcdisable {
                panic!("IPC is disabled, please enable it by setting --ipc.enable to true");
            }
            let ipc_path = builder.config().rpc.ipcpath.clone();

            // Apply the BSC gas-price-oracle default unless the user set the flag.
            if !user_set_gpo_ignore_price(std::env::args()) {
                builder.config_mut().rpc.gas_price_oracle.ignore_price =
                    BSC_DEFAULT_GPO_IGNORE_PRICE;
            }

            // v2.5 VALIDATION: parallel import sparse-trie state-root re-enabled.
            //
            // On reth v2.4.1 this was forced to `true` (serial import) because the sparse-trie
            // task corrupted shared state on a *reorg* block whose parent is a historical
            // (below-tip) in-memory block: `PreservedSparseTrie` reuse on an anchor mismatch
            // produced a wrong reconstructed parent state root, the block's computed root
            // mismatched its header, and the valid block was rejected — permanently stalling sync.
            // BSC parlia hits that reorg path constantly via out-of-turn "slash" blocks.
            //
            // reth v2.5 reworked that subsystem (overlay-manager anchoring, `anchor_hash`,
            // `into_trie_for -> Result<Option<..>>`). We set `false` here to exercise the parallel
            // import path and confirm on the devnet that v2.5 no longer diverges on the reorg path.
            // If a validator stalls with `mismatched block state root`, flip back to `true`.
            // 2026-08-20: fallback=false wedges PRODUCING validators — reth mis-roots an incoming
            // fork block during reorg (anchored to wrong parent state). Testing fallback=true.
            // TEST-ONLY (uncommitted): allow overriding via env so one binary can exercise both
            // the parallel sparse path (default false) and the serial path (true) — the latter is
            // needed to test the v2.5.1 storage-wipe batched-persistence fix (#26750).
            let state_root_fallback = std::env::var("STATE_ROOT_FALLBACK")
                .ok()
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            builder.config_mut().engine.state_root_fallback = state_root_fallback;
            tracing::info!(target: "reth_bsc", state_root_fallback, "engine.state_root_fallback");

            // Map CLI args into a global MiningConfig override before launching services
            {
                use reth_bsc::node::miner::{config as mining_config, MiningConfig};

                let mut mining_config: MiningConfig = if args.mining_dev {
                    // Dev mode: generate ephemeral keys
                    MiningConfig::development()
                } else {
                    // Start from env, then apply CLI toggles
                    MiningConfig::from_env()
                };

                use reth_bsc::node::miner::builder_registry::{validate_report_url, RegistryConfig};
                mining_config.enabled |= args.mining_enabled;
                mining_config.delegate_admission_to_sentry = args.delegate_admission_to_sentry;
                if mining_config.enabled && !args.delegate_admission_to_sentry {
                    mining_config.builder_registry = Some(RegistryConfig::new(
                        args.builder_registry_address.unwrap_or_default(),
                        args.builder_registry_interval,
                    )?);
                }
                if mining_config.enabled && args.delegate_admission_to_sentry {
                    tracing::warn!("Builder admission delegated to MEV sentry. Restrict inbound MEV RPC and gRPC to trusted sentries.");
                }
                if let Some(url) = args.mev_sentry_url.as_ref().filter(|url| !url.is_empty()) {
                    validate_report_url(url)?;
                    mining_config.mev_sentry_url = Some(url.clone());
                }

                if let Some(ref pk_hex) = args.private_key {
                    mining_config.private_key_hex = Some(pk_hex.clone());
                }

                if let Some(ref path) = args.keystore_path {
                    mining_config.keystore_path = Some(path.clone());
                }
                if let Some(ref pass) = args.keystore_password {
                    mining_config.keystore_password = Some(pass.clone());
                }

                // We'll derive and trust the validator address from the configured signing key when possible.
                // If not available, fall back to configured address (may be ZERO when disabled).
                mining_config.signing_key = if let Some(keystore_path) = &mining_config.keystore_path {
                    let password = mining_config.keystore_password.as_deref().unwrap_or("");
                    let signing_key = mining_config::keystore::load_private_key_from_keystore(keystore_path, password).
                        map_err(|e| eyre::eyre!("Failed to load private key from keystore: {}", e))?;
                    mining_config.validator_address = Some(mining_config::keystore::get_validator_address(&signing_key));
                    Some(signing_key)
                } else if let Some(hex_key) = &mining_config.private_key_hex {
                    let signing_key = mining_config::keystore::load_private_key_from_hex(hex_key).
                        map_err(|e| eyre::eyre!("Failed to load private key from hex: {}", e))?;
                    mining_config.validator_address = Some(mining_config::keystore::get_validator_address(&signing_key));
                    Some(signing_key)
                } else {
                    None
                };

                if let Some(gas_limit) = args.mining_gas_limit {
                    mining_config.gas_limit = Some(gas_limit);
                }

                if let Some(min_gas_tip) = args.mining_min_gas_tip {
                    mining_config.min_gas_tip = Some(min_gas_tip);
                }

                // CLI takes precedence over env BSC_MINING_USE_SPARSE_TRIE_STATE_ROOT.
                if args.mining_use_sparse_trie_state_root {
                    mining_config.use_sparse_trie_state_root = true;
                }

                // CLI takes precedence over env BSC_MINING_BID_BLOCK_ENABLED.
                if args.mining_bid_block_enabled {
                    mining_config.bid_block_enabled = true;
                }
                if let Some(threads) = args.mining_bid_block_verify_threads {
                    mining_config.bid_block_verify_threads = threads;
                }

                if let Some(port) = args.mining_mev_grpc_port {
                    mining_config.mev_grpc_port = port;
                }
                if args.mev_grpc_disabled {
                    mining_config.mev_grpc_disabled = true;
                }
                if let Some(concurrency) = args.mining_mev_grpc_concurrency {
                    mining_config.mev_grpc_concurrency = concurrency;
                }
                if let Some(timeout_ms) = args.mining_mev_grpc_request_timeout_ms {
                    mining_config.mev_grpc_request_timeout_ms = timeout_ms;
                }

                // Ensure keys are available if enabled but none provided
                mining_config = mining_config.ensure_keys_available();

                // Best-effort set; ignore error if already set
                if let Err(_boxed_config) = mining_config::set_global_mining_config(mining_config) {
                    tracing::warn!("Mining config already set, ignoring new configuration");
                }
            }

            // Initialize BLS signer from environment if provided
            // Prefer CLI over env vars
            if let Some(ref path) = args.bls_keystore_path {
                let pass = args.bls_keystore_password.as_deref().unwrap_or("");
                if let Err(e) = bls_signer::init_global_bls_signer_from_keystore(path, pass) {
                    tracing::error!("Failed to init BLS signer from keystore: {}", e);
                } else {
                    tracing::info!("Initialized BLS signer from CLI keystore path");
                }
            } else if let Some(ref hex) = args.bls_private_key {
                if let Err(e) = bls_signer::init_global_bls_signer_from_hex(hex) {
                    tracing::error!("Failed to init BLS signer from hex: {}", e);
                } else {
                    tracing::warn!("Initialized BLS signer from CLI hex (dev only)");
                }
            }

            // If not yet initialized, fall back to env-based initialization
            if !bls_signer::is_bls_signer_initialized() {
                tracing::debug!("BLS signer not initialized via CLI, attempting env vars");
                bls_signer::init_from_env_if_present();
            }

            if bls_signer::is_bls_signer_initialized() {
                reth_bsc::node::vote_journal::initialize()?;
            }

            // Initialize EVN configuration (CLI overrides env)
            {
                let enabled_from_env = std::env::var("BSC_EVN_ENABLED")
                    .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "True"))
                    .unwrap_or(false);
                let evn_enabled = args.evn_enabled || enabled_from_env;
                let disable_tx_broadcast_forbidden = args.evn_disable_tx_broadcast_forbidden;
                // Collect whitelist node IDs
                let whitelist_from_env = std::env::var("BSC_EVN_NODEIDS_WHITELIST")
                    .ok()
                    .map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>())
                    .unwrap_or_default();
                let mut whitelist_nodeids = whitelist_from_env.iter()
                    .chain(&args.evn_whitelist_nodeids)
                    .map(|id| normalize_evn_id(id))
                    .collect::<eyre::Result<Vec<_>>>()?;
                whitelist_nodeids.sort_unstable();
                whitelist_nodeids.dedup();

                // Collect proxyed validators
                let proxies_from_env = std::env::var("BSC_EVN_PROXYED_VALIDATORS")
                    .ok()
                    .map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>())
                    .unwrap_or_default();
                let mut parsed_validators = proxies_from_env.iter()
                    .chain(&args.evn_proxyed_validators)
                    .map(|s| s.trim().parse::<alloy_primitives::Address>()
                        .map_err(|_| eyre::eyre!("evn.proxyed-validator expects a validator address")))
                    .collect::<eyre::Result<Vec<_>>>()?;
                parsed_validators.sort_unstable();
                parsed_validators.dedup();

                // Parse EVN add/remove nodeids from CLI/env (optional)
                let parse_nodeids = |items: Vec<String>| -> Vec<[u8;32]> {
                    let mut out = Vec::new();
                    for s in items {
                        let s = s.trim();
                        if s.is_empty() { continue; }
                        let hex = s.strip_prefix("0x").unwrap_or(s);
                        if let Ok(bytes) = alloy_primitives::hex::decode(hex) {
                            if bytes.len() == 32 {
                                let mut arr = [0u8; 32];
                                arr.copy_from_slice(&bytes);
                                out.push(arr);
                            } else {
                                tracing::warn!("Ignoring nodeID with invalid length (need 32 bytes): {}", s);
                            }
                        } else {
                            tracing::warn!("Ignoring invalid hex nodeID: {}", s);
                        }
                    }
                    out
                };

                let cfg = reth_bsc::node::network::evn::EvnConfig {
                    enabled: evn_enabled,
                    disable_tx_broadcast_forbidden,
                    whitelist_nodeids,
                    proxyed_validators: parsed_validators,
                    nodeids_to_add: parse_nodeids(args.evn_add_nodeids.clone()),
                    nodeids_to_remove: parse_nodeids(args.evn_remove_nodeids.clone()),
                };
                tracing::debug!(target: "bsc::init", "EVN is enabled: {}, config: {:?}", evn_enabled, cfg);
                let _ = reth_bsc::node::network::evn::set_global_evn_config(cfg);
            }

            // Collect and parse proxyed peer IDs from CLI/env
            let proxyed_peer_ids = {
                let peers_from_env = std::env::var("BSC_PROXYED_PEER_IDS")
                    .ok()
                    .map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>())
                    .unwrap_or_default();
                let mut peers = peers_from_env.iter()
                    .chain(&args.proxyed_peer_ids)
                    .map(|id| parse_proxy_peer(id))
                    .collect::<eyre::Result<Vec<_>>>()?;
                peers.sort_unstable();
                peers.dedup();
                peers
            };

            // Store proxyed peer IDs for later use in network configuration
            if !proxyed_peer_ids.is_empty() {
                if let Err(e) = reth_bsc::shared::set_proxyed_peer_ids(proxyed_peer_ids) {
                    tracing::warn!(target: "bsc::init", "Failed to set proxyed peer IDs: {:?}", e);
                }
            }

            let mev_grpc_config =
                reth_bsc::node::miner::config::get_global_mining_config().and_then(|config| {
                    let port = config.get_mev_grpc_port();
                    config.is_mev_grpc_enabled().then(|| {
                        (
                            port,
                            reth_bsc::grpc::mev::MevGrpcConfig::new(
                                config.get_mev_grpc_concurrency(),
                                std::time::Duration::from_millis(
                                    config.get_mev_grpc_request_timeout_ms(),
                                ),
                            ),
                        )
                    })
                });
            // Match go-bsc: the gRPC listener uses the configured HTTP bind host and an independent
            // port. The handle crosses the synchronous RPC-extension hook so it can be shut down
            // after the node exit future resolves.
            let mev_grpc_host = builder.config().rpc.http_addr;
            let mev_grpc_handle = Arc::new(std::sync::Mutex::new(None));
            let mev_grpc_handle_for_rpc = Arc::clone(&mev_grpc_handle);

            use reth_bsc::node::network::evn::NetworkRole;
            let account_deltas = args.rpc_account_deltas && !fastnode &&
                NetworkRole::current() == NetworkRole::FullNode;
            if args.rpc_account_deltas && !account_deltas {
                tracing::warn!("Ignoring --bsc.rpc-account-deltas outside RPC full node mode");
            }
            let early_relay = reth_bsc::node::network::EarlyRelayConfig::new(
                NetworkRole::current(),
                args.early_block_relay,
                &args.early_relay_sources,
                &args.early_relay_targets,
            )?;
            let (node, engine_handle_tx) = BscNode::new();
            let node = node
                .with_block_sync(block_sync.clone())
                .with_early_relay(early_relay)
                .with_full_tx_peers(Arc::new(args.tx_broadcast_full_peers.iter().copied().collect()))
                .with_disable_proactive_tx_broadcast(args.disable_proactive_tx_broadcast);
            let NodeHandle { node, node_exit_future: exit_future } =
                builder.node(node)
                    .extend_rpc_modules(move |ctx| {
                        // Reth registers this Flashbots method with eth. Keep it disabled for now
                        // because BSC has no known use for it and Go-BSC does not expose it.
                        ctx.modules.remove_method_from_configured("eth_callBundle");

                        let metrics_enabled = ctx.config().metrics.prometheus.is_some()
                            || ctx.config().metrics.push_gateway_url.is_some();
                        if metrics_enabled {
                            reth_bsc::evm::precompiles::cas20::enable_metrics();
                        }
                        // Every BSC namespace below is registered with `merge_if_module_configured`
                        // rather than `merge_configured`: the latter merges into every configured
                        // transport regardless of `--http.api`/`--ws.api`, so operator namespace
                        // selection was silently ignored for the BSC-specific APIs. That left
                        // `admin_setBidBlockPermission`, `miner_stop`, `miner_setGasLimit`,
                        // `miner_setEtherbase` and `miner_addBuilder`/`removeBuilder` callable
                        // unauthenticated on any node with HTTP enabled, even when the operator had
                        // excluded those namespaces — geth honours the equivalent `HTTPModules`
                        // setting, so this was also a parity gap.
                        use reth_rpc_server_types::RethRpcModule;

                        tracing::info!("Start to register Parlia RPC API...");
                        use reth_bsc::rpc::parlia::{ParliaApiImpl, ParliaApiServer, DynSnapshotProvider};

                        let snapshot_provider = if let Some(provider) = reth_bsc::shared::get_snapshot_provider() {
                            provider.clone()
                        } else {
                            tracing::error!("Failed to register Parlia RPC due to can not get snapshot provider");
                            return Err(eyre::eyre!("Failed to get snapshot provider"));
                        };

                        let wrapped_provider = Arc::new(DynSnapshotProvider::new(snapshot_provider));
                        let parlia_api = ParliaApiImpl::new(wrapped_provider, ctx.provider().clone());
                        // `parlia` stays unconditional: reth's CLI rejects module names outside its
                        // known set ("Invalid RPC module 'parlia' in http.api"), so gating it on
                        // `RethRpcModule::Other("parlia")` would make the namespace unreachable —
                        // an operator has no way to ask for it back. That is acceptable here and
                        // only here, because every `parlia_*` method is read-only (snapshot,
                        // validator and justified/finalized queries, plus two calldata encoders);
                        // none mutates node state. The namespaces that do — admin, miner, mev —
                        // are gated below.
                        ctx.modules.merge_configured(parlia_api.into_rpc())?;
                        tracing::info!("Succeed to register Parlia RPC API");

                        tracing::info!("Start to register MEV RPC API...");
                        use reth_bsc::rpc::mev::{MevApiImpl, BscMevApiServer};

                        // Get snapshot provider and chain spec for MEV API
                        let snapshot_provider = if let Some(provider) = reth_bsc::shared::get_snapshot_provider() {
                            provider.clone()
                        } else {
                            tracing::warn!("Snapshot provider not available, MEV RPC API not registered");
                            return Ok(());
                        };

                        // Get chain spec from context
                        let chain_spec = std::sync::Arc::new(ctx.config().chain.clone().as_ref().clone());
                        let mev_api = Arc::new(MevApiImpl::new(snapshot_provider, chain_spec));
                        ctx.modules.merge_if_module_configured(RethRpcModule::Mev, mev_api.as_ref().clone().into_rpc())?;
                        tracing::info!("Succeed to register MEV RPC API");

                        tracing::info!("Start to register Miner RPC API...");
                        use reth_bsc::rpc::miner::{BscMinerApiImpl, BscMinerApiServer};

                        // Remove reth's built-in MinerApi methods (registered on IPC by default)
                        // to avoid conflicts with our BscMinerApi which redefines them
                        ctx.modules.remove_method_from_configured("miner_setExtra");
                        ctx.modules.remove_method_from_configured("miner_setGasPrice");
                        ctx.modules.remove_method_from_configured("miner_setGasLimit");
                        let miner_api = BscMinerApiImpl::new();
                        ctx.modules.merge_if_module_configured(RethRpcModule::Miner, miner_api.into_rpc())?;
                        tracing::info!("Succeed to register Miner RPC API");

                        tracing::info!("Start to register BSC Eth extension API (eth_coinbase, eth_health, eth_getCAS20TokenInfo)...");
                        use reth_bsc::rpc::eth_ext::{BscEthExtApiImpl, BscEthExtApiServer};
                        use reth_rpc_eth_api::helpers::SpawnBlocking;

                        // Remove the default unimplemented eth_coinbase before registering our version
                        ctx.modules.remove_method_from_configured("eth_coinbase");
                        let rpc_health = reth_bsc::rpc::health::RpcHealth::default();
                        let eth_ext_api = BscEthExtApiImpl::new(
                            ctx.provider().clone(),
                            ctx.registry.eth_api().blocking_io_task_guard().clone(),
                            rpc_health.clone(),
                        );
                        ctx.modules.merge_if_module_configured(RethRpcModule::Eth, eth_ext_api.into_rpc())?;
                        tracing::info!("Succeed to register BSC Eth extension API");

                        if account_deltas {
                            use reth_bsc::rpc::account_deltas::{AccountDeltas, AccountReadsServer};
                            let api = AccountDeltas::new(
                                ctx.registry.eth_api().clone(),
                                ctx.provider().clone(),
                                ctx.provider().canonical_in_memory_state(),
                            );
                            ctx.modules.remove_method_from_configured("eth_getTransactionCount");
                            ctx.modules.remove_method_from_configured("eth_getBalance");
                            ctx.modules.merge_if_module_configured(RethRpcModule::Eth, api.into_rpc())?;
                        }

                        use reth_bsc::rpc::header::{BscBlockApiImpl, BscBlockApiServer};
                        for method in reth_bsc::rpc::header::METHODS {
                            ctx.modules.remove_method_from_configured(method);
                        }
                        let block_api = BscBlockApiImpl(ctx.registry.eth_api().clone());
                        ctx.modules.merge_if_module_configured(RethRpcModule::Eth, block_api.into_rpc())?;
                        let auth_block_api = BscBlockApiImpl(ctx.registry.eth_api().clone());
                        ctx.auth_module.replace_auth_methods(auth_block_api.into_auth_rpc())?;

                        use reth_bsc::rpc::access_list::{BscAccessListApiImpl, BscAccessListApiServer};
                        ctx.modules.remove_method_from_configured("eth_createAccessList");
                        let access_list_api = BscAccessListApiImpl(ctx.registry.eth_api().clone());
                        ctx.modules.merge_if_module_configured(RethRpcModule::Eth, access_list_api.into_rpc())?;

                        use reth_bsc::rpc::code_overrides::{BscCodeOverridesApiImpl, BscCodeOverridesApiServer};
                        for method in ["eth_call", "eth_estimateGas", "eth_callMany", "eth_simulateV1"] {
                            ctx.modules.remove_method_from_configured(method);
                        }
                        let overrides_api = BscCodeOverridesApiImpl(ctx.registry.eth_api().clone());
                        ctx.modules.merge_if_module_configured(RethRpcModule::Eth, overrides_api.into_rpc())?;

                        use reth_bsc::rpc::prestate::BscPrestateApiImpl;
                        for method in reth_bsc::rpc::prestate::METHODS {
                            ctx.modules.remove_method_from_configured(method);
                        }
                        let prestate_api = BscPrestateApiImpl(ctx.registry.debug_api());
                        ctx.modules.merge_if_module_configured(RethRpcModule::Debug, prestate_api.into_rpc())?;

                        tracing::info!("Start to register BSC Admin RPC API (admin_setBidBlockPermission, admin_nodeInfo)...");
                        use reth_bsc::rpc::admin::{BscAdminApiImpl, BscAdminApiServer};

                        let admin_api = BscAdminApiImpl::new();
                        ctx.modules.merge_if_module_configured(RethRpcModule::Admin, admin_api.into_rpc())?;

                        use reth_bsc::rpc::admin::{BscNodeInfoApiImpl, BscNodeInfoApiServer};
                        ctx.modules.remove_method_from_configured("admin_nodeInfo");
                        let node_info_api = BscNodeInfoApiImpl(ctx.registry.admin_api());
                        ctx.modules.merge_if_module_configured(RethRpcModule::Admin, node_info_api.into_rpc())?;
                        tracing::info!("Succeed to register BSC Admin RPC API");

                        tracing::info!("Start to register Blob RPC API...");
                        use reth_bsc::rpc::blob::{BlobApiImpl, BlobApiServer};

                        // Get pool and provider from context
                        let pool = ctx.pool().clone();
                        let provider = ctx.provider().clone();

                        let blob_api = BlobApiImpl::new(pool, provider, ctx.config().pruning.minimal);
                        ctx.modules.merge_if_module_configured(RethRpcModule::Eth, blob_api.into_rpc())?;
                        tracing::info!("Succeed to register Blob RPC API");

                        // Debug-only builder extraction seam for BEP-675 e2e testing
                        // (bep675 testing plan, Tier 2). Off unless explicitly enabled.
                        if std::env::var("BSC_DEBUG_BUILDER").map(|v| v == "true").unwrap_or(false) {
                            tracing::info!("Start to register Debug Builder RPC API (debug_buildCandidateBlock)...");
                            use reth_bsc::rpc::debug_builder::{BscDebugBuilderApiServer, DebugBuilderApiImpl};
                            let chain_spec = std::sync::Arc::new(ctx.config().chain.clone().as_ref().clone());
                            let debug_builder_api = DebugBuilderApiImpl::new(ctx.provider().clone(), chain_spec);
                            ctx.modules.merge_if_module_configured(RethRpcModule::Debug, debug_builder_api.into_rpc())?;
                            tracing::info!("Succeed to register Debug Builder RPC API");
                        }

                        tracing::info!("Start to register eth_config (EIP-7910) API...");
                        use reth::api::FullNodeComponents;
                        use reth_bsc::rpc::{BscEthConfigApiServer, BscEthConfigHandler};

                        let eth_config = BscEthConfigHandler::new(
                            ctx.provider().clone(),
                            ctx.node().evm_config().clone(),
                        );
                        ctx.modules.merge_if_module_configured(RethRpcModule::Eth, eth_config.into_rpc())?;
                        tracing::info!("Succeed to register eth_config (EIP-7910) API");

                        if fastnode {
                            for method in ["eth_getProof", "eth_getMultiProof", "eth_getAccount"] {
                                ctx.modules.remove_method_from_configured(method);
                                ctx.auth_module.remove_auth_method(method);
                            }
                        }
                        rpc_health.instrument(ctx.modules, metrics_enabled)?;

                        // Bind only after all RPC module registration succeeded, so a later merge
                        // error cannot leave a detached gRPC listener behind during failed startup.
                        if let Some((port, grpc_config)) = mev_grpc_config {
                            let listen_addr = std::net::SocketAddr::new(mev_grpc_host, port);
                            let handle = reth_bsc::grpc::mev::start_mev_grpc_server(
                                listen_addr,
                                grpc_config,
                                mev_api,
                            )?;
                            *mev_grpc_handle_for_rpc.lock().unwrap() = Some(handle);
                        }
                        Ok(())
                    })
                    .launch_with_fn(|builder| {
                        let launcher = builder.engine_api_launcher().with_backfill(
                            reth_bsc::node::startup_recovery::BscRecoveryBackfill,
                        );
                        builder.launch_with(launcher)
                    }).await?;

            // Send the engine handle to the network
            engine_handle_tx.send(node.beacon_engine_handle.clone()).unwrap();
            reth_bsc::shared::set_engine_api_tx(node.engine_api_tx.clone().unwrap()).unwrap();
            tracing::debug!("set engine api tx successfully");

            // Publish CanonicalInMemoryState so the sparse-trie spawner can resolve
            // in-memory parents back to the on-disk anchor. Concrete `BlockchainProvider`
            // is only reachable here (post-launch); the generic builder context isn't.
            let _ = reth_bsc::shared::set_canonical_in_memory_state(
                node.provider.canonical_in_memory_state(),
            );

            // Set the IPC client. IPC is required (see the `--ipc.disable` check above), so a
            // failure here is a startup error rather than something to panic on.
            reth_bsc::shared::set_ipc_client(ipc_path).await?;

            if let Some(registry) = reth_bsc::node::miner::config::get_global_mining_config()
                .and_then(|config| config.builder_registry)
            {
                let builders = reth_bsc::shared::get_builder_whitelist()
                    .ok_or_else(|| eyre::eyre!("MEV builder directory not initialized"))?;
                registry.spawn(
                    &node.task_executor,
                    node.provider.clone(),
                    node.rpc_registry.eth_api().clone(),
                    builders,
                );
            }

            let recovery_provider = node.provider.clone();
            let recovery_engine = node.beacon_engine_handle.clone();
            let recovery_network = node.network.clone();
            let recovery_chain_spec = node.chain_spec();
            node.task_executor.spawn_critical_task("bsc-startup-recovery", async move {
                if let Err(error) = reth_bsc::node::startup_recovery::run(
                    recovery_provider, recovery_engine,
                ).await {
                    tracing::error!(target: "bsc::startup_recovery", %error, "Startup finality recovery failed");
                    panic!("Startup finality recovery failed: {error}");
                }
            });
            let sync_provider = node.provider.clone();
            let sync_engine = node.beacon_engine_handle.clone();
            node.task_executor.spawn_critical_task("bsc-startup-sync", async move {
                reth_bsc::node::startup_sync::run_with_config(
                    sync_provider, sync_engine, recovery_network, recovery_chain_spec, block_sync,
                ).await;
            });

            let grpc_handle = mev_grpc_handle.lock().unwrap().take();
            let exit_result = exit_future.await;
            if let Some(handle) = grpc_handle {
                handle.shutdown().await;
            }
            exit_result
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn args(v: &[&str]) -> std::vec::IntoIter<String> {
        v.iter().map(|s| s.to_string()).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn detects_explicit_gpo_ignore_price() {
        assert!(user_set_gpo_ignore_price(args(&["reth-bsc", "node", "--gpo.ignoreprice", "0"])));
        assert!(user_set_gpo_ignore_price(args(&["reth-bsc", "node", "--gpo.ignoreprice=7"])));
        assert!(!user_set_gpo_ignore_price(args(&["reth-bsc", "node", "--chain", "bsc"])));
        assert!(!user_set_gpo_ignore_price(args(&["reth-bsc", "node", "--gpo.blocks", "20"])));
    }

    #[test]
    fn fastnode_requires_explicit_state_root_option() {
        for (flags, expected) in [
            (vec!["--minimal"], false),
            (vec!["--minimal", "--engine.skip-state-root-validation"], true),
        ] {
            let matches = bsc_cli_command()
                .try_get_matches_from(["reth-bsc", "node"].into_iter().chain(flags))
                .unwrap();
            let cli = Cli::<BscChainSpecParser, BscCliArgs>::from_arg_matches(&matches).unwrap();
            let reth::cli::Commands::Node(node) = cli.command else {
                panic!("node command expected")
            };
            assert_eq!(node.ext.skip_state_root_validation, expected);
        }
    }

    #[test]
    fn builder_registry_cli_uses_duration_and_proxy_address() {
        let address = "0x0000000000000000000000000000000000001234";
        let cli = Cli::<BscChainSpecParser, BscCliArgs>::try_parse_from([
            "reth-bsc",
            "node",
            "--mev.builder-registry.contract-address",
            address,
            "--mev.builder-registry.poll-interval",
            "500ms",
        ])
        .unwrap();
        let reth::cli::Commands::Node(node) = cli.command else { panic!("node command expected") };
        assert!(!node.ext.delegate_admission_to_sentry);
        assert_eq!(node.ext.builder_registry_address, Some(address.parse().unwrap()));
        assert_eq!(node.ext.builder_registry_interval, std::time::Duration::from_millis(500));

        let cli = Cli::<BscChainSpecParser, BscCliArgs>::try_parse_from([
            "reth-bsc",
            "node",
            "--mev.delegate-admission-to-sentry",
        ])
        .unwrap();
        let reth::cli::Commands::Node(node) = cli.command else { panic!("node command expected") };
        assert!(node.ext.delegate_admission_to_sentry);
        assert!(node.ext.builder_registry_address.is_none());
    }

    #[test]
    fn real_node_cli_exposes_and_parses_block_sync_tuning() {
        let help =
            Cli::<BscChainSpecParser, BscCliArgs>::try_parse_from(["reth-bsc", "node", "--help"])
                .unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(help.to_string().contains("--bsc.block-sync.quick-timeout"));
        let cli = Cli::<BscChainSpecParser, BscCliArgs>::try_parse_from([
            "reth-bsc",
            "node",
            "--bsc.block-sync.max-head-fetches",
            "48",
            "--bsc.block-sync.quick-timeout",
            "80ms",
        ])
        .unwrap();
        let reth::cli::Commands::Node(node) = cli.command else { panic!("node command expected") };
        assert_eq!(node.ext.block_sync.max_head_fetches, 48);
        assert_eq!(node.ext.block_sync.quick_timeout, std::time::Duration::from_millis(80));
        node.ext.block_sync.into_config().unwrap();
    }

    #[test]
    fn explicit_transaction_history_overrides_network_default() {
        let matches = bsc_cli_command()
            .try_get_matches_from(["reth-bsc", "node", "--max-seen-tx-history", "64000"])
            .unwrap();
        let cli = Cli::<BscChainSpecParser, BscCliArgs>::from_arg_matches(&matches).unwrap();
        let reth::cli::Commands::Node(node) = cli.command else { panic!("node command expected") };
        assert_eq!(
            node.network.transactions_manager_config().max_transactions_seen_by_peer_history,
            64000
        );
    }

    #[test]
    fn transaction_history_help_describes_bsc_default() {
        let help =
            bsc_cli_command().try_get_matches_from(["reth-bsc", "node", "--help"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let text = help.to_string();
        assert!(text.contains("BSC defaults to Geth's 32768-entry history"));
        assert!(!text.contains("Default is 320 transaction hashes"));
    }

    #[test]
    fn sentry_ids_accept_go_public_keys_and_distinguish_proxy_peers_from_node_ids() {
        let key = "ab".repeat(64);
        let id = alloy_primitives::hex::encode(alloy_primitives::keccak256([0xab; 64]));
        assert_eq!(normalize_evn_id(&key).unwrap(), id);
        assert_eq!(normalize_evn_id(&format!("0x{}", id.to_uppercase())).unwrap(), id);
        assert_eq!(parse_proxy_peer(&format!("0x{key}")).unwrap().as_slice(), &[0xab; 64]);
        assert!(parse_proxy_peer(&id).is_err());
        for bad in ["".to_owned(), "ff".repeat(33), "gg".repeat(64)] {
            assert!(normalize_evn_id(&bad).is_err());
            assert!(parse_proxy_peer(&bad).is_err());
        }
    }

    #[test]
    fn early_relay_cli_requires_node_ids_and_defaults_off() {
        let id = "ab".repeat(32);
        let key = "ab".repeat(64);
        for flag in
            ["--bsc.sentry-early-block-relay-sources", "--bsc.sentry-early-block-relay-targets"]
        {
            assert!(bsc_cli_command()
                .try_get_matches_from(["reth-bsc", "node", flag, &key])
                .is_err());
        }
        for enabled in [false, true] {
            let mut args = vec!["reth-bsc", "node"];
            if enabled {
                args.extend([
                    "--bsc.sentry-early-block-relay",
                    "--bsc.sentry-early-block-relay-sources",
                    &id,
                    "--bsc.sentry-early-block-relay-targets",
                    &id,
                ]);
            }
            let matches = bsc_cli_command().try_get_matches_from(args).unwrap();
            let cli = Cli::<BscChainSpecParser, BscCliArgs>::from_arg_matches(&matches).unwrap();
            let reth::cli::Commands::Node(node) = cli.command else { panic!() };
            assert_eq!(node.ext.early_block_relay, enabled);
            assert_eq!(node.ext.early_relay_sources.len(), usize::from(enabled));
            assert_eq!(node.ext.early_relay_targets.len(), usize::from(enabled));
        }
    }

    #[test]
    fn fullnode_options_are_opt_in_and_reject_bad_ids() {
        for invalid in ["", "ab", &"a".repeat(128), &"g".repeat(64)] {
            assert!(bsc_cli_command()
                .try_get_matches_from([
                    "reth-bsc",
                    "node",
                    "--bsc.tx-broadcast-full-peers",
                    invalid
                ])
                .is_err());
        }
        let id = "af".repeat(32);
        for enabled in [true, false] {
            let list = format!("{id},{}", id.to_uppercase());
            let mut args = vec!["reth-bsc", "node"];
            if enabled {
                args.extend(["--bsc.rpc-account-deltas", "--bsc.tx-broadcast-full-peers", &list]);
            }
            let matches = bsc_cli_command().try_get_matches_from(args).unwrap();
            let cli = Cli::<BscChainSpecParser, BscCliArgs>::from_arg_matches(&matches).unwrap();
            let reth::cli::Commands::Node(node) = cli.command else { panic!() };
            assert_eq!(node.ext.rpc_account_deltas, enabled);
            assert_eq!(node.ext.tx_broadcast_full_peers.len(), if enabled { 2 } else { 0 });
            if enabled {
                assert_eq!(
                    node.ext.tx_broadcast_full_peers[0],
                    node.ext.tx_broadcast_full_peers[1]
                );
            }
        }
    }

    #[test]
    fn proactive_transaction_broadcast_switch_is_opt_in() {
        for disabled in [false, true] {
            let mut argv = vec!["reth-bsc", "node"];
            if disabled {
                argv.push("--bsc.disable-proactive-tx-broadcast");
            }
            let matches = bsc_cli_command().try_get_matches_from(argv).unwrap();
            let cli = Cli::<BscChainSpecParser, BscCliArgs>::from_arg_matches(&matches).unwrap();
            let reth::cli::Commands::Node(node) = cli.command else {
                panic!("node command expected")
            };
            assert_eq!(node.ext.disable_proactive_tx_broadcast, disabled);
            assert!(!node.network.disable_tx_gossip);
            assert_eq!(
                node.network.tx_propagation_policy,
                reth_network::transactions::config::TransactionPropagationKind::All
            );
        }
    }
}
