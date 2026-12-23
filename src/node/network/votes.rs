use alloy_rlp::{Decodable, Encodable, Header, RlpEncodable};
use bytes::{BufMut, Bytes};

use crate::{
    consensus::parlia::{vote::VoteEnvelope, votes},
    node::network::bsc_protocol::protocol::proto::BscProtoMessageId,
};

/// BSC capability packet: version + extra RLP value (opaque), message id 0x00
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BscCapPacket {
    pub protocol_version: u64,
    pub extra: Bytes, // This holds raw RLP data, like Go's rlp.RawValue
}

impl Encodable for BscCapPacket {
    fn encode(&self, out: &mut dyn BufMut) {
        // Message ID should be sent as raw byte, not RLP-encoded
        out.put_u8(BscProtoMessageId::Capability as u8);

        // Encode as RLP list: [protocol_version, extra]
        // Extra is raw RLP data (like Go's rlp.RawValue), so insert directly
        let protocol_version_encoded = alloy_rlp::encode(self.protocol_version);

        // Calculate list payload length (protocol_version + raw extra data)
        let payload_length = protocol_version_encoded.len() + self.extra.len();

        // Encode list header
        alloy_rlp::Header { list: true, payload_length }.encode(out);

        // Encode protocol version
        out.put_slice(&protocol_version_encoded);
        // Insert raw extra data directly (no additional RLP encoding)
        out.put_slice(&self.extra);
    }
}

impl Decodable for BscCapPacket {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        // Message ID is sent as raw byte, not RLP-encoded
        if buf.is_empty() {
            return Err(alloy_rlp::Error::InputTooShort);
        }
        let message_id = buf[0];
        *buf = &buf[1..];
        if message_id != (BscProtoMessageId::Capability as u8) {
            return Err(alloy_rlp::Error::Custom("Invalid message ID for BscCapPacket"));
        }

        let mut body = alloy_rlp::Header::decode_bytes(buf, true)?;
        let protocol_version = u64::decode(&mut body)?;
        let extra = Bytes::copy_from_slice(body);

        Ok(Self { protocol_version, extra })
    }
}

/// VotesPacket carries a list of votes (message id 0x01)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VotesPacket(pub Vec<VoteEnvelope>);

/// Wrapper to match Go's RLP of struct{Votes []*VoteEnvelope}
#[derive(RlpEncodable)]
struct VotesWrapper(Vec<VoteEnvelope>);

impl Encodable for VotesPacket {
    fn encode(&self, out: &mut dyn BufMut) {
        // Message ID is a raw byte followed by Go-style wrapper: struct{Votes []*VoteEnvelope}
        out.put_u8(BscProtoMessageId::Votes as u8);
        VotesWrapper(self.0.clone()).encode(out);
    }
}

impl VotesPacket {
    /// Count envelopes for the peer budget and borrow only the first encoded vote.
    /// A sync batch can contain many votes. Check the list boundaries of the rest
    /// without allocating a vector or decoding their fields.
    /// Over-budget packets return a count of `limit + 1` and no vote.
    pub(super) fn inspect(frame: &[u8], limit: usize) -> alloy_rlp::Result<(usize, Option<&[u8]>)> {
        let Some((&id, mut payload)) = frame.split_first() else {
            return Err(alloy_rlp::Error::InputTooShort);
        };
        if id != BscProtoMessageId::Votes as u8 {
            return Err(alloy_rlp::Error::Custom("Invalid message ID for VotesPacket"));
        }

        // Go encodes struct{Votes []*VoteEnvelope} as a list containing one list.
        let mut wrapper = Header::decode_bytes(&mut payload, true)?;
        let mut votes = Header::decode_bytes(&mut wrapper, true)?;
        if !payload.is_empty() || !wrapper.is_empty() {
            return Err(alloy_rlp::Error::UnexpectedLength);
        }

        let mut first = None;
        let mut count = 0;
        while !votes.is_empty() {
            let start = votes;
            Header::decode_bytes(&mut votes, true)?;
            if count == limit {
                return Ok((count + 1, None));
            }
            if count == 0 {
                first = Some(&start[..start.len() - votes.len()]);
            }
            count += 1;
        }
        Ok((count, first))
    }
}

/// Admit only the first vote, mirroring Geth's vote broadcast handler.
pub(super) fn handle_votes_broadcast(first: VoteEnvelope) {
    tracing::trace!(target: "bsc::vote", "insert first vote into local pool, target_number: {}, target_hash: {}", first.data.target_number, first.data.target_hash);
    votes::put_vote(first);

    // Update vote pool size metric
    use crate::metrics::BscVoteMetrics;
    use once_cell::sync::Lazy;
    static VOTE_METRICS: Lazy<BscVoteMetrics> = Lazy::new(BscVoteMetrics::default);
    VOTE_METRICS.vote_pool_size.set(votes::len() as f64);
}

#[cfg(test)]
mod tests {
    use super::*;

    const VOTES: u8 = BscProtoMessageId::Votes as u8;

    #[test]
    fn checks_vote_packet_framing() {
        assert_eq!(VotesPacket::inspect(&[VOTES, 0xc1, 0xc0], 2), Ok((0, None)));
        for frame in [
            &[][..],
            &[VOTES],
            &[VOTES, 0xc1, 0x80],             // string instead of vote list
            &[VOTES, 0xc2, 0xc0, 0xc0],       // extra wrapper field
            &[VOTES, 0xc1, 0xc0, 0xc0],       // trailing data
            &[VOTES, 0xc2, 0xc1, 0xc1],       // truncated envelope
            &[VOTES, 0xc3, 0xc2, 0xc0, 0x80], // non-list suffix
        ] {
            assert!(VotesPacket::inspect(frame, 2).is_err(), "{frame:x?}");
        }
    }

    #[test]
    fn vote_header_scan_respects_the_packet_limit() {
        let frame = &[VOTES, 0xc3, 0xc2, 0xc0, 0xc0];
        assert_eq!(VotesPacket::inspect(frame, 2), Ok((2, Some(&frame[3..4]))));
        assert_eq!(VotesPacket::inspect(frame, 1), Ok((2, None)));
        assert_eq!(VotesPacket::inspect(frame, 0), Ok((1, None)));
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn capability_extension_is_bounded_and_version_is_not_assumed_one_byte() {
        let packet = BscCapPacket {
            protocol_version: 128,
            extra: alloy_rlp::encode(crate::node::network::consensus_bal::CAPABILITY).into(),
        };
        let mut raw = Vec::new();
        packet.encode(&mut raw);
        assert_eq!(BscCapPacket::decode(&mut raw.as_slice()).unwrap(), packet);
        assert_eq!(
            BscCapPacket::decode(&mut &[0, 0xc0][..]).unwrap_err(),
            alloy_rlp::Error::InputTooShort
        );
        assert_eq!(
            BscCapPacket::decode(&mut &[0, 0xc2, 2][..]).unwrap_err(),
            alloy_rlp::Error::InputTooShort
        );
    }
}
