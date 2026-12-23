use alloy_primitives::Address;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    OnceLock,
};
use tokio::sync::broadcast;

/// Derive networking behavior from the existing startup configuration. A validator
/// remains a validator while mining is temporarily paused or EVN sync is pending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkRole {
    FullNode,
    Sentry,
    Validator,
}

impl NetworkRole {
    pub fn current() -> Self {
        Self::from_config(
            crate::node::miner::config::get_global_mining_config().is_some_and(|cfg| cfg.enabled),
            crate::consensus::parlia::bls_signer::is_bls_signer_initialized(),
            is_evn_enabled(),
            get_global_evn_config().is_some_and(|cfg| !cfg.proxyed_validators.is_empty()) ||
                crate::shared::get_proxyed_peer_ids().is_some_and(|ids| !ids.is_empty()),
        )
    }

    fn from_config(mining: bool, signer: bool, evn: bool, proxy: bool) -> Self {
        if mining || signer {
            Self::Validator
        } else if evn || proxy {
            Self::Sentry
        } else {
            Self::FullNode
        }
    }
}

/// EVN configuration
#[derive(Clone, Debug, Default)]
pub struct EvnConfig {
    pub enabled: bool,
    pub disable_tx_broadcast_forbidden: bool,
    pub whitelist_nodeids: Vec<String>,
    pub proxyed_validators: Vec<Address>,
    pub nodeids_to_add: Vec<[u8; 32]>,
    pub nodeids_to_remove: Vec<[u8; 32]>,
}

impl EvnConfig {
    /// Only expand full-block fanout beyond local proxies for these producers.
    pub(super) fn broadcast_to_evn(&self, producer: Address, local: Option<Address>) -> bool {
        self.enabled && (local == Some(producer) || self.proxyed_validators.contains(&producer))
    }
}

/// Global EVN config
static GLOBAL_EVN_CONFIG: OnceLock<EvnConfig> = OnceLock::new();

/// Sets the global EVN config. Returns an error if already set.
pub fn set_global_evn_config(cfg: EvnConfig) -> Result<(), EvnConfig> {
    GLOBAL_EVN_CONFIG.set(cfg)
}

/// Convenience: set only enabled flag.
pub fn set_global_evn_enabled(enabled: bool) -> Result<(), bool> {
    if let Some(cfg) = GLOBAL_EVN_CONFIG.get() {
        let mut new = cfg.clone();
        new.enabled = enabled;
        return GLOBAL_EVN_CONFIG.set(new).map_err(|_| enabled);
    }
    GLOBAL_EVN_CONFIG.set(EvnConfig { enabled, ..Default::default() }).map_err(|_| enabled)
}

/// Returns the global EVN config if set.
pub fn get_global_evn_config() -> Option<&'static EvnConfig> {
    GLOBAL_EVN_CONFIG.get()
}

/// Returns true if EVN is enabled globally either via explicit global set or
/// via environment variable fallback.
pub fn is_evn_enabled() -> bool {
    if let Some(cfg) = GLOBAL_EVN_CONFIG.get() {
        return cfg.enabled;
    }
    // Fallback to environment var if global not initialized by CLI.
    std::env::var("BSC_EVN_ENABLED")
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "True"))
        .unwrap_or(false)
}

/// Global EVN synced flag (armed after node is considered synced)
static EVN_SYNCED: AtomicBool = AtomicBool::new(false);
static EVN_ARMED_TX: OnceLock<broadcast::Sender<()>> = OnceLock::new();

/// Mark EVN as synced/armed. Once set to true it stays true.
pub fn set_evn_synced(synced: bool) {
    if synced {
        EVN_SYNCED.store(true, Ordering::Relaxed);
        // Broadcast EVN-armed event (create channel lazily)
        if let Some(tx) = EVN_ARMED_TX.get() {
            let _ = tx.send(());
        }
    } else {
        // keep it sticky-on to mirror geth behavior once synced; do not flip off
    }
}

/// Returns whether EVN is considered synced/armed.
pub fn is_evn_synced() -> bool {
    EVN_SYNCED.load(Ordering::Relaxed)
}

/// EVN is ready only when enabled and synced (post-initial-sync)
pub fn is_evn_ready() -> bool {
    is_evn_enabled() && is_evn_synced()
}

/// Returns a receiver for EVN armed notifications; creates the channel if missing.
pub fn subscribe_evn_armed() -> broadcast::Receiver<()> {
    let tx = EVN_ARMED_TX.get_or_init(|| broadcast::channel(4).0);
    tx.subscribe()
}

// --- One-time application guard for StakeHub NodeIDs actions ---
/// Tuple of (node IDs to add, node IDs to remove)
pub type NodeIdsActions = (Vec<[u8; 32]>, Vec<[u8; 32]>);
// Ensures we only include add/remove NodeIDs system transactions once per process lifetime.
static NODEIDS_ACTION_APPLIED: AtomicBool = AtomicBool::new(false);

/// Returns configured NodeIDs add/remove lists exactly once if any are set.
/// Subsequent calls return None to avoid re-including the same actions in multiple blocks.
pub fn take_nodeids_actions_once() -> Option<NodeIdsActions> {
    let cfg = GLOBAL_EVN_CONFIG.get()?;
    let has_actions = !cfg.nodeids_to_add.is_empty() || !cfg.nodeids_to_remove.is_empty();
    if !has_actions {
        return None;
    }
    if NODEIDS_ACTION_APPLIED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        Some((cfg.nodeids_to_add.clone(), cfg.nodeids_to_remove.clone()))
    } else {
        None
    }
}

#[cfg(test)]
mod role_tests {
    use super::{
        Address, EvnConfig,
        NetworkRole::{self, *},
    };

    #[test]
    fn evn_expansion_requires_an_eligible_producer() {
        let producer = Address::repeat_byte(1);
        let local = Address::repeat_byte(2);
        let mut cfg = EvnConfig { proxyed_validators: vec![producer], ..Default::default() };
        assert!(!cfg.broadcast_to_evn(producer, Some(local)));
        cfg.enabled = true;
        assert!(cfg.broadcast_to_evn(producer, None));
        assert!(cfg.broadcast_to_evn(local, Some(local)));
        assert!(!cfg.broadcast_to_evn(local, None));
        assert!(!cfg.broadcast_to_evn(Address::ZERO, None));
    }

    #[test]
    fn signing_or_mining_takes_precedence_over_sentry_configuration() {
        for evn in [false, true] {
            for proxy in [false, true] {
                let role = NetworkRole::from_config(false, false, evn, proxy);
                assert_eq!(role, if evn || proxy { Sentry } else { FullNode });
                for (mine, sign) in [(true, false), (false, true), (true, true)] {
                    assert_eq!(NetworkRole::from_config(mine, sign, evn, proxy), Validator);
                }
            }
        }
    }
}
