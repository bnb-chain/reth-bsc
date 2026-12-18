//! Encrypted loopback peer that waits for BSC Capability before sending ETH Status.

use super::*;
use crate::node::{
    network::{
        bsc_protocol::protocol::{
            handler::{BscProtocolHandlerV1, BscProtocolHandlerV2},
            proto::BscProtoMessage,
        },
        handshake::BscHandshake,
        BscNetworkPrimitives,
    },
    primitives::BscPrimitives,
};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use reth_ecies::stream::ECIESStream;
use reth_eth_wire::{EthVersion, HelloMessageWithProtocols, UnauthedP2PStream};
use reth_network::{config::rng_secret_key, NetworkConfigBuilder, NetworkManager, PeersConfig};
use reth_network_peers::pk2id;
use reth_provider::test_utils::MockEthProvider;
use reth_tasks::Runtime;
use secp256k1::SECP256K1;
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
async fn gateway_waits_for_bsc_capability_before_eth_status() {
    for version in [2, 1] {
        for dialer in [false, true] {
            timeout(Duration::from_secs(10), exchange(version, dialer))
                .await
                .expect("loopback handshake stalled");
        }
    }
}

async fn exchange(version: u8, dialer: bool) {
    let builder =
        NetworkConfigBuilder::<BscNetworkPrimitives>::new(rng_secret_key(), Runtime::test())
            .disable_discovery()
            .disable_nat()
            .listener_addr("127.0.0.1:0".parse().unwrap())
            .peer_config(PeersConfig::test())
            .with_pow()
            .eth_rlpx_handshake(Arc::new(BscHandshake))
            .add_rlpx_sub_protocol(BscProtocolHandlerV2)
            .add_rlpx_sub_protocol(BscProtocolHandlerV1);
    let hello = HelloMessageWithProtocols::builder(builder.get_peer_id())
        .protocols([EthVersion::Eth68.into()])
        .build();
    let config = builder.hello_message(hello).build(MockEthProvider::<BscPrimitives>::new());
    let node = NetworkManager::new(config).await.unwrap();
    let id = *node.peer_id();
    let addr = node.local_addr();
    let handle = node.handle().clone();
    let task = tokio::spawn(node);

    let key = rng_secret_key();
    let peer = pk2id(&key.public_key(SECP256K1));
    let transport = if dialer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        handle.add_peer(peer, listener.local_addr().unwrap());
        let (socket, _) = listener.accept().await.unwrap();
        ECIESStream::incoming(socket, key).await.unwrap()
    } else {
        ECIESStream::connect(TcpStream::connect(addr).await.unwrap(), key, id).await.unwrap()
    };
    let hello = HelloMessageWithProtocols::builder(peer)
        .protocols([EthVersion::Eth68.into()])
        .protocols((1..=u64::from(version)).map(BscProtoMessage::protocol_for))
        .build();
    let (mut wire, _) = UnauthedP2PStream::new(transport).handshake(hello).await.unwrap();
    let caps = wire.shared_capabilities();
    let bsc = caps
        .find(&BscProtoMessage::capability_for(version.into()))
        .unwrap()
        .relative_message_id_offset();
    let eth = caps.eth().unwrap().relative_message_id_offset();
    let capability = Bytes::from(vec![bsc, 0xc2, version, 0x00]);
    wire.send(capability.clone()).await.unwrap();

    // The two protocols share one socket. Buffer our peer's ETH Status as a gateway would.
    let mut status = None;
    let mut received_capability = false;
    timeout(Duration::from_secs(5), async {
        while status.is_none() || !received_capability {
            let frame = wire.next().await.unwrap().unwrap();
            if frame[0] == eth {
                assert!(status.replace(frame.freeze()).is_none());
            } else {
                assert_eq!(frame.as_ref(), capability.as_ref());
                assert!(!received_capability);
                received_capability = true;
            }
        }
    }).await.unwrap_or_else(|_| panic!(
        "5s timeout before replying to Status: bsc/{version}, dialer={dialer}, status={}, capability={received_capability}",
        status.is_some()
    ));
    assert!(!REGISTRY.read().unwrap().peers.contains_key(&peer));
    wire.send(status.unwrap()).await.unwrap();
    let upgrade = wire.next().await.unwrap().unwrap();
    assert_eq!(upgrade[0], eth + 0x0b);
    assert!(!REGISTRY.read().unwrap().peers.contains_key(&peer));
    wire.send(upgrade.freeze()).await.unwrap();

    // A marker on the same BSC stream catches a second Capability without relying on a sleep.
    let tx = loop {
        if let Some(entry) = REGISTRY.read().unwrap().peers.get(&peer) {
            assert_eq!(entry.version, version);
            break entry.tx.clone();
        }
        tokio::task::yield_now().await;
    };
    tx.send(BscCommand::Votes(Arc::new(Vec::new()))).unwrap();
    loop {
        let frame = wire.next().await.unwrap().unwrap();
        assert_ne!(frame[0], bsc, "duplicate BSC Capability after authentication");
        if frame.as_ref() == [bsc + 1, 0xc1, 0xc0] {
            break;
        }
    }
    REGISTRY.write().unwrap().peers.remove(&peer);
    task.abort();
}
