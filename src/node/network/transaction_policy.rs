//! Outbound-only transaction broadcast controls, including the EVN peer exclusion.

use super::evn_peers::is_evn_for_proactive_transactions;
use alloy_primitives::{keccak256, map::B256Set};
use reth_eth_wire::NetworkPrimitives;
use reth_network::transactions::{
    config::TransactionPropagationKind, PeerMetadata, TransactionPropagationPolicy,
};
use reth_network_api::PeerId;
use std::sync::Arc;

/// Go-BSC txMaxBroadcastSize, measured on the signed transaction.
const MAX_FULL_TRANSACTION_BYTES: usize = 4096;

/// Restricts unsolicited broadcasts while retaining the base policy for request responses.
#[derive(Debug)]
pub(crate) struct BscTransactionPropagationPolicy {
    base: TransactionPropagationKind,
    disable_proactive_tx_broadcast: bool,
    full_tx_peers: Arc<B256Set>,
}

impl BscTransactionPropagationPolicy {
    pub(crate) fn new(
        base: TransactionPropagationKind,
        disable_proactive_tx_broadcast: bool,
    ) -> Self {
        metrics::counter!("network.tx_evn_filtered_peer_attempts_total").increment(0);
        metrics::counter!("network.tx_proactive_broadcast_filtered_peer_attempts_total")
            .increment(0);
        Self { base, disable_proactive_tx_broadcast, full_tx_peers: Default::default() }
    }

    pub(super) fn with_full_tx_peers(mut self, peers: Arc<B256Set>) -> Self {
        self.full_tx_peers = peers;
        self
    }
}

impl<N: NetworkPrimitives> TransactionPropagationPolicy<N> for BscTransactionPropagationPolicy {
    fn can_propagate(&self, peer: &mut PeerMetadata<N>) -> bool {
        self.base.can_propagate(peer)
    }

    fn can_propagate_proactively(&self, peer_id: &PeerId, _peer: &mut PeerMetadata<N>) -> bool {
        if self.disable_proactive_tx_broadcast {
            // One filtered peer/batch eligibility attempt, not a transaction or queued message.
            metrics::counter!("network.tx_proactive_broadcast_filtered_peer_attempts_total")
                .increment(1);
            return false;
        }
        if is_evn_for_proactive_transactions(*peer_id) {
            // One filtered peer/batch eligibility attempt, not a transaction or queued message.
            metrics::counter!("network.tx_evn_filtered_peer_attempts_total").increment(1);
            return false;
        }
        true
    }

    fn additional_full_peer(&self, peer_id: &PeerId) -> bool {
        !self.full_tx_peers.is_empty() &&
            self.full_tx_peers.contains(&keccak256(peer_id.as_slice()))
    }

    fn max_full_transaction_bytes(&self) -> Option<usize> {
        (!self.full_tx_peers.is_empty()).then_some(MAX_FULL_TRANSACTION_BYTES)
    }

    fn on_session_established(&mut self, peer: &mut PeerMetadata<N>) {
        self.base.on_session_established(peer);
    }

    fn on_session_closed(&mut self, peer: &mut PeerMetadata<N>) {
        self.base.on_session_closed(peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::network::BscNetworkPrimitives;
    use alloy_primitives::{B256, U256};
    use reth::args::DefaultNetworkArgs;
    use reth_eth_wire::EthVersion;
    use reth_network_api::{PeerKind, PeerRequestSender};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    #[test]
    fn static_targets_only_match_configured_node_ids() {
        type Policy = dyn TransactionPropagationPolicy<BscNetworkPrimitives>;
        let peer = PeerId::repeat_byte(1);
        let mut policy =
            BscTransactionPropagationPolicy::new(TransactionPropagationKind::All, false);
        assert_eq!((&policy as &Policy).max_full_transaction_bytes(), None);
        assert!(!(&policy as &Policy).additional_full_peer(&peer));
        let id = keccak256(peer.as_slice());
        policy = policy.with_full_tx_peers(Arc::new([id, id].into_iter().collect()));
        assert_eq!(policy.full_tx_peers.len(), 1);
        assert_eq!((&policy as &Policy).max_full_transaction_bytes(), Some(4096));
        assert!((&policy as &Policy).additional_full_peer(&peer));
        assert!(!(&policy as &Policy).additional_full_peer(&PeerId::repeat_byte(2)));
    }

    #[test]
    fn base_policy_preserves_explicit_request_permissions() {
        let peer_id = PeerId::repeat_byte(9);
        for (kind, policy, expected) in [
            (PeerKind::Basic, TransactionPropagationKind::All, true),
            (PeerKind::Basic, TransactionPropagationKind::None, false),
            (PeerKind::Basic, TransactionPropagationKind::Trusted, false),
            (PeerKind::Trusted, TransactionPropagationKind::Trusted, true),
        ] {
            let (tx, _rx) = mpsc::channel(1);
            let mut peer = PeerMetadata::<BscNetworkPrimitives>::new(
                PeerRequestSender::new(peer_id, tx),
                EthVersion::Eth68,
                Arc::from(""),
                16,
                kind,
            );
            for disabled in [false, true] {
                let mut policy = BscTransactionPropagationPolicy::new(policy, disabled);
                policy.on_session_established(&mut peer);
                assert_eq!(policy.can_propagate(&mut peer), expected);
                policy.on_session_closed(&mut peer);
            }
        }
    }

    #[test]
    fn bsc_history_prevents_source_echo_after_receive_to_pending_delay() {
        // Replay the real per-peer cache operations used by TransactionsManager: receive
        // records each hash, then pending propagation inserts each hash to test peer knowledge.
        // This counts propagation candidates, not bytes admitted to the transport.
        let old_history = DefaultNetworkArgs::default().max_seen_tx_history;
        let bsc_history = crate::node::network::bsc_network_args().max_seen_tx_history;
        assert_eq!(old_history, 320);
        assert_eq!(bsc_history, 32768);

        for (history, batch, expected_echoes) in [
            (old_history, 320, 0),
            // The upstream LRU reserves one extra entry internally.
            (old_history, 321, 0),
            (old_history, 322, 322),
            (old_history, 1024, 1024),
            (bsc_history, 322, 0),
            (bsc_history, 1024, 0),
        ] {
            let peer_id = PeerId::repeat_byte(9);
            let (tx, _rx) = mpsc::channel(1);
            let mut peer = PeerMetadata::<BscNetworkPrimitives>::new(
                PeerRequestSender::new(peer_id, tx),
                EthVersion::Eth68,
                Arc::from(""),
                history,
                PeerKind::Basic,
            );
            let hashes: Vec<_> = (0..batch).map(|index| B256::from(U256::from(index))).collect();
            peer.seen_transactions_mut().extend(hashes.iter().copied());
            let echoes =
                hashes.iter().filter(|hash| peer.seen_transactions_mut().insert(**hash)).count();
            assert_eq!(echoes, expected_echoes, "history={history}, batch={batch}");
        }
    }

    #[test]
    fn outbound_switch_filters_ordinary_peers_without_changing_request_policy() {
        let peer_id = PeerId::repeat_byte(9);
        let (tx, _rx) = mpsc::channel(1);
        let mut peer = PeerMetadata::<BscNetworkPrimitives>::new(
            PeerRequestSender::new(peer_id, tx),
            EthVersion::Eth68,
            Arc::from(""),
            16,
            PeerKind::Basic,
        );
        for disabled in [false, true] {
            let policy =
                BscTransactionPropagationPolicy::new(TransactionPropagationKind::All, disabled);
            assert_eq!(policy.can_propagate_proactively(&peer_id, &mut peer), !disabled);
            assert!(policy.can_propagate(&mut peer));
        }
    }
}
