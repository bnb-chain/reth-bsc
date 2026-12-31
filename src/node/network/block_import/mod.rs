#![allow(unused)]
pub(crate) mod metrics;
pub(crate) mod pipeline_targets;
pub(crate) mod propagation;
pub(crate) mod publication;
use handle::ImportHandle;
use reth_engine_primitives::EngineTypes;
use reth_eth_wire_types::DisconnectReason;
use reth_network::import::{
    BlockImport, BlockImportEvent, BlockImportOutcome, BlockValidation, NewBlockEvent,
};
use reth_network_api::Peers;
use reth_network_peers::PeerId;
use reth_payload_primitives::{BuiltPayload, PayloadTypes};
use reth_primitives_traits::NodePrimitives;
use service::{BlockMsg, ImportEvent, Outcome};
use std::{
    fmt,
    task::{ready, Context, Poll},
};

use crate::node::network::BscNewBlock;

pub mod config;
pub(crate) mod fork_recover;
pub(crate) mod future_payload;
pub mod handle;
pub(crate) mod head_fetch;
mod header_validation;
pub mod service;

const MAX_NEW_BLOCK_HASHES: usize = 1024;
/// Bound remote ingress and propagation independently of Engine throughput.
/// Each of the block, hashes and propagation queues has 128 message slots. For example,
/// the 129th hashes message is dropped if none have been consumed; a message may contain
/// up to MAX_NEW_BLOCK_HASHES hashes. Remote traffic never borrows local queue capacity.
pub(crate) const IMPORT_QUEUE_CAPACITY: usize = 128;

#[derive(Debug)]
pub struct BscBlockImport {
    handle: ImportHandle,
    publication: Option<publication::Publication>,
}

impl BscBlockImport {
    pub fn new(handle: ImportHandle) -> Self {
        Self { handle, publication: None }
    }

    pub(crate) fn with_publication(mut self, publication: publication::Publication) -> Self {
        self.publication = Some(publication);
        self
    }
}

impl BlockImport<BscNewBlock> for BscBlockImport {
    fn on_new_block(&mut self, peer_id: PeerId, block_event: NewBlockEvent<BscNewBlock>) {
        match block_event {
            NewBlockEvent::Block(block) => {
                // Mirror the network manager's live session TD, even if import is backlogged.
                // This is an unverified peer advertisement, never a fork-choice input.
                use crate::node::network::bsc_protocol::registry;
                use reth_eth_wire::NewBlockPayload;
                if let Some(td) = block.block.td() {
                    registry::note_block_td(peer_id, td);
                }
                let _ = self.handle.send_block(block, peer_id);
            }
            NewBlockEvent::Hashes(hashes) => {
                if hashes.len() > MAX_NEW_BLOCK_HASHES {
                    tracing::warn!(
                        target: "bsc::block_import",
                        peer = %peer_id,
                        count = hashes.len(),
                        "Rejecting oversized block hash announcement"
                    );
                    if let Some(network) = crate::shared::get_network_handle() {
                        network
                            .disconnect_peer_with_reason(peer_id, DisconnectReason::ProtocolBreach);
                    }
                    return;
                }
                let _ = self.handle.send_hashes(hashes, peer_id);
            }
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<ImportEvent> {
        for _ in 0..32 {
            let Some(outcome) = ready!(self.handle.poll_outcome(cx)) else { return Poll::Pending };
            // ValidHeader sends the full packet. Keep the separate ValidBlock hash
            // announcement eligible when a complete packet cannot be broadcast.
            let validation = match &outcome {
                BlockImportEvent::Announcement(validation) => Some(validation),
                BlockImportEvent::Outcome(outcome) => outcome.result.as_ref().ok(),
            };
            if let Some(BlockValidation::ValidHeader { block }) = validation {
                if !block.block.can_broadcast_full() {
                    continue;
                }
            }
            let Some(publication) = &self.publication else { return Poll::Ready(outcome) };
            if let Some(outcome) = publication.filter_event(outcome) {
                return Poll::Ready(outcome);
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{B256, U256};
    use reth_eth_wire::BlockHashNumber;
    use reth_eth_wire_types::broadcast::NewBlockHashes;
    use tokio::sync::mpsc::{channel, error::TryRecvError};

    #[tokio::test]
    async fn bal_broadcast_limit_counts_the_whole_packet_and_preserves_hash_announcements() {
        use crate::node::network::{eth_frame_limit, BscNetworkPrimitives};
        use alloy_primitives::{keccak256, Bytes, U128};
        use alloy_rlp::Encodable;
        use reth_eth_wire::{EthMessage, EthStreamInner, EthVersion, NewBlock, ProtocolMessage};
        use reth_eth_wire_types::message::MAX_MESSAGE_SIZE;
        use reth_network::message::NewBlockMessage;
        use std::sync::Arc;

        let limit = eth_frame_limit(None);
        assert_eq!(
            eth_frame_limit(std::num::NonZeroUsize::new(MAX_MESSAGE_SIZE)),
            MAX_MESSAGE_SIZE
        );
        let decoder =
            EthStreamInner::<BscNetworkPrimitives>::with_max_message_size(EthVersion::Eth68, limit);
        let (blocks, _) = channel(1);
        let (hashes, _) = channel(1);
        let (mut tx, rx) = propagation::channel();
        let mut importer = BscBlockImport::new(ImportHandle::new(blocks, hashes, rx));
        let mut packet =
            BscNewBlock(NewBlock { block: Default::default(), td: U128::from(42) }, None);
        let raw = Bytes::from_static(&[0xc0]);
        let header = &mut packet.0.block.header;
        header.base_fee_per_gas = Some(0);
        header.withdrawals_root = Some(B256::ZERO);
        header.blob_gas_used = Some(0);
        header.excess_blob_gas = Some(0);
        header.parent_beacon_block_root = Some(B256::ZERO);
        header.requests_hash = Some(B256::ZERO);
        header.block_access_list_hash = Some(keccak256(&raw));
        assert!(!packet.can_broadcast_full());
        packet.1 = Some(raw);
        // Pad a synthetic header to isolate the exact NewBlock RLP boundary, including
        // the empty blob-sidecar placeholder. The ETH message code is outside the packet.
        let pad = Bytes::from(vec![0; MAX_MESSAGE_SIZE]);
        packet.0.block.header.extra_data = pad.clone();
        let overhead = packet.length() - MAX_MESSAGE_SIZE;
        for size in [MAX_MESSAGE_SIZE - 1, MAX_MESSAGE_SIZE, MAX_MESSAGE_SIZE + 1] {
            packet.0.block.header.extra_data = pad.slice(..size - overhead);
            let framed = ProtocolMessage::<BscNetworkPrimitives>::from(EthMessage::NewBlock(
                Box::new(packet.clone()),
            ));
            let encoded = alloy_rlp::encode(framed);
            assert_eq!(encoded.len(), size + 1);
            let allowed = size <= MAX_MESSAGE_SIZE;
            let received = decoder.decode_message(encoded.as_slice().into());
            assert_eq!(received.is_ok(), allowed, "packet size {size}");
            assert_eq!(packet.can_broadcast_full(), allowed);
            let message = NewBlockMessage {
                hash: packet.0.block.header.hash_slow(),
                block: Arc::new(packet.clone()),
            };
            futures::future::poll_fn(|cx| tx.poll_local_permit(cx))
                .await
                .unwrap()
                .send(message.clone());
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            if allowed {
                assert!(matches!(
                    importer.poll(&mut cx),
                    Poll::Ready(BlockImportEvent::Announcement(
                        BlockValidation::ValidHeader { .. }
                    ))
                ));
            }
            assert!(matches!(importer.poll(&mut cx), Poll::Ready(BlockImportEvent::Announcement(
                BlockValidation::ValidBlock { block }
            )) if block.hash == message.hash));
        }
    }

    #[test]
    fn full_hash_queue_rejects_without_blocking_and_accepts_after_drain() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let snapshot = recorder.handle();
        ::metrics::with_local_recorder(&recorder, || {
            let (blocks, _) = channel(IMPORT_QUEUE_CAPACITY);
            let (hashes, mut rx) = channel(IMPORT_QUEUE_CAPACITY);
            let (_, events) = propagation::channel();
            let handle = ImportHandle::new(blocks, hashes, events);
            let peer = PeerId::default();
            for _ in 0..IMPORT_QUEUE_CAPACITY {
                handle.send_hashes(NewBlockHashes::default(), peer).unwrap();
            }
            for _ in 0..10 {
                assert!(handle.send_hashes(NewBlockHashes::default(), peer).is_err());
            }
            rx.try_recv().unwrap();
            handle.send_hashes(NewBlockHashes::default(), peer).unwrap();
            assert_eq!(rx.len(), IMPORT_QUEUE_CAPACITY);
            assert!(snapshot
                .render()
                .contains("bsc_block_import_queue_used{queue=\"remote_hashes\"} 128"));
            drop(rx);
            assert!(handle.send_hashes(NewBlockHashes::default(), peer).is_err());
            // Every full rejection counts even when WARNs are throttled. Closure is distinct.
            assert!(snapshot
                .render()
                .contains("bsc_block_import_queue_full_total{queue=\"remote_hashes\"} 10"));
        });
    }

    #[test]
    fn block_hash_announcement_limit() {
        let (to_import, _blocks) = channel(IMPORT_QUEUE_CAPACITY);
        let (to_hashes, mut hashes_rx) = channel(IMPORT_QUEUE_CAPACITY);
        let (_outcomes, import_outcome) = propagation::channel();
        let mut importer =
            BscBlockImport::new(ImportHandle::new(to_import, to_hashes, import_outcome));
        let peer = PeerId::default();

        for count in [0, 1, 1024, 1025, 1] {
            let hashes = NewBlockHashes(
                (0..count)
                    .map(|number| BlockHashNumber {
                        hash: B256::from(U256::from(number).to_be_bytes::<32>()),
                        number,
                    })
                    .collect(),
            );
            importer.on_new_block(peer, NewBlockEvent::Hashes(hashes.clone()));
            if count <= 1024 {
                let (received, sender) = hashes_rx.try_recv().expect("accepted announcement");
                assert_eq!(received, hashes);
                assert_eq!(sender, peer);
            }
            assert!(matches!(hashes_rx.try_recv(), Err(TryRecvError::Empty)));
        }
    }
}
