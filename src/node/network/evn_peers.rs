use alloy_primitives::keccak256;
use once_cell::sync::Lazy;
use reth_network_api::PeerId;
use std::{collections::HashSet, sync::RwLock};

use crate::{
    chainspec::BscChainSpec,
    consensus::parlia::snapshot::MAXWELL_EPOCH_LENGTH,
    hardforks::BscHardforks,
    node::{evm::pre_execution::view_call_at_header, primitives::BscPrimitives},
    system_contracts::{SystemContract, STAKE_HUB_CONTRACT},
};
use alloy_primitives::U256;
use alloy_sol_types::{sol, SolCall};
use reth_primitives_traits::SealedHeader;
use reth_provider::{
    BlockReaderIdExt, CanonStateNotification, CanonStateNotifications, EvmStateProviderAdapter,
    StateProviderFactory,
};
use reth_revm::{database::StateProviderDatabase, db::State};
use std::{sync::Arc, time::Duration};

sol! {
    function getValidators(uint256 offset, uint256 limit)
        external view returns (address[] operatorAddrs, address[] creditAddrs, uint256 totalLength);
}

/// Read both StakeHub calls at the same block, using operator addresses as Go-BSC does.
pub(super) fn canonical_nodeids(
    provider: &impl StateProviderFactory,
    spec: &Arc<BscChainSpec>,
    header: &SealedHeader,
) -> eyre::Result<HashSet<[u8; 32]>> {
    if !spec.is_maxwell_active_at_timestamp(header.number, header.timestamp) {
        return Ok(HashSet::new());
    }
    let state = provider.state_by_block_hash(header.hash())?;
    let mut db = State::builder()
        .with_database(StateProviderDatabase::new(EvmStateProviderAdapter(&state)))
        .build();
    let call = getValidatorsCall { offset: U256::ZERO, limit: U256::from(1000) };
    let result =
        view_call_at_header(&mut db, spec, header, STAKE_HUB_CONTRACT, call.abi_encode().into())?;
    let operators = getValidatorsCall::abi_decode_returns(&result)?.operatorAddrs;
    let contracts = SystemContract::new(spec.clone());
    let (to, input) = contracts.get_node_ids(operators);
    let result = view_call_at_header(&mut db, spec, header, to, input)?;
    let (addresses, nodes) = contracts
        .unpack_data_into_node_ids(&result)
        .ok_or_else(|| eyre::eyre!("invalid StakeHub getNodeIDs response"))?;
    eyre::ensure!(addresses.len() == nodes.len(), "inconsistent StakeHub getNodeIDs response");
    Ok(nodes.into_iter().flatten().collect())
}

/// Re-read canonical state on startup, epoch transitions, reorgs (including pure
/// reverts), and missed notifications. Poll every ten seconds as Go-BSC does
/// so registrations within an epoch also take effect. A failed read never replaces the last good
/// set.
pub(super) async fn follow_canonical_membership<P>(
    provider: P,
    spec: Arc<BscChainSpec>,
    mut notifications: CanonStateNotifications<BscPrimitives>,
) where
    P: BlockReaderIdExt<Header = alloy_consensus::Header> + StateProviderFactory + Clone + 'static,
{
    use tokio::sync::broadcast::error::RecvError;
    loop {
        let provider = provider.clone();
        let spec = spec.clone();
        let refresh = tokio::task::spawn_blocking(move || {
            let head =
                provider.latest_header()?.ok_or_else(|| eyre::eyre!("missing canonical head"))?;
            let ids = canonical_nodeids(&provider, &spec, &head)?;
            eyre::ensure!(
                provider.block_hash(head.number)? == Some(head.hash()),
                "EVN read crossed a reorg"
            );
            super::bsc_protocol::registry::refresh_evn_membership(ids);
            Ok::<_, eyre::Report>(())
        })
        .await;
        let interval = match refresh.map_err(eyre::Report::from).and_then(|result| result) {
            Ok(()) => Duration::from_secs(10),
            Err(error) => {
                tracing::warn!(target: "bsc::evn", %error, "Retrying canonical EVN membership read");
                Duration::from_secs(2)
            }
        };
        let periodic_refresh = tokio::time::sleep(interval);
        tokio::pin!(periodic_refresh);
        loop {
            let event = tokio::select! {
                _ = &mut periodic_refresh => break,
                event = notifications.recv() => event,
            };
            match event {
                Ok(CanonStateNotification::Commit { new }) => {
                    if new.range().any(|n| n.is_multiple_of(MAXWELL_EPOCH_LENGTH)) {
                        break;
                    }
                }
                Ok(CanonStateNotification::Reorg { .. }) | Err(RecvError::Lagged(_)) => break,
                Err(RecvError::Closed) => return,
            }
        }
    }
}

/// Latest advisory pre-execution membership, used only for proactive transaction filtering.
/// Pre-execution may run on a branch that never becomes canonical.
static TX_ONCHAIN_NODEIDS: Lazy<RwLock<HashSet<[u8; 32]>>> =
    Lazy::new(|| RwLock::new(HashSet::new()));

pub fn peer_id_to_node_id(peer: PeerId) -> String {
    alloy_primitives::hex::encode(keccak256(peer.as_slice()))
}

/// Evaluate membership when installing a session or refreshing the canonical set.
pub(super) fn matches_evn_membership(peer: PeerId, members: &HashSet<[u8; 32]>) -> bool {
    let id = keccak256(peer.as_slice()).0;
    members.contains(&id) ||
        super::evn::get_global_evn_config()
            .is_some_and(|cfg| is_whitelisted_node_id(&id, &cfg.whitelist_nodeids))
}

pub(crate) fn update_transaction_nodeids(ids: Vec<[u8; 32]>) {
    replace_snapshot(&TX_ONCHAIN_NODEIDS, &ids);
}

fn replace_snapshot(cache: &RwLock<HashSet<[u8; 32]>>, ids: &[[u8; 32]]) {
    let snapshot = ids.iter().copied().collect();
    if let Ok(mut current) = cache.write() {
        *current = snapshot;
    }
}

/// Proactive transaction filtering can run before BSC session registration.
pub(crate) fn is_evn_for_proactive_transactions(peer: PeerId) -> bool {
    let cfg = super::evn::get_global_evn_config();
    let whitelist = cfg.map_or(&[][..], |cfg| cfg.whitelist_nodeids.as_slice());
    is_member(peer, super::evn::is_evn_enabled(), whitelist, &TX_ONCHAIN_NODEIDS)
}

fn is_member(
    peer: PeerId,
    enabled: bool,
    whitelist: &[String],
    current: &RwLock<HashSet<[u8; 32]>>,
) -> bool {
    if !enabled {
        return false;
    }
    let node_id = keccak256(peer.as_slice()).0;
    if is_whitelisted_node_id(&node_id, whitelist) {
        return true;
    }
    current.read().is_ok_and(|current| current.contains(&node_id))
}

fn is_whitelisted_node_id(node_id: &[u8; 32], whitelist: &[String]) -> bool {
    !whitelist.is_empty() && whitelist.contains(&alloy_primitives::hex::encode(node_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transaction_membership_snapshot_removes_departed_validators() {
        let current = RwLock::new(HashSet::new());
        let old = keccak256(PeerId::repeat_byte(1)).0;
        let new = keccak256(PeerId::repeat_byte(2)).0;
        replace_snapshot(&current, &[old, old]);
        assert_eq!(current.read().unwrap().len(), 1);
        replace_snapshot(&current, &[new]);
        assert!(!current.read().unwrap().contains(&old));
        assert!(current.read().unwrap().contains(&new));
        replace_snapshot(&current, &[]);
        assert!(current.read().unwrap().is_empty());
    }

    #[test]
    fn transaction_whitelist_uses_the_existing_node_id_encoding() {
        let peer = PeerId::repeat_byte(3);
        let node_id = keccak256(peer.as_slice()).0;
        let whitelist = vec![peer_id_to_node_id(peer)];
        assert!(is_whitelisted_node_id(&node_id, &whitelist));
        assert!(!is_whitelisted_node_id(&keccak256(PeerId::repeat_byte(4)).0, &whitelist));
        assert!(!is_whitelisted_node_id(&node_id, &[]));
    }

    #[test]
    fn proactive_membership_checks_config_and_current_snapshot_without_session_marks() {
        let peer = PeerId::repeat_byte(5);
        let ordinary = PeerId::repeat_byte(6);
        let current = RwLock::new(HashSet::new());
        let whitelist = vec![peer_id_to_node_id(peer)];
        assert!(!is_member(peer, false, &whitelist, &current));
        assert!(
            is_member(peer, true, &whitelist, &current),
            "whitelist applies before subprotocol session registration"
        );
        assert!(!is_member(ordinary, true, &whitelist, &current));
        replace_snapshot(&current, &[keccak256(peer.as_slice()).0]);
        assert!(is_member(peer, true, &[], &current));
        assert!(!is_member(peer, false, &[], &current));
        replace_snapshot(&current, &[keccak256(ordinary.as_slice()).0]);
        assert!(
            !is_member(peer, true, &[], &current),
            "departed peer is eligible immediately and after reconnect"
        );
        assert!(is_member(ordinary, true, &[], &current));
        assert!(
            is_member(peer, true, &whitelist, &current),
            "static whitelist remains independent of dynamic membership"
        );
    }
}

#[cfg(test)]
mod network_regression {
    use super::*;
    use crate::node::network::{
        bsc_protocol::{protocol::handler::BscProtocolHandlerV2, registry},
        evn, BscNetworkPrimitives,
    };
    use reth::rpc::api::AdminApiServer;
    use reth_network::{NetworkConfigBuilder, NetworkInfo, NetworkManager, Peers};
    use reth_network_peers::AnyNode;
    use reth_provider::test_utils::MockEthProvider;

    #[test]
    fn rotation_preserves_admin_trust_on_reconnect() {
        // The production EVN configuration and network handle are process-wide OnceLocks.
        // Exercise both handshakes in a separate process without changing other tests' state.
        const CHILD: &str = "RETH_BSC_EVN_ROTATION_TEST";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    concat!(module_path!(), "::rotation_preserves_admin_trust_on_reconnect")
                        .split_once("::")
                        .unwrap()
                        .1,
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            tokio::time::timeout(Duration::from_secs(30), check_reconnect()).await.unwrap();
        });
    }

    async fn check_reconnect() {
        use futures::StreamExt;
        use reth_network_api::events::{NetworkPeersEvents, PeerEvent};
        evn::set_global_evn_config(evn::EvnConfig { enabled: true, ..Default::default() }).unwrap();
        evn::set_evn_synced(true);
        let provider = MockEthProvider::<BscPrimitives>::new();
        let mut handles = Vec::new();
        for _ in 0..2 {
            let config = NetworkConfigBuilder::<BscNetworkPrimitives>::new(
                reth_network::config::rng_secret_key(),
                reth_tasks::Runtime::test(),
            )
            .listener_addr("127.0.0.1:0".parse().unwrap())
            .disable_discv4_discovery()
            .disable_dns_discovery()
            .peer_config(reth_network::PeersConfig::test())
            .add_rlpx_sub_protocol(BscProtocolHandlerV2)
            .build(provider.clone());
            let manager = NetworkManager::new(config).await.unwrap();
            handles.push(manager.handle().clone());
            tokio::spawn(manager);
        }
        let host = &handles[0];
        let remote = &handles[1];
        let a = *remote.peer_id();
        // Keep an independent BSC session registered throughout A's reconnect.
        let b = PeerId::repeat_byte(7);
        let (b_tx, _b_rx) = tokio::sync::mpsc::unbounded_channel();
        registry::register_peer(b, b_tx, 2);
        crate::shared::set_network_handle(host.clone()).unwrap();
        let admin = reth_rpc::AdminApi::new(
            host.clone(),
            reth_chainspec::MAINNET.clone(),
            reth_transaction_pool::test_utils::testing_pool(),
        );
        let mut events = host.peer_events();
        let mut member_ids = vec![keccak256(a).0, keccak256(b).0];
        registry::refresh_evn_membership(member_ids.iter().copied().collect());
        host.connect_peer_kind(a, reth_network_api::PeerKind::Basic, remote.local_addr(), None);
        while !matches!(events.next().await.unwrap(), PeerEvent::SessionEstablished(info) if info.peer_id == a)
        {
        }
        while !registry::priority_block_peers().contains(&a) {
            tokio::task::yield_now().await;
        }
        assert!(host.get_trusted_peers().await.unwrap().is_empty());

        for admin_first in [false, true] {
            if admin_first {
                assert!(admin.add_trusted_peer(AnyNode::PeerId(a)).unwrap());
            }
            registry::refresh_evn_membership(member_ids.iter().copied().collect());
            assert_eq!(registry::live_evn_mark(a), Some(true));
            if !admin_first {
                assert!(admin.add_trusted_peer(AnyNode::PeerId(a)).unwrap());
            }
            member_ids.retain(|id| id != &keccak256(a).0);
            registry::refresh_evn_membership(member_ids.iter().copied().collect());
            assert_eq!(registry::live_evn_mark(a), Some(false));
            assert_eq!(registry::live_evn_mark(b), Some(true));
            assert!(!registry::priority_block_peers().contains(&a));
            assert!(host.get_trusted_peers().await.unwrap().iter().any(|p| p.remote_id == a));

            host.disconnect_peer(a);
            while !matches!(events.next().await.unwrap(), PeerEvent::SessionClosed {peer_id, ..} if peer_id == a)
            {
            }
            while registry::live_evn_mark(a).is_some() {
                tokio::task::yield_now().await;
            }
            remote.connect_peer_kind(
                *host.peer_id(),
                reth_network_api::PeerKind::Basic,
                host.local_addr(),
                None,
            );
            while !matches!(events.next().await.unwrap(), PeerEvent::SessionEstablished(info) if info.peer_id == a)
            {
            }
            while registry::live_evn_mark(a).is_none() {
                tokio::task::yield_now().await;
            }
            assert_eq!(registry::live_evn_mark(a), Some(false));
            assert!(!registry::priority_block_peers().contains(&a));
            assert!(host.get_trusted_peers().await.unwrap().iter().any(|p| p.remote_id == a));
            assert!(admin.remove_trusted_peer(AnyNode::PeerId(a)).unwrap());
            member_ids.push(keccak256(a).0);
        }
    }
}
