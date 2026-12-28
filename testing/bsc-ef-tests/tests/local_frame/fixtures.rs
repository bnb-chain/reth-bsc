//! Deterministic test keys, genesis allocation and signed EIP-8141 transfers.
use super::{BALANCE, PRICE, RECIPIENT, VALUE};
use alloy_consensus::TxEip8141;
use alloy_eips::eip8141::{
    Frame, FrameLimits, FrameMode, DEFAULT_ACCOUNT, DEFAULT_ACCOUNT_KEY_SLOT,
    LEANSPHINCS_SIGNATURE_LENGTH, LEANSPHINCS_VERIFIER, SECP256K1_SIGNATURE_LENGTH,
    SECP256K1_VERIFIER,
};
use alloy_primitives::{hex, Address, B256, U256};
use reth_bsc::node::miner::config::keystore;
use serde_json::json;

const CHAIN_ID: u64 = 8_141_001;
// Both keyed accounts start with identical balances and use the same default
// account code. The EOA doubles as an independent sponsor for the PQ transfer.
pub(super) const EC: Address = Address::repeat_byte(0x31);
pub(super) const PQ: Address = Address::repeat_byte(0x32);
const PROOF_GAS: u64 = 30_000;
const SEED: [u8; lean_sphincs::SECRET_KEY_LEN] = [11; lean_sphincs::SECRET_KEY_LEN];

fn ec_address() -> Address {
    keystore::get_validator_address(&keystore::load_private_key_from_hex(&"07".repeat(32)).unwrap())
}

fn pq_key() -> &'static lean_sphincs::LeanSphincsExpandedSecretKey {
    static KEY: std::sync::OnceLock<lean_sphincs::LeanSphincsExpandedSecretKey> =
        std::sync::OnceLock::new();
    KEY.get_or_init(|| lean_sphincs::LeanSphincsExpandedSecretKey::new(&SEED))
}

fn proof(pq: bool) -> Frame {
    let (target, key, length) = if pq {
        (
            LEANSPHINCS_VERIFIER,
            pq_key().public_key().to_bytes().to_vec(),
            LEANSPHINCS_SIGNATURE_LENGTH,
        )
    } else {
        (SECP256K1_VERIFIER, ec_address().into_word().to_vec(), SECP256K1_SIGNATURE_LENGTH)
    };
    let width = u8::try_from(key.len()).unwrap();
    let mut claim = vec![width, width];
    claim.extend_from_slice(&key);
    // Zero message selects the signing hash. It includes the claim and witness length.
    claim.resize(2 + key.len() * 2 + length, 0);
    Frame {
        mode: FrameMode::Proof,
        target: target.into(),
        data: claim.into(),
        limits: FrameLimits { execution: PROOF_GAS, state: 0 },
        ..Default::default()
    }
}

pub(super) fn sign(mut tx: TxEip8141) -> TxEip8141 {
    let digest = tx.signing_hash_40();
    let hash = tx.signature_hash();
    for frame in tx.frames.iter_mut().take_while(|f| f.mode.is_proof()) {
        let mut data = frame.data.to_vec();
        let witness = &mut data[frame.proof().unwrap().encoded.len()..];
        if frame.resolved_target(tx.sender) == LEANSPHINCS_VERIFIER {
            witness.copy_from_slice(&pq_key().sign(&digest).to_bytes());
        } else {
            let key = keystore::load_private_key_from_hex(&"07".repeat(32)).unwrap();
            let (signature, recovery) = key.sign_prehash_recoverable(hash.as_slice()).unwrap();
            witness[0] = recovery.to_byte();
            witness[1..].copy_from_slice(&signature.to_bytes());
        }
        frame.data = data.into();
    }
    assert_eq!(tx.signing_hash_40(), digest);
    tx
}

pub(super) fn transfer(sender: Address) -> TxEip8141 {
    let mut tx = TxEip8141 {
        chain_id: CHAIN_ID,
        sender,
        nonce_keys: Some(vec![]),
        frames: vec![
            proof(sender == PQ),
            Frame {
                mode: FrameMode::Verify,
                target: sender.into(),
                flags: 3,
                limits: FrameLimits { execution: 100_000, state: 300_000 },
                ..Default::default()
            },
            Frame {
                mode: FrameMode::Sender,
                target: RECIPIENT.into(),
                value: U256::from(VALUE),
                limits: FrameLimits { execution: 100_000, state: 300_000 },
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    tx.fees.max_priority_fee_per_gas = U256::from(PRICE);
    tx.fees.max_fee = U256::from(10_000_000);
    tx
}

// Native SET_KEY storage format: verifier, key length, key, zero padding.
// Both public keys fit in two slots. Provisioning is outside the measured block.
fn keyed_account(pq: bool) -> serde_json::Value {
    let frame = proof(pq);
    let key = frame.proof().unwrap().key;
    let mut words = [0u8; 64];
    words[..20].copy_from_slice(frame.target_address().unwrap().as_slice());
    words[20] = u8::try_from(key.len()).unwrap();
    words[21..21 + key.len()].copy_from_slice(key);
    json!({
        "balance": format!("0x{BALANCE:x}"),
        "code": format!("0xef0101{}", hex::encode(DEFAULT_ACCOUNT)),
        "storage": {
            (B256::from(DEFAULT_ACCOUNT_KEY_SLOT).to_string()): hex::encode_prefixed(&words[..32]),
            (B256::from(DEFAULT_ACCOUNT_KEY_SLOT + U256::ONE).to_string()): hex::encode_prefixed(&words[32..]),
        }
    })
}

pub(super) fn local_genesis(keyed: bool) -> String {
    let key = B256::repeat_byte(9);
    let validator = keystore::get_validator_address(
        &keystore::load_private_key_from_hex(&hex::encode(key)).unwrap(),
    );
    let sender = ec_address();
    let mut genesis = json!({
        "config": {
            "chainId": CHAIN_ID,
            "parlia": {},
            "londonBlock": 0,
            "keplerTime": 0,
            "experimentalFrameTime": 6,
        },
        "gasLimit": "0x2625a00",
        "timestamp": "0x0",
        "baseFeePerGas": "0x0",
        "extraData": format!("0x{}{}{}", "00".repeat(32), hex::encode(validator), "00".repeat(65)),
        "alloc": {
            (validator.to_string()): {"balance": "0x21e19e0c9bab2400000"},
            (sender.to_string()): {"balance": format!("0x{BALANCE:x}")},
        }
    });
    if keyed {
        genesis["alloc"][EC.to_string()] = keyed_account(false);
        genesis["alloc"][PQ.to_string()] = keyed_account(true);
    }
    genesis.to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum Case {
    Eoa,
    Ecdsa,
    Lean,
    MinEcdsa,
    MinLean,
    Sponsored,
    Failed,
    Atomic,
    Mixed,
}

impl Case {
    pub(super) fn senders(self) -> Vec<Address> {
        match self {
            Self::Eoa => vec![ec_address()],
            Self::Ecdsa | Self::MinEcdsa => vec![EC],
            Self::Mixed => vec![EC, PQ],
            _ => vec![PQ],
        }
    }

    pub(super) fn payer(self, sender: Address) -> Address {
        if self == Self::Sponsored {
            ec_address()
        } else {
            sender
        }
    }

    pub(super) fn failed(self) -> bool {
        matches!(self, Self::Failed | Self::Atomic)
    }

    pub(super) fn proof_gas(self) -> u64 {
        // Native verifier cost plus the 100 gas frame-entry charge.
        match self {
            Self::MinEcdsa => 3_100,
            Self::MinLean => 23_600,
            Self::Eoa => 20_000, // Preserve the original Phase 4B.3 vector.
            _ => PROOF_GAS,
        }
    }

    pub(super) fn signed(self, sender: Address) -> TxEip8141 {
        let mut tx = transfer(sender);
        tx.frames[0].limits.execution = self.proof_gas();
        match self {
            Self::Sponsored => {
                let mut pay = tx.frames[1].clone();
                pay.target = self.payer(sender).into();
                pay.flags = 1;
                tx.frames[1].flags = 2;
                tx.frames.insert(1, proof(false));
                tx.frames.insert(3, pay);
            }
            Self::Failed | Self::Atomic => {
                if self == Self::Atomic {
                    tx.frames.push(tx.frames[2].clone());
                    tx.frames[2].flags = alloy_eips::eip8141::ATOMIC_BATCH_FLAG;
                }
                // Insufficient value after payment. In a linked pair the first transfer
                // succeeds, then its balance change, state gas and log must roll back.
                tx.frames.last_mut().unwrap().value = U256::from(BALANCE);
            }
            _ => {}
        }
        sign(tx)
    }
}
