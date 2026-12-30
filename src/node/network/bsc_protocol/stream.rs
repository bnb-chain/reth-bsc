use alloy_primitives::bytes::BytesMut;
use alloy_rlp::{Decodable, Encodable};
use bytes::Bytes;
use futures::{Future, Stream, StreamExt};
use reth_eth_wire::multiplex::ProtocolConnection;
use reth_network_api::PeerId;
use std::{
    collections::HashMap,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
};
use tokio::{
    sync::{mpsc::UnboundedReceiver, oneshot},
    time::Duration,
};
use tokio_stream::wrappers::UnboundedReceiverStream;

/// TTL for pending range requests before being pruned
const PENDING_REQ_TTL: Duration = Duration::from_secs(15);
/// Minimum interval between pending-request pruning passes
const PRUNE_INTERVAL: Duration = Duration::from_secs(5);

/// Inbound votes a single peer may send us per second, mirroring go-bsc's
/// `receiveRateLimitPerSecond` (`eth/protocols/bsc/peer.go`). 21 validators each
/// produce one vote per block interval, so ~47/s is the natural ceiling; go-bsc
/// sets 68 to leave headroom.
const VOTE_RECEIVE_RATE_LIMIT_PER_SECOND: u32 = 68;
/// Length of one vote-accounting period (go-bsc's `secondsPerPeriod`).
const VOTE_RATE_LIMIT_PERIOD: Duration = Duration::from_secs(30);
/// Total inbound votes a peer may send us within one period.
const VOTE_RATE_LIMIT_PER_PERIOD: u32 =
    VOTE_RECEIVE_RATE_LIMIT_PER_SECOND * VOTE_RATE_LIMIT_PERIOD.as_secs() as u32;

/// Per-peer inbound vote budget over a tumbling window.
///
/// Ports go-bsc's `Peer.IsOverLimitAfterReceivingVotes`, including its two
/// quirks: the window is tumbling rather than sliding, and the packet that rolls
/// the window is not charged against the new period.
#[derive(Debug)]
struct VoteRateLimiter {
    period_begin: std::time::Instant,
    period_counter: u32,
}

impl VoteRateLimiter {
    fn new() -> Self {
        Self { period_begin: std::time::Instant::now(), period_counter: 0 }
    }

    /// A packet that rolls the window is uncharged, but still subject to the
    /// same batch ceiling as our own sync packets.
    fn packet_limit(&self) -> usize {
        if self.period_begin.elapsed() >= VOTE_RATE_LIMIT_PERIOD {
            MAX_SYNC_VOTES
        } else {
            VOTE_RATE_LIMIT_PER_PERIOD.saturating_sub(self.period_counter) as usize
        }
    }

    /// Charges `n` received votes against this peer's budget and reports whether
    /// the peer has exceeded it.
    ///
    /// Count votes sent, including discarded entries. Once a packet exceeds
    /// the remaining budget, counting one past the limit suffices to reject it.
    fn is_over_limit_after_receiving(&mut self, n: u32) -> bool {
        if self.period_begin.elapsed() >= VOTE_RATE_LIMIT_PERIOD {
            self.period_begin = std::time::Instant::now();
            self.period_counter = 0;
            return false;
        }
        self.period_counter = self.period_counter.saturating_add(n);
        self.period_counter > VOTE_RATE_LIMIT_PER_PERIOD
    }

    /// Backdates the period so the next charge rolls the window.
    #[cfg(test)]
    fn force_period_expiry(&mut self) {
        self.period_begin = std::time::Instant::now()
            .checked_sub(VOTE_RATE_LIMIT_PERIOD)
            .expect("machine uptime exceeds one accounting period");
    }
}

use super::{protocol::proto::BscProtoMessageId, registry::MAX_SYNC_VOTES};
use crate::node::network::{
    blocks_by_range::{
        serve_range, BlocksByRangePacket, GetBlocksByRangePacket, MAX_REQUEST_RANGE_BLOCKS_COUNT,
    },
    votes::{handle_votes_broadcast, BscCapPacket, VotesPacket},
};

const RANGE_BUDGET: usize = 240 << 20;
const RANGE_WINDOW: Duration = Duration::from_secs(30);
static RANGE_WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// One outstanding read per connection. Never queue work on a saturated node.
#[derive(Debug, Default)]
struct RangeService {
    window: Option<std::time::Instant>,
    used: usize,
    job: Option<tokio::task::JoinHandle<(BytesMut, usize)>>,
}

impl RangeService {
    fn start(&mut self, req: GetBlocksByRangePacket) {
        if self.job.is_some() {
            metrics::counter!("bsc.network.range.limited_total", "reason" => "peer_busy")
                .increment(1);
            return;
        }
        let now = std::time::Instant::now();
        if now.duration_since(*self.window.get_or_insert(now)) >= RANGE_WINDOW {
            self.used = 0;
            self.window = Some(now);
        }
        let remaining = RANGE_BUDGET.saturating_sub(self.used);
        if remaining == 0 {
            metrics::counter!("bsc.network.range.limited_total", "reason" => "budget").increment(1);
            return;
        }
        let Ok(permit) = RANGE_WORKERS.try_acquire() else {
            metrics::counter!("bsc.network.range.limited_total", "reason" => "workers")
                .increment(1);
            return;
        };
        self.job = Some(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let (packet, charged) = serve_range(&req, remaining);
            let mut frame = BytesMut::new();
            packet.encode(&mut frame);
            metrics::histogram!("bsc.network.range.serve_seconds").record(now.elapsed());
            (frame, charged)
        }));
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<BytesMut> {
        let Some(job) = self.job.as_mut() else { return Poll::Pending };
        let result = ready!(Pin::new(job).poll(cx));
        self.job = None;
        match result {
            Ok((frame, charged)) => {
                self.used = self.used.saturating_add(charged);
                metrics::counter!("bsc.network.range.charged_bytes").increment(charged as u64);
                Poll::Ready(frame)
            }
            Err(error) => {
                tracing::warn!(target: "bsc_protocol", %error, "Range worker failed");
                Poll::Pending
            }
        }
    }
}

/// Commands that can be sent to the BSC connection.
#[allow(dead_code)]
#[derive(Debug)]
pub enum BscCommand {
    Capability {
        protocol_version: u64,
        extra: Bytes,
    },
    Votes(Arc<Vec<crate::consensus::parlia::vote::VoteEnvelope>>),
    Relay(
        Arc<Vec<crate::consensus::parlia::vote::VoteEnvelope>>,
        tokio::sync::OwnedSemaphorePermit,
    ),
    GetBlocksByRange(
        crate::node::network::blocks_by_range::GetBlocksByRangePacket,
        oneshot::Sender<Result<crate::node::network::blocks_by_range::BlocksByRangePacket, String>>,
    ),
    BlocksByRange(BlocksByRangePacket),
}

/// In-flight `GetBlocksByRange` requests, keyed by request id, each with the
/// waiter to resolve and the instant it was issued (for TTL pruning).
type PendingRangeReqs =
    HashMap<u64, (oneshot::Sender<Result<BlocksByRangePacket, String>>, std::time::Instant)>;

/// Stream that handles incoming BSC protocol messages and returns outgoing messages to send.
pub struct BscProtocolConnection {
    conn: ProtocolConnection,
    commands: UnboundedReceiverStream<BscCommand>,
    is_dialer: bool,
    initial_capability: Option<BscCommand>,
    /// Pending in-flight GetBlocksByRange requests mapped by request_id
    pending_range_reqs: PendingRangeReqs,
    /// Protocol version negotiated for this connection (1 or 2)
    proto_version: u64,
    /// PeerId for this connection, if known
    _peer_id: Option<PeerId>,
    /// Last time we pruned pending requests
    last_prune: std::time::Instant,
    /// Inbound vote budget for this peer
    vote_rate_limiter: VoteRateLimiter,
    ranges: RangeService,
}

impl BscProtocolConnection {
    pub fn new(
        conn: ProtocolConnection,
        commands: UnboundedReceiver<BscCommand>,
        is_dialer: bool,
        proto_version: u64,
        peer_id: Option<PeerId>,
    ) -> Self {
        // We still send the capability packet as our first frame: nodes older than
        // bsc#3483 block on reading it before they will talk to us. Peers on
        // bsc#3737 and later no longer send one, and drop ours in their no-op
        // `handleBscCap`, so sending it stays safe across every peer generation.
        // BSC sends []byte{00} which in RLP is encoded as a single byte 0x00
        let initial_capability = Some(BscCommand::Capability {
            protocol_version: proto_version,
            extra: Bytes::from_static(&[0x00u8]), // Raw RLP: single 0x00 byte represents []byte{00}
        });

        Self {
            conn,
            commands: UnboundedReceiverStream::new(commands),
            is_dialer,
            initial_capability,
            pending_range_reqs: HashMap::new(),
            proto_version,
            _peer_id: peer_id,
            last_prune: std::time::Instant::now(),
            vote_rate_limiter: VoteRateLimiter::new(),
            ranges: RangeService::default(),
        }
    }

    fn prune_pending_requests(&mut self) {
        // Rate-limit pruning
        let now = std::time::Instant::now();
        if now.duration_since(self.last_prune) < PRUNE_INTERVAL {
            return;
        }
        self.last_prune = now;
        let mut to_remove: Vec<u64> = Vec::new();
        for (req_id, (tx, ts)) in self.pending_range_reqs.iter() {
            if tx.is_closed() || now.duration_since(*ts) > PENDING_REQ_TTL {
                to_remove.push(*req_id);
            }
        }
        for id in to_remove {
            self.pending_range_reqs.remove(&id);
            tracing::debug!(target: "bsc_protocol", req_id = id, "Pruned stale pending range request");
        }
    }

    fn encode_command(cmd: BscCommand) -> BytesMut {
        match cmd {
            BscCommand::Capability { protocol_version, extra } => {
                let mut buf = BytesMut::new();
                let cap_packet = BscCapPacket { protocol_version, extra };
                cap_packet.encode(&mut buf);

                tracing::trace!(
                    target: "bsc_protocol",
                    version = protocol_version,
                    extra_len = cap_packet.extra.len(),
                    encoded_len = buf.len(),
                    all_bytes = format!("{:02x?}", &buf[..]),
                    "Encoded BSC capability packet"
                );

                buf
            }
            BscCommand::Votes(votes) | BscCommand::Relay(votes, _) => {
                let mut buf = BytesMut::new();
                let vote_count = votes.len();
                VotesPacket(votes.as_ref().clone()).encode(&mut buf);

                tracing::trace!(
                    target: "bsc_protocol",
                    vote_count = vote_count,
                    encoded_len = buf.len(),
                    first_bytes = format!("{:02x?}", &buf[..buf.len().min(8)]),
                    "Encoded BSC votes packet"
                );

                buf
            }
            BscCommand::GetBlocksByRange(req, _tx) => {
                let mut buf = BytesMut::new();
                req.encode(&mut buf);
                tracing::debug!(
                    target: "bsc_protocol",
                    req_id = req.request_id,
                    start_block_height = req.start_block_height,
                    start_block_hash = ?req.start_block_hash,
                    count = req.count,
                    "Encoded GetBlocksByRange packet"
                );
                buf
            }
            BscCommand::BlocksByRange(packet) => {
                let mut buf = BytesMut::new();
                packet.encode(&mut buf);
                tracing::debug!(
                    target: "bsc_protocol",
                    req_id = packet.request_id,
                    blocks = packet.blocks.len(),
                    first_block = packet.blocks.first().map(|b| b.header.number),
                    last_block = packet.blocks.last().map(|b| b.header.number),
                    sidecar_count = packet.blocks.iter()
                        .map(|b| b.body.sidecars.as_ref().map_or(0, Vec::len)).sum::<usize>(),
                    encoded_len = buf.len(),
                    "Encoded BlocksByRange packet"
                );
                buf
            }
        }
    }

    /// Poll for outgoing commands and encode them
    fn poll_outgoing_commands(&mut self, cx: &mut Context<'_>) -> Option<BytesMut> {
        tracing::trace!(target: "bsc_protocol", "Checking for outgoing commands");
        // Opportunistically prune stale pending requests
        self.prune_pending_requests();
        if let Poll::Ready(Some(cmd)) = self.commands.poll_next_unpin(cx) {
            tracing::trace!(target: "bsc_protocol", cmd = ?cmd, "Processing outgoing command");
            let encoded = match cmd {
                BscCommand::GetBlocksByRange(req, resp_tx) => {
                    // track pending request, then encode
                    let req_id = req.request_id;
                    // Overwrite existing pending if any
                    self.pending_range_reqs.insert(req_id, (resp_tx, std::time::Instant::now()));
                    let mut buf = BytesMut::new();
                    req.encode(&mut buf);
                    buf
                }
                other => Self::encode_command(other),
            };
            tracing::trace!(target: "bsc_protocol", len = encoded.len(), "Sending encoded command");
            Some(encoded)
        } else {
            tracing::trace!(target: "bsc_protocol", "No outgoing commands ready");
            None
        }
    }

    /// Poll for incoming frames from the peer
    fn poll_incoming_frame(&mut self, cx: &mut Context<'_>) -> Poll<Option<Option<BytesMut>>> {
        tracing::trace!(target: "bsc_protocol", "Polling for incoming frames");
        let Some(raw) = ready!(self.conn.poll_next_unpin(cx)) else {
            tracing::debug!(target: "bsc_protocol", "Connection closed by peer");
            return Poll::Ready(None);
        };

        if raw.is_empty() {
            tracing::trace!(target: "bsc_protocol", "Received empty frame");
            return Poll::Ready(Some(None));
        }

        // Opportunistically prune stale pending requests
        self.prune_pending_requests();
        tracing::trace!(target: "bsc_protocol", len = raw.len(), "Received frame");
        Poll::Ready(Some(Some(raw)))
    }

    /// Handle an inbound protocol message.
    ///
    /// Thin wrapper over [`Self::dispatch`] so the dispatch path can be
    /// exercised without a [`ProtocolConnection`], which has no public
    /// constructor.
    fn handle_protocol_message(&mut self, frame: &BytesMut) -> Option<BytesMut> {
        Self::dispatch(
            frame,
            &mut self.pending_range_reqs,
            self._peer_id,
            self.proto_version,
            &mut self.vote_rate_limiter,
            &mut self.ranges,
        )
    }

    /// Route one inbound frame by message id, returning a frame to send back if
    /// the message requires a reply.
    ///
    /// There is deliberately no handshake gate here. The `bsc` subprotocol used
    /// to require `Capability` (0x00) as the first inbound frame, but bsc#3483
    /// removed the blocking read and bsc#3737 stops sending the packet
    /// altogether, so a peer's first frame is normally `Votes`. Rejecting that
    /// tore down the whole RLPx session — a satellite stream ending drops the
    /// `eth` primary with it — so 0x00 is now ignored exactly like geth's
    /// no-op `handleBscCap`.
    fn dispatch(
        frame: &BytesMut,
        pending_range_reqs: &mut PendingRangeReqs,
        peer_id: Option<PeerId>,
        proto_version: u64,
        vote_rate_limiter: &mut VoteRateLimiter,
        ranges: &mut RangeService,
    ) -> Option<BytesMut> {
        let slice = frame.as_ref();
        let msg_id = slice[0];

        tracing::trace!(target: "bsc_protocol", msg_id = format_args!("{msg_id:#04x}"), "Processing message");
        match msg_id {
            x if x == BscProtoMessageId::Capability as u8 => {
                // Legacy handshake packet. Peers older than bsc#3737 still send
                // it; the version it carries was only ever a restatement of the
                // devp2p-negotiated version we already hold, so drop it.
                tracing::trace!(target: "bsc_protocol", peer = ?peer_id, "Ignoring legacy BSC capability message");
                None
            }
            x if x == BscProtoMessageId::Votes as u8 => {
                tracing::trace!(target: "bsc_protocol", "Processing votes message");
                let limit = vote_rate_limiter.packet_limit();
                let result = VotesPacket::inspect(slice, limit).and_then(|(count, first)| {
                    let charged = u32::try_from(count).unwrap_or(u32::MAX);
                    if vote_rate_limiter.is_over_limit_after_receiving(charged) || count > limit {
                        tracing::debug!(
                            target: "bsc_protocol",
                            peer = ?peer_id,
                            count,
                            period_total = vote_rate_limiter.period_counter,
                            "peer exceeded its inbound vote budget, dropping packet",
                        );
                        return Ok(());
                    }
                    if let Some(encoded) = first {
                        handle_votes_broadcast(alloy_rlp::decode_exact(encoded)?, peer_id);
                    }
                    tracing::trace!(target: "bsc_protocol", count, "Processed votes packet");
                    Ok(())
                });
                if let Err(e) = result {
                    tracing::debug!(target: "bsc_protocol", error = %e, "Failed to decode VotesPacket");
                }
                None
            }
            x if x == BscProtoMessageId::GetBlocksByRange as u8 => {
                match GetBlocksByRangePacket::decode(&mut &slice[..]) {
                    Ok(req) => {
                        if req.count == 0 || req.count > MAX_REQUEST_RANGE_BLOCKS_COUNT {
                            tracing::warn!(
                                target: "bsc_protocol",
                                count = req.count,
                                "Invalid GetBlocksByRange count; ignoring"
                            );
                            return None;
                        }

                        if proto_version >= 2 {
                            ranges.start(req);
                        }
                        None
                    }
                    Err(e) => {
                        tracing::warn!(target: "bsc_protocol", error = %e, "Failed to decode GetBlocksByRangePacket");
                        None
                    }
                }
            }
            x if x == BscProtoMessageId::BlocksByRange as u8 => {
                match crate::node::network::blocks_by_range::decode_blocks_by_range(&mut &slice[..])
                {
                    Ok(res) => {
                        tracing::debug!(
                            target: "bsc_protocol",
                            peer = ?peer_id,
                            req_id = res.request_id,
                            blocks = res.blocks.len(),
                            first_block = res.blocks.first().map(|b| b.header.number),
                            last_block = res.blocks.last().map(|b| b.header.number),
                            sidecar_count = res.blocks.iter()
                                .map(|b| b.body.sidecars.as_ref().map_or(0, Vec::len)).sum::<usize>(),
                            "Received BlocksByRange"
                        );
                        if let Some((waiter, _)) = pending_range_reqs.remove(&res.request_id) {
                            let _ = waiter.send(Ok(res));
                        } else {
                            tracing::trace!(target: "bsc_protocol", "No waiter for request_id; dropping BlocksByRange");
                        }
                        None
                    }
                    Err(err) => {
                        // The decode error carries the request id when it was
                        // readable, so the pending waiter fails now instead of
                        // burning the full fetch timeout; the extra fields make
                        // the sender diagnosable in the field (issue #374).
                        tracing::warn!(
                            target: "bsc_protocol",
                            error = %err.error,
                            peer = ?peer_id,
                            proto_version,
                            frame_len = slice.len(),
                            request_id = ?err.request_id,
                            "Failed to decode BlocksByRangePacket"
                        );
                        if let Some(req_id) = err.request_id {
                            if let Some((waiter, _)) = pending_range_reqs.remove(&req_id) {
                                let _ = waiter.send(Err(format!(
                                    "failed to decode BlocksByRangePacket: {}",
                                    err.error
                                )));
                            }
                        }
                        None
                    }
                }
            }
            _ => {
                tracing::debug!(target: "bsc_protocol", msg_id = format_args!("{:#04x}", msg_id), "Unknown BSC message id");
                None
            }
        }
    }
}

impl Stream for BscProtocolConnection {
    type Item = BytesMut;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        // Send initial capability (both dialer and responder)
        if let Some(initial_cmd) = this.initial_capability.take() {
            tracing::trace!(
                target: "bsc_protocol",
                is_dialer = this.is_dialer,
                "Sending initial BSC capability packet"
            );
            return Poll::Ready(Some(Self::encode_command(initial_cmd)));
        }

        loop {
            // Check for outgoing commands first
            if let Some(encoded_command) = this.poll_outgoing_commands(cx) {
                return Poll::Ready(Some(encoded_command));
            }

            if let Poll::Ready(response) = this.ranges.poll(cx) {
                return Poll::Ready(Some(response));
            }

            // Get next incoming frame
            let raw_frame = match this.poll_incoming_frame(cx) {
                Poll::Ready(Some(Some(frame))) => frame,
                Poll::Ready(Some(None)) => continue, // Empty frame, try again
                Poll::Ready(None) => return Poll::Ready(None), // Connection closed
                Poll::Pending => return Poll::Pending,
            };

            if let Some(response) = this.handle_protocol_message(&raw_frame) {
                return Poll::Ready(Some(response));
            }
            // No reply needed; loop back for more commands/incoming frames.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consensus::parlia::{
        bls_signer::random_test_signer,
        vote::{VoteData, VoteEnvelope},
        votes,
    };
    use alloy_primitives::B256;

    /// `ProtocolConnection` has no public constructor, so these tests drive
    /// [`BscProtocolConnection::dispatch`] directly. That is the function the
    /// deleted handshake gate used to sit in front of.
    fn dispatch(frame: &BytesMut) -> Option<BytesMut> {
        dispatch_with_limiter(frame, &mut VoteRateLimiter::new())
    }

    fn dispatch_with_limiter(frame: &BytesMut, limiter: &mut VoteRateLimiter) -> Option<BytesMut> {
        let mut pending = HashMap::new();
        BscProtocolConnection::dispatch(
            frame,
            &mut pending,
            None,
            2,
            limiter,
            &mut RangeService::default(),
        )
    }

    fn frame_of(msg: impl Encodable) -> BytesMut {
        let mut buf = BytesMut::new();
        msg.encode(&mut buf);
        buf
    }

    fn cap_frame(protocol_version: u64) -> BytesMut {
        frame_of(BscCapPacket { protocol_version, extra: Bytes::from_static(&[0x00u8]) })
    }

    /// A genuinely signed vote: the pool authenticates the BLS signature before
    /// admitting anything, so a synthetic one would be dropped and this test
    /// would no longer prove the frame was dispatched. `target_number` is kept
    /// high so vote-pool pruning cannot evict it.
    fn vote(target_number: u64, target_hash: B256) -> VoteEnvelope {
        let signer = random_test_signer();
        signer
            .sign_vote(VoteData {
                source_number: target_number - 1,
                source_hash: B256::repeat_byte(0x11),
                target_number,
                target_hash,
            })
            .expect("sign vote")
    }

    // === The bsc#3737 peer generation ===

    /// A peer on bsc#3737 sends no capability packet at all, so its first frame
    /// is a vote. The old handshake gate answered that with `Poll::Ready(None)`,
    /// which ended the satellite stream and took the whole RLPx session (`eth`
    /// included) down with it. It must now be processed normally.
    #[test]
    fn votes_as_very_first_frame_are_processed() {
        let target_hash = B256::repeat_byte(0x5a);
        let before = votes::len();

        let reply = dispatch(&frame_of(VotesPacket(vec![vote(30_000_000, target_hash)])));

        assert!(reply.is_none(), "a votes frame needs no reply");
        assert_eq!(votes::len(), before + 1, "the vote must reach the pool");
    }

    /// Same peer generation, but the first frame is a range request. The old
    /// gate dropped the session here too, which is what broke fork recovery.
    #[tokio::test]
    async fn get_blocks_by_range_as_very_first_frame_is_answered() {
        let req = GetBlocksByRangePacket {
            request_id: 0xfeed,
            start_block_height: 1,
            start_block_hash: B256::repeat_byte(0x22),
            count: 1,
        };

        let mut service = RangeService {
            used: RANGE_BUDGET,
            window: Some(std::time::Instant::now()),
            ..Default::default()
        };
        service.start(req.clone());
        assert!(service.job.is_none());
        service.window = Some(std::time::Instant::now() - RANGE_WINDOW);
        BscProtocolConnection::dispatch(
            &frame_of(req.clone()),
            &mut HashMap::new(),
            None,
            2,
            &mut VoteRateLimiter::new(),
            &mut service,
        );
        assert!(service.job.is_some());
        let job = service.job.as_ref().unwrap().id();
        service.start(req);
        assert_eq!(job, service.job.as_ref().unwrap().id());
        let reply = futures::future::poll_fn(|cx| service.poll(cx)).await;
        assert_eq!(service.used, reply.len());

        assert_eq!(reply[0], BscProtoMessageId::BlocksByRange as u8);
        let decoded =
            crate::node::network::blocks_by_range::decode_blocks_by_range(&mut &reply[..])
                .expect("reply must decode");
        assert_eq!(decoded.request_id, 0xfeed, "reply must echo the request id");
    }

    // === Legacy capability packet: tolerated, never fatal ===

    /// Peers older than bsc#3737 still send the packet. Ignore it, as geth's
    /// no-op `handleBscCap` does.
    #[test]
    fn legacy_capability_frame_is_ignored() {
        assert!(dispatch(&cap_frame(2)).is_none());
    }

    /// The old gate tore the session down on a version mismatch. The devp2p
    /// `Hello` exchange already fixed the version, so this packet's copy of it
    /// carries no authority and a disagreement must not be fatal.
    #[test]
    fn capability_frame_with_mismatched_version_is_ignored() {
        assert!(dispatch(&cap_frame(1)).is_none(), "version 1 cap on a v2 conn");
        assert!(dispatch(&cap_frame(99)).is_none(), "nonsense version");
    }

    /// The old gate also tore the session down when the packet failed to decode.
    /// We no longer decode it at all, so a truncated or garbage body is inert.
    #[test]
    fn malformed_capability_frame_is_ignored() {
        let mut truncated = cap_frame(2);
        truncated.truncate(2);
        assert!(dispatch(&truncated).is_none(), "truncated cap payload");

        let bare_id = BytesMut::from(&[BscProtoMessageId::Capability as u8][..]);
        assert!(dispatch(&bare_id).is_none(), "message id with no payload");
    }

    // === Unchanged behaviour, guarded against the refactor ===

    #[test]
    fn blocks_by_range_resolves_the_pending_waiter() {
        let (tx, rx) = oneshot::channel();
        let mut pending = HashMap::new();
        pending.insert(7u64, (tx, std::time::Instant::now()));

        let frame = frame_of(BlocksByRangePacket { request_id: 7, blocks: Vec::new() });
        let reply = BscProtocolConnection::dispatch(
            &frame,
            &mut pending,
            None,
            2,
            &mut VoteRateLimiter::new(),
            &mut RangeService::default(),
        );

        assert!(reply.is_none(), "a range response needs no reply");
        assert!(pending.is_empty(), "the waiter must be consumed");
        let resolved = rx.blocking_recv().expect("waiter must be resolved");
        assert_eq!(resolved.expect("response must be Ok").request_id, 7);
    }

    #[test]
    fn unknown_message_id_is_ignored() {
        assert!(dispatch(&BytesMut::from(&[0x7fu8, 0xc0][..])).is_none());
    }

    /// We must keep *sending* the capability packet: nodes older than bsc#3483
    /// block on reading it. Guards the frame we put on the wire first.
    #[test]
    fn outbound_capability_frame_is_still_well_formed() {
        let encoded = BscProtocolConnection::encode_command(BscCommand::Capability {
            protocol_version: 2,
            extra: Bytes::from_static(&[0x00u8]),
        });

        assert_eq!(encoded[0], BscProtoMessageId::Capability as u8);
        let decoded = BscCapPacket::decode(&mut &encoded[..]).expect("must round-trip");
        assert_eq!(decoded.protocol_version, 2);
    }

    // === G1: per-peer inbound vote budget (go-bsc receiveRateLimitPerSecond) ===

    #[test]
    fn vote_budget_matches_go_bsc() {
        // 68 votes/s over a 30s period => 2040, the value go-bsc compares against.
        assert_eq!(VOTE_RATE_LIMIT_PER_PERIOD, 2040);
    }

    #[test]
    fn vote_rate_limiter_admits_exactly_the_budget() {
        let mut l = VoteRateLimiter::new();
        assert!(
            !l.is_over_limit_after_receiving(VOTE_RATE_LIMIT_PER_PERIOD),
            "budget itself must pass"
        );
        assert!(l.is_over_limit_after_receiving(1), "one vote past the budget must trip");
    }

    #[test]
    fn vote_rate_limiter_accumulates_across_packets() {
        let mut l = VoteRateLimiter::new();
        for _ in 0..(VOTE_RATE_LIMIT_PER_PERIOD / 68) {
            assert!(!l.is_over_limit_after_receiving(68));
        }
        assert!(l.is_over_limit_after_receiving(1), "budget is per period, not per packet");
    }

    /// go-bsc resets the counter and returns false when the period has elapsed,
    /// without charging the packet that rolled the window. Ported deliberately.
    #[test]
    fn vote_rate_limiter_rolls_the_window_uncharged() {
        let mut l = VoteRateLimiter::new();
        assert!(l.is_over_limit_after_receiving(VOTE_RATE_LIMIT_PER_PERIOD + 1));

        l.force_period_expiry();
        assert!(
            !l.is_over_limit_after_receiving(VOTE_RATE_LIMIT_PER_PERIOD + 1),
            "window roll allows"
        );
        assert_eq!(l.period_counter, 0, "the rolling packet is not charged");
        assert!(!l.is_over_limit_after_receiving(VOTE_RATE_LIMIT_PER_PERIOD), "fresh budget");
    }

    /// A peer over budget has its packet dropped before the vote reaches the pool.
    #[test]
    fn over_budget_votes_packet_never_reaches_the_pool() {
        let target_hash = B256::repeat_byte(0x7c);
        let mut limiter = VoteRateLimiter::new();
        assert!(limiter.is_over_limit_after_receiving(VOTE_RATE_LIMIT_PER_PERIOD + 1));

        let before = votes::len();
        let reply = dispatch_with_limiter(
            &frame_of(VotesPacket(vec![vote(30_000_100, target_hash)])),
            &mut limiter,
        );
        assert!(reply.is_none(), "a votes frame needs no reply");
        assert_eq!(votes::len(), before, "over-budget packet must not be ingested");

        // Once the window rolls, the same peer is served again.
        limiter.force_period_expiry();
        let _ = dispatch_with_limiter(
            &frame_of(VotesPacket(vec![vote(30_000_100, target_hash)])),
            &mut limiter,
        );
        assert_eq!(votes::len(), before + 1, "peer must be served after the window rolls");
    }

    #[test]
    fn vote_header_scan_stops_when_the_peer_budget_is_exceeded() {
        let mut limiter = VoteRateLimiter::new();
        assert!(!limiter.is_over_limit_after_receiving(VOTE_RATE_LIMIT_PER_PERIOD - 1));
        // Only one entry is allowed. A malformed third header must never be visited.
        let frame =
            BytesMut::from(&[BscProtoMessageId::Votes as u8, 0xc4, 0xc3, 0xc0, 0xc0, 0x80][..]);
        assert!(dispatch_with_limiter(&frame, &mut limiter).is_none());
        assert_eq!(limiter.period_counter, VOTE_RATE_LIMIT_PER_PERIOD + 1);
        assert_eq!(limiter.packet_limit(), 0);
        limiter.force_period_expiry();
        assert_eq!(limiter.packet_limit(), MAX_SYNC_VOTES);
    }

    #[test]
    fn vote_batch_is_charged_before_decoding_the_first_envelope() {
        let mut limiter = VoteRateLimiter::new();
        assert!(!limiter.is_over_limit_after_receiving(VOTE_RATE_LIMIT_PER_PERIOD - 1));

        // Two empty RLP lists are framed entries but neither decodes as a VoteEnvelope.
        let frame = BytesMut::from(&[BscProtoMessageId::Votes as u8, 0xc3, 0xc2, 0xc0, 0xc0][..]);
        assert!(dispatch_with_limiter(&frame, &mut limiter).is_none());
        assert_eq!(limiter.period_counter, VOTE_RATE_LIMIT_PER_PERIOD + 1);
    }

    #[test]
    fn only_the_first_envelope_is_decoded_but_both_are_charged() {
        let target = B256::repeat_byte(0xb4);
        let first = vote(30_001_000, target);
        let mut frame = frame_of(VotesPacket(vec![first.clone(), first]));
        // The final field is a fixed-size target hash. Corrupt its string header
        // without changing the second envelope's list boundary.
        let hash_header = frame.len() - 33;
        assert_eq!(frame[hash_header], 0xa0);
        frame[hash_header] = 0xc0;

        let mut limiter = VoteRateLimiter::new();
        assert!(dispatch_with_limiter(&frame, &mut limiter).is_none());
        assert_eq!(limiter.period_counter, 2);
        assert_eq!(votes::fetch_any_vote_by_block_hash(target).len(), 1);
    }

    /// Only the first vote of a packet is admitted, and that is correct.
    ///
    /// This pins a behaviour that looks like a bug and is not. go-bsc does the
    /// same in `eth/handler_bsc.go`:
    ///
    /// ```text
    ///   // Here we only put the first vote, to avoid ddos attack by sending a
    ///   // large batch of votes. This won't abandon any valid vote, because one
    ///   // vote is sent every time referring to func voteBroadcastLoop
    ///   if len(votes) > 0 { h.votepool.PutVote(votes[0]) }
    /// ```
    ///
    /// It arrived in `3fd5b0c149` ("defend ddos voting attack ... according to
    /// audit", bnb-chain/bsc#1741, 2023-07-11), which *replaced* a
    /// `for _, vote := range votes { PutVote(vote) }` loop and, in the same
    /// commit, introduced the per-peer receive rate limit ported above. The two
    /// are halves of one fix: bound what a packet can admit, and bound what a
    /// peer may send.
    ///
    /// Nothing is lost, because geth's `voteBroadcastLoop` sends one vote per
    /// message by design (`eth/handler.go`: "one vote will be sent instantly
    /// without waiting for other votes for batch sending"). Multi-vote packets
    /// only arise from the best-effort sync-on-connect dump.
    ///
    /// A reviewer working from a stale reading of upstream may try to "fix" this
    /// into whole-packet ingestion. That would need the per-peer budget to
    /// already be in place, and it would diverge from current go-bsc. This test
    /// is here to force that conversation rather than let it happen silently.
    #[test]
    fn only_the_first_vote_of_a_packet_is_admitted() {
        let first = B256::repeat_byte(0xa1);
        let second = B256::repeat_byte(0xa2);
        let third = B256::repeat_byte(0xa3);

        let before = votes::len();
        let reply = dispatch(&frame_of(VotesPacket(vec![
            vote(30_001_000, first),
            vote(30_001_001, second),
            vote(30_001_002, third),
        ])));

        assert!(reply.is_none(), "a votes frame needs no reply");
        assert_eq!(votes::len(), before + 1, "exactly one vote from the packet is admitted");
        assert_eq!(
            votes::fetch_any_vote_by_block_hash(first).len(),
            1,
            "the first vote is the one admitted",
        );
        for (label, hash) in [("second", second), ("third", third)] {
            assert!(
                votes::fetch_any_vote_by_block_hash(hash).is_empty(),
                "the {label} vote must be discarded",
            );
        }
    }
}
