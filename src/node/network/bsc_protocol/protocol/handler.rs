use bytes::BytesMut;
use reth_eth_wire::{
    capability::SharedCapabilities, multiplex::ProtocolConnection, protocol::Protocol,
};
use reth_network::protocol::{ConnectionHandler, OnNotSupported, ProtocolHandler};
use reth_network_api::{Direction, PeerId};
use std::net::SocketAddr;
use tokio::sync::mpsc;

use super::proto::BscProtoMessage;
use crate::node::network::bsc_protocol::{registry, stream::BscProtocolConnection};
use reth_network::Peers;

#[derive(Clone, Debug, Default)]
pub struct BscProtocolHandlerV2;

#[derive(Clone, Debug)]
pub struct BscConnectionHandlerV2;

impl ProtocolHandler for BscProtocolHandlerV2 {
    type ConnectionHandler = BscConnectionHandlerV2;

    fn on_incoming(&self, _socket_addr: SocketAddr) -> Option<Self::ConnectionHandler> {
        Some(BscConnectionHandlerV2)
    }

    fn on_outgoing(
        &self,
        _socket_addr: SocketAddr,
        _peer_id: PeerId,
    ) -> Option<Self::ConnectionHandler> {
        Some(BscConnectionHandlerV2)
    }
}

impl ConnectionHandler for BscConnectionHandlerV2 {
    type Connection = BscProtocolConnection;

    fn protocol(&self) -> Protocol {
        BscProtoMessage::protocol_for(2)
    }

    fn handshake_frame(&self) -> Option<BytesMut> {
        Some(BscProtocolConnection::capability_frame(2))
    }

    fn on_unsupported_by_peer(
        self,
        _supported: &SharedCapabilities,
        direction: reth_network_api::Direction,
        peer_id: PeerId,
    ) -> OnNotSupported {
        tracing::debug!(target: "bsc_protocol", "Unsupported bsc v2 by peer, direction: {}, peer_id: {}", direction, peer_id);
        OnNotSupported::KeepAlive
    }

    fn into_connection(
        self,
        direction: Direction,
        peer_id: PeerId,
        conn: ProtocolConnection,
    ) -> Self::Connection {
        tracing::debug!(target: "bsc_protocol", "Into connection, direction: {}, peer_id: {}", direction, peer_id);
        let (tx, rx) = mpsc::unbounded_channel();
        // Save sender so other components can broadcast BSC messages
        // Note: PeerId is not exposed directly here, so we rely on the local peer id for keying
        // when available. However, reth passes `_peer_id` which we can use.
        // Even if the connection drops, failed sends will lazily clean up entries.
        registry::register_peer(peer_id, tx, 2);
        // EVN: mark this peer if present in whitelist and mark as trusted at runtime
        crate::node::network::evn_peers::mark_evn_if_whitelisted(peer_id);
        if crate::node::network::evn_peers::is_evn_peer(peer_id) {
            if let Some(net) = crate::shared::get_network_handle() {
                net.add_trusted_peer_id(peer_id);
            }
        }
        // Ensure EVN refresh listener is running to handle post-sync EVN updates
        // for existing peers.
        crate::node::network::bsc_protocol::registry::spawn_evn_refresh_listener();
        BscProtocolConnection::new(conn, rx, 2, Some(peer_id))
    }
}

#[derive(Clone, Debug, Default)]
pub struct BscProtocolHandlerV1;

#[derive(Clone, Debug)]
pub struct BscConnectionHandlerV1;

impl ProtocolHandler for BscProtocolHandlerV1 {
    type ConnectionHandler = BscConnectionHandlerV1;

    fn on_incoming(&self, _socket_addr: SocketAddr) -> Option<Self::ConnectionHandler> {
        Some(BscConnectionHandlerV1)
    }

    fn on_outgoing(
        &self,
        _socket_addr: SocketAddr,
        _peer_id: PeerId,
    ) -> Option<Self::ConnectionHandler> {
        Some(BscConnectionHandlerV1)
    }
}

impl ConnectionHandler for BscConnectionHandlerV1 {
    type Connection = BscProtocolConnection;

    fn protocol(&self) -> Protocol {
        BscProtoMessage::protocol_for(1)
    }

    fn handshake_frame(&self) -> Option<BytesMut> {
        Some(BscProtocolConnection::capability_frame(1))
    }

    fn on_unsupported_by_peer(
        self,
        _supported: &SharedCapabilities,
        direction: reth_network_api::Direction,
        peer_id: PeerId,
    ) -> OnNotSupported {
        tracing::debug!(target: "bsc_protocol", "Unsupported bsc v1 by peer, direction: {}, peer_id: {}", direction, peer_id);
        OnNotSupported::KeepAlive
    }

    fn into_connection(
        self,
        _direction: Direction,
        peer_id: PeerId,
        conn: ProtocolConnection,
    ) -> Self::Connection {
        let (tx, rx) = mpsc::unbounded_channel();
        registry::register_peer(peer_id, tx, 1);
        crate::node::network::evn_peers::mark_evn_if_whitelisted(peer_id);
        if crate::node::network::evn_peers::is_evn_peer(peer_id) {
            if let Some(net) = crate::shared::get_network_handle() {
                net.add_trusted_peer_id(peer_id);
            }
        }
        crate::node::network::bsc_protocol::registry::spawn_evn_refresh_listener();
        BscProtocolConnection::new(conn, rx, 1, Some(peer_id))
    }
}
