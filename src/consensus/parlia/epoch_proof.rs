//! Sequential mainnet proof verification. No snapshots or forkchoice state are installed here.
use super::{
    header_verifier::{validate_attestation_source_target_order, verify_vote_signature},
    snapshot::MAXWELL_EPOCH_LENGTH,
    vote::MAX_ATTESTATION_EXTRA_LENGTH,
    Parlia, VoteAttestation, VoteData, DIFF_INTURN, DIFF_NOTURN, EXTRA_SEAL_LEN, EXTRA_VANITY_LEN,
    K_ANCESTOR_GENERATION_DEPTH, VALIDATOR_BYTES_LEN_AFTER_LUBAN,
};
use crate::{chainspec::BscChainSpec, hardforks::BscHardforks, node::consensus::BscConsensus};
use alloy_consensus::Header;
use alloy_eips::BlockNumHash;
use alloy_primitives::Address;
use blst::{
    min_pk::{PublicKey, Signature},
    BLST_ERROR,
};
use eyre::{ensure, eyre, Result};
use reth::consensus::HeaderValidator;
use reth_chainspec::EthChainSpec;
use reth_primitives_traits::SealedHeader;
use std::{collections::BTreeMap, sync::Arc};

pub(crate) const EPOCH: u64 = MAXWELL_EPOCH_LENGTH;
pub(crate) const MAX_EXTRA: usize = 8192;

pub(crate) struct EpochVerifier {
    rules: Parlia<BscChainSpec>,
    validation: BscConsensus<BscChainSpec>,
    committee: Committee,
    anchor: BlockNumHash,
    timestamp: u64,
    history: Option<History>,
    known: BTreeMap<u64, alloy_primitives::B256>,
}

type History = Box<dyn Fn(u64) -> Result<Option<alloy_primitives::B256>> + Send + Sync>;

#[derive(Debug)]
pub(crate) struct Proof {
    pub(crate) epoch: BlockNumHash,
    pub(crate) finalized: BlockNumHash,
    pub(crate) consumed: usize,
    pub(crate) carriers: [BlockNumHash; 2],
    pub(crate) previous: BlockNumHash,
}

struct Committee {
    members: Vec<(Address, PublicKey)>,
    turns: u64,
}

impl Committee {
    fn load(rules: &Parlia<BscChainSpec>, h: &Header) -> Result<Self> {
        ensure!(
            h.number.is_multiple_of(EPOCH) &&
                h.number.checked_add(EPOCH).is_some() &&
                rules.spec.is_fermi_active_at_timestamp(h.number, h.timestamp) &&
                rules.get_epoch_length(h) == EPOCH &&
                h.extra_data.len() <= MAX_EXTRA,
            "unsupported epoch"
        );
        let validators = rules.parse_validators_from_header(h, EPOCH)?;
        let keys = validators.vote_addrs.ok_or_else(|| eyre!("missing vote addresses"))?;
        ensure!(
            (1..=64).contains(&keys.len()) && keys.len() == validators.consensus_addrs.len(),
            "invalid committee size"
        );
        let turns = u64::from(
            rules
                .get_turn_length_from_header(h, EPOCH)?
                .ok_or_else(|| eyre!("missing turn length"))?,
        );
        let mut members = Vec::with_capacity(keys.len());
        let mut previous = Address::ZERO;
        for (i, address) in validators.consensus_addrs.into_iter().enumerate() {
            ensure!(
                address > previous && !keys[..i].contains(&keys[i]),
                "duplicate or unordered committee"
            );
            previous = address;
            let key = PublicKey::key_validate(keys[i].as_slice())
                .map_err(|_| eyre!("invalid vote key"))?;
            members.push((address, key));
        }
        let result = Self { members, turns };
        ensure!(turns > 0 && result.limit() < EPOCH, "unsupported rotation");
        Ok(result)
    }

    fn limit(&self) -> u64 {
        (self.members.len() as u64 / 2 + 1) * self.turns
    }

    fn verify(&self, vote: &VoteAttestation) -> Result<()> {
        let bits = vote.vote_address_set;
        let count = self.members.len();
        let voters: Vec<_> = self
            .members
            .iter()
            .enumerate()
            .filter_map(|(i, (_, pk))| (bits & (1u64 << i) != 0).then_some(pk))
            .collect();
        ensure!(
            voters.len() == bits.count_ones() as usize &&
                voters.len() * 3 >= count * 2 &&
                vote.extra.len() <= MAX_ATTESTATION_EXTRA_LENGTH,
            "invalid vote bitmap or extra"
        );
        let sig = Signature::sig_validate(vote.agg_signature.as_slice(), true)
            .map_err(|_| eyre!("invalid signature encoding"))?;
        ensure!(
            verify_vote_signature(&sig, &vote.data, &voters) == BLST_ERROR::BLST_SUCCESS,
            "invalid aggregate signature"
        );
        Ok(())
    }
}

impl EpochVerifier {
    pub(crate) fn new(spec: Arc<BscChainSpec>, h: &Header) -> Result<Self> {
        ensure!(spec.chain().id() == 56, "unsupported chain");
        let rules = Parlia::new(spec.clone(), EPOCH);
        let committee = Committee::load(&rules, h)?;
        let anchor = BlockNumHash::new(h.number, h.hash_slow());
        Ok(Self {
            rules,
            validation: BscConsensus::new(spec),
            committee,
            anchor,
            timestamp: h.timestamp,
            history: None,
            known: BTreeMap::from([(anchor.number, anchor.hash)]),
        })
    }

    pub(crate) fn bind_history(&mut self, lookup: History) {
        self.history = Some(lookup);
    }

    pub(crate) fn remember(&mut self, point: BlockNumHash) -> Result<()> {
        ensure!(
            self.known.get(&point.number).is_none_or(|h| *h == point.hash),
            "known history conflict"
        );
        self.known.insert(point.number, point.hash);
        Ok(())
    }

    pub(crate) fn next(&self) -> u64 {
        self.anchor.number + EPOCH
    }
    pub(crate) fn window(&self) -> u64 {
        self.committee.limit()
    }

    // Snapshot import allows a trailing RLP suffix. Sparse proofs require exact consumption.
    fn read_vote(&self, h: &Header, committee_bytes: usize) -> Result<Option<VoteAttestation>> {
        let start = EXTRA_VANITY_LEN + committee_bytes;
        let end = h.extra_data.len() - EXTRA_SEAL_LEN;
        let bytes = h.extra_data.get(start..end).ok_or_else(|| eyre!("invalid vote offset"))?;
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(alloy_rlp::decode_exact(bytes)?))
    }

    fn validate_signer(&self, h: &Header) -> Result<()> {
        let members = &self.committee.members;
        let index = members
            .binary_search_by_key(&h.beneficiary, |m| m.0)
            .map_err(|_| eyre!("unknown signer"))?;
        let expected = h.number / self.committee.turns % members.len() as u64;
        let difficulty = if index as u64 == expected { DIFF_INTURN } else { DIFF_NOTURN };
        ensure!(
            h.difficulty == difficulty && self.rules.recover_proposer(h)? == h.beneficiary,
            "invalid epoch signer"
        );
        Ok(())
    }

    #[cfg(test)]
    fn verify(&mut self, headers: &[Header]) -> Result<Option<Proof>> {
        self.verify_with_parent(None, headers)
    }

    pub(crate) fn verify_with_parent(
        &mut self,
        parent: Option<&Header>,
        headers: &[Header],
    ) -> Result<Option<Proof>> {
        let e = self.next();
        ensure!(!headers.is_empty() && headers.len() as u64 <= self.window(), "invalid proof size");
        ensure!(headers[0].timestamp > self.timestamp, "non-increasing epoch time");
        let mut previous = parent.cloned().map(SealedHeader::seal_slow);
        let mut hashes = Vec::with_capacity(headers.len());
        let mut votes: Vec<Option<VoteData>> = Vec::with_capacity(headers.len());
        let mut justified = None;
        let mut pending = None;
        for (i, h) in headers.iter().enumerate() {
            ensure!(
                e.checked_add(i as u64) == Some(h.number) &&
                    (EXTRA_VANITY_LEN + EXTRA_SEAL_LEN..=MAX_EXTRA)
                        .contains(&h.extra_data.len()),
                "invalid header length or height"
            );
            let sealed = SealedHeader::seal_slow(h.clone());
            if let Some(p) = previous.as_ref() {
                ensure!(h.parent_hash == p.hash(), "epoch parent hash mismatch");
                if i == 0 {
                    ensure!(
                        self.known.get(&(e - 1)).is_none_or(|known| *known == p.hash()),
                        "known history conflict"
                    );
                }
                self.validation.validate_header_against_parent(&sealed, p)?;
            }
            self.validation.validate_header(&sealed)?;
            self.validate_signer(h)?;
            hashes.push(sealed.hash());
            previous = Some(sealed);
            let offset = if i == 0 {
                let next = Committee::load(&self.rules, h)?;
                let len = 2 + next.members.len() * VALIDATOR_BYTES_LEN_AFTER_LUBAN;
                pending = Some(next);
                len
            } else {
                0
            };
            let Some(vote) = self.read_vote(h, offset)? else {
                votes.push(None);
                continue;
            };
            let d = vote.data;
            validate_attestation_source_target_order(d.source_number, d.target_number)?;
            ensure!(
                d.target_number < h.number &&
                    h.number - d.target_number <= K_ANCESTOR_GENERATION_DEPTH,
                "invalid vote interval"
            );
            for (n, hash) in [(d.source_number, d.source_hash), (d.target_number, d.target_hash)] {
                let expected = if n >= e {
                    Some(hashes[(n - e) as usize])
                } else if n == e - 1 {
                    Some(headers[0].parent_hash)
                } else if let Some(known) = self.known.get(&n) {
                    Some(*known)
                } else if let Some(lookup) = &self.history {
                    lookup(n)?
                } else {
                    None
                };
                ensure!(
                    !hash.is_zero() && expected.is_none_or(|known| known == hash),
                    "vote contradicts history"
                );
            }
            ensure!(
                justified.is_none_or(|p| p == (d.source_number, d.source_hash)),
                "stale justified source"
            );
            self.committee.verify(&vote)?;
            justified = Some((d.target_number, d.target_hash));
            votes.push(Some(d));
            // QC2 must refer to a direct child carrying QC1. Its own carrier may be delayed.
            if d.source_number < e || d.target_number - d.source_number != 1 {
                continue;
            }
            let Some(first) = votes[(d.target_number - e) as usize] else { continue };
            if (first.target_number, first.target_hash) != (d.source_number, d.source_hash) {
                continue;
            }
            let proof = Proof {
                previous: self.anchor,
                epoch: BlockNumHash::new(e, hashes[0]),
                finalized: BlockNumHash::new(d.source_number, d.source_hash),
                consumed: i + 1,
                carriers: [
                    BlockNumHash::new(d.target_number, d.target_hash),
                    BlockNumHash::new(h.number, hashes[i]),
                ],
            };
            // Advance only after the complete certificate has been verified by the old set.
            self.remember(proof.epoch)?;
            self.remember(proof.finalized)?;
            self.anchor = proof.epoch;
            self.committee = pending.expect("first header always parsed");
            self.timestamp = h.timestamp;
            return Ok(Some(proof));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests;
