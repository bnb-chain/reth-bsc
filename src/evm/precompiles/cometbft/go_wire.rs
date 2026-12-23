//! Wire adapter for the BSC CometBFT precompile. The consensus reference is
//! Greenfield CometBFT v1.3.2's generated Unmarshal methods, including their
//! integer conversions and skipTypes. The pinned Rust header omits RandaoMix,
//! so read that hash input alongside the ordinary fields in the same traversal.

use super::BscPrecompileError::{self, InvalidInput};
use cometbft_proto::{
    crypto::v1::{PublicKey, public_key::Sum},
    google::protobuf::Timestamp,
    types::v1::{
        BlockId, Commit, CommitSig, Header, LightBlock, PartSetHeader, SignedHeader, Validator,
        ValidatorSet,
    },
    version::v1::Consensus,
};

type Result<T> = std::result::Result<T, BscPrecompileError>;

fn integer(input: &mut &[u8]) -> Result<u64> {
    let mut value = 0;
    // Go accumulates into a 64-bit word, checking the shift before each byte.
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = input.split_first().ok_or(InvalidInput)?;
        *input = rest;
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(value);
        }
    }
    Err(InvalidInput)
}

fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (bytes, rest) = input.split_at_checked(len).ok_or(InvalidInput)?;
    *input = rest;
    Ok(bytes)
}

fn payload<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = usize::try_from(integer(input)?).map_err(|_| InvalidInput)?;
    take(input, len)
}

// Go skips unknown groups by counting start/end markers. An iterative walk
// bounds stack use independently of the nesting depth supplied by the caller.
fn skip(input: &mut &[u8], mut wire: u8) -> Result<()> {
    let mut depth = 0usize;
    loop {
        match wire {
            0 => {
                integer(input)?;
            }
            1 => {
                take(input, 8)?;
            }
            2 => {
                payload(input)?;
            }
            3 => depth += 1,
            4 if depth > 0 => depth -= 1,
            5 => {
                take(input, 4)?;
            }
            _ => return Err(InvalidInput),
        }
        if depth == 0 {
            return Ok(());
        }
        wire = (integer(input)? & 7) as u8;
    }
}

struct Field<'a, 'b> {
    wire: u8,
    input: &'a mut &'b [u8],
}

impl<'b> Field<'_, 'b> {
    fn number(self) -> Result<u64> {
        if self.wire != 0 {
            return Err(InvalidInput);
        }
        integer(self.input)
    }
    fn bytes(self) -> Result<&'b [u8]> {
        if self.wire != 2 {
            return Err(InvalidInput);
        }
        payload(self.input)
    }
    fn skip(self) -> Result<()> {
        skip(self.input, self.wire)
    }
}

fn fields(mut input: &[u8], mut visit: impl FnMut(i32, Field<'_, '_>) -> Result<()>) -> Result<()> {
    while !input.is_empty() {
        let key = integer(&mut input)?;
        // The Go generator converts the field number to int32 before dispatch.
        let tag = (key >> 3) as i32;
        if tag <= 0 {
            return Err(InvalidInput);
        }
        visit(tag, Field { wire: (key & 7) as u8, input: &mut input })?;
    }
    Ok(())
}

pub(super) fn decode(input: &[u8]) -> Result<(LightBlock, Vec<u8>, Vec<u8>)> {
    let mut block = LightBlock::default();
    let mut chain_id = Vec::new();
    let mut mix = Vec::new();
    fields(input, |tag, f| {
        match tag {
            1 => signed_header(
                f.bytes()?,
                block.signed_header.get_or_insert_with(Default::default),
                &mut mix,
                &mut chain_id,
            )?,
            2 => {
                validator_set(f.bytes()?, block.validator_set.get_or_insert_with(Default::default))?
            }
            _ => f.skip()?,
        }
        Ok(())
    })?;
    if !mix.is_empty() && mix.len() != 64 {
        return Err(InvalidInput);
    }
    // Go accepts arbitrary string bytes. If chain::Id cannot represent them,
    // "wire" only lets the header pass cometbft-rs type conversion. It is also
    // a valid chain ID, so callers cannot detect the placeholder by its value.
    // Always use the separately returned bytes for consensus checks.
    if let Some(header) = block.signed_header.as_mut().and_then(|sh| sh.header.as_mut()) {
        header.chain_id = std::str::from_utf8(&chain_id)
            .ok()
            .filter(|id| id.parse::<cometbft::chain::Id>().is_ok())
            .unwrap_or("wire")
            .to_owned();
    }
    Ok((block, mix, chain_id))
}

fn signed_header(
    input: &[u8],
    value: &mut SignedHeader,
    mix: &mut Vec<u8>,
    chain_id: &mut Vec<u8>,
) -> Result<()> {
    fields(input, |tag, f| {
        match tag {
            1 => header(
                f.bytes()?,
                value.header.get_or_insert_with(Default::default),
                mix,
                chain_id,
            )?,
            2 => commit(f.bytes()?, value.commit.get_or_insert_with(Default::default))?,
            _ => f.skip()?,
        }
        Ok(())
    })
}

fn header(
    input: &[u8],
    value: &mut Header,
    mix: &mut Vec<u8>,
    chain_id: &mut Vec<u8>,
) -> Result<()> {
    fields(input, |tag, f| {
        match tag {
            1 => consensus(f.bytes()?, value.version.get_or_insert_with(Default::default))?,
            2 => *chain_id = f.bytes()?.to_vec(),
            3 => value.height = f.number()? as i64,
            4 => value.time = Some(timestamp(f.bytes()?)?),
            5 => block_id(f.bytes()?, value.last_block_id.get_or_insert_with(Default::default))?,
            6 => value.last_commit_hash = f.bytes()?.to_vec(),
            7 => value.data_hash = f.bytes()?.to_vec(),
            8 => value.validators_hash = f.bytes()?.to_vec(),
            9 => value.next_validators_hash = f.bytes()?.to_vec(),
            10 => value.consensus_hash = f.bytes()?.to_vec(),
            11 => value.app_hash = f.bytes()?.to_vec(),
            12 => value.last_results_hash = f.bytes()?.to_vec(),
            13 => value.evidence_hash = f.bytes()?.to_vec(),
            14 => value.proposer_address = f.bytes()?.to_vec(),
            15 => *mix = f.bytes()?.to_vec(),
            _ => f.skip()?,
        }
        Ok(())
    })
}

fn consensus(input: &[u8], value: &mut Consensus) -> Result<()> {
    fields(input, |tag, f| {
        match tag {
            1 => value.block = f.number()?,
            2 => value.app = f.number()?,
            _ => f.skip()?,
        }
        Ok(())
    })
}

fn block_id(input: &[u8], value: &mut BlockId) -> Result<()> {
    fields(input, |tag, f| {
        match tag {
            1 => value.hash = f.bytes()?.to_vec(),
            2 => parts(f.bytes()?, value.part_set_header.get_or_insert_with(Default::default))?,
            _ => f.skip()?,
        }
        Ok(())
    })
}

fn parts(input: &[u8], value: &mut PartSetHeader) -> Result<()> {
    fields(input, |tag, f| {
        match tag {
            1 => value.total = f.number()? as u32,
            2 => value.hash = f.bytes()?.to_vec(),
            _ => f.skip()?,
        }
        Ok(())
    })
}

fn commit(input: &[u8], value: &mut Commit) -> Result<()> {
    fields(input, |tag, f| {
        match tag {
            1 => value.height = f.number()? as i64,
            2 => value.round = f.number()? as i32,
            3 => block_id(f.bytes()?, value.block_id.get_or_insert_with(Default::default))?,
            4 => {
                let mut entry = Default::default();
                signature(f.bytes()?, &mut entry)?;
                value.signatures.push(entry);
            }
            _ => f.skip()?,
        }
        Ok(())
    })
}

fn signature(input: &[u8], value: &mut CommitSig) -> Result<()> {
    fields(input, |tag, f| {
        match tag {
            1 => value.block_id_flag = f.number()? as i32,
            2 => value.validator_address = f.bytes()?.to_vec(),
            3 => value.timestamp = Some(timestamp(f.bytes()?)?),
            4 => value.signature = f.bytes()?.to_vec(),
            _ => f.skip()?,
        }
        Ok(())
    })
}

fn validator_set(input: &[u8], value: &mut ValidatorSet) -> Result<()> {
    fields(input, |tag, f| {
        match tag {
            1 => {
                let mut entry = Default::default();
                validator(f.bytes()?, &mut entry)?;
                value.validators.push(entry);
            }
            2 => validator(f.bytes()?, value.proposer.get_or_insert_with(Default::default))?,
            3 => value.total_voting_power = f.number()? as i64,
            _ => f.skip()?,
        }
        Ok(())
    })
}

fn validator(input: &[u8], value: &mut Validator) -> Result<()> {
    fields(input, |tag, f| {
        match tag {
            1 => value.address = f.bytes()?.to_vec(),
            2 => key(f.bytes()?, value.pub_key.get_or_insert_with(Default::default))?,
            3 => value.voting_power = f.number()? as i64,
            4 => value.proposer_priority = f.number()? as i64,
            5 => value.bls_key = f.bytes()?.to_vec(),
            6 => value.relayer_address = f.bytes()?.to_vec(),
            _ => f.skip()?,
        }
        Ok(())
    })
}

fn key(input: &[u8], value: &mut PublicKey) -> Result<()> {
    fields(input, |tag, f| {
        match tag {
            1 => value.sum = Some(Sum::Ed25519(f.bytes()?.to_vec())),
            2 => value.sum = Some(Sum::Secp256k1(f.bytes()?.to_vec())),
            _ => f.skip()?,
        }
        Ok(())
    })
}

// StdTimeUnmarshal creates and validates a fresh Timestamp for each occurrence.
fn timestamp(input: &[u8]) -> Result<Timestamp> {
    let mut ts = Timestamp::default();
    fields(input, |tag, f| {
        match tag {
            1 => ts.seconds = f.number()? as i64,
            2 => ts.nanos = f.number()? as i32,
            _ => f.skip()?,
        }
        Ok(())
    })?;
    if !(-62_135_596_800..=253_402_300_799).contains(&ts.seconds)
        || !(0..1_000_000_000).contains(&ts.nanos)
    {
        return Err(InvalidInput);
    }
    Ok(ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_checks_the_remaining_message() {
        let mut input = &[2, 7, 8, 9][..];
        assert_eq!(payload(&mut input).unwrap(), &[7, 8]);
        assert_eq!(input, &[9]);
        assert!(payload(&mut &[2, 7][..]).is_err());
    }

    #[test]
    fn skipping_a_group_resumes_at_the_next_field() {
        // A nested, balanced group containing an ordinary varint.
        let mut input = &[19, 8, 1, 20, 12, 7][..];
        skip(&mut input, 3).unwrap();
        assert_eq!(input, &[7]);
        assert!(skip(&mut &[19][..], 3).is_err());
    }

    #[test]
    fn commit_sig_timestamp_replaces_previous_assignment() {
        // Go-BSC 9b177817: generated CommitSig.Unmarshal uses StdTimeUnmarshal
        // on each assignment. The second message supplies only nanoseconds.
        let mut sig = CommitSig::default();
        for (input, seconds, nanos) in [([0x1a, 2, 8, 3], 3, 0), ([0x1a, 2, 16, 4], 0, 4)] {
            signature(&input, &mut sig).unwrap();
            assert_eq!(sig.timestamp, Some(Timestamp { seconds, nanos }));
        }
    }

    #[test]
    fn stdtime_validates_each_assignment() {
        use prost12::Message;
        let mut header_value = Header::default();
        for (seconds, nanos) in [(3, 0), (0, 4)] {
            let update = Header { time: Some(Timestamp { seconds, nanos }), ..Default::default() };
            header(&update.encode_to_vec(), &mut header_value, &mut Vec::new(), &mut Vec::new())
                .unwrap();
            assert_eq!(header_value.time, update.time);
        }
        let invalid = Timestamp { seconds: 0, nanos: 1_000_000_000 };
        assert!(timestamp(&invalid.encode_to_vec()).is_err());
    }
}
