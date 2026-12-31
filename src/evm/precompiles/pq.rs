use alloy_primitives::Bytes;
use ml_dsa::{EncodedVerifyingKey, MlDsa65};
use revm::precompile::{
    u64_to_address, Precompile, PrecompileHalt, PrecompileId, PrecompileOutput, PrecompileResult,
};
use slh_dsa::Sha2_128s;
use std::borrow::Cow;

pub(super) const MLDSA65_VERIFY: Precompile = Precompile::new(
    PrecompileId::Custom(Cow::Borrowed("MLDSA65VERIFY")),
    u64_to_address(0x71),
    |input, gas_limit, reservoir| {
        run_verification(input, gas_limit, reservoir, 9_000, verify_ml_dsa_65)
    },
);

pub(super) const SLHDSA_SHA2_128S_VERIFY: Precompile = Precompile::new(
    PrecompileId::Custom(Cow::Borrowed("SLHDSASHA2128SVERIFY")),
    u64_to_address(0x72),
    |input, gas_limit, reservoir| {
        run_verification(input, gas_limit, reservoir, 30_000, verify_slh_dsa_sha2_128s)
    },
);

const MESSAGE_SIZE: usize = 32;
const ML_PUBLIC_KEY_SIZE: usize = 1952;
const ML_SIGNATURE_SIZE: usize = 3309;
const SLH_PUBLIC_KEY_SIZE: usize = 32;
const SLH_SIGNATURE_SIZE: usize = 7856;

const VALID_SIGNATURE: [u8; 32] = {
    let mut word = [0; 32];
    word[31] = 1;
    word
};

fn run_verification(
    input: &[u8],
    gas_limit: u64,
    reservoir: u64,
    gas: u64,
    verify_signature: fn(&[u8]) -> bool,
) -> PrecompileResult {
    if gas_limit < gas {
        return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, reservoir));
    }
    let output = if verify_signature(input) { &VALID_SIGNATURE } else { &[0; 32] };
    Ok(PrecompileOutput::new(gas, Bytes::from_static(output), reservoir))
}

fn verify_ml_dsa_65(input: &[u8]) -> bool {
    const MESSAGE_END: usize = ML_PUBLIC_KEY_SIZE + MESSAGE_SIZE;
    if input.len() != MESSAGE_END + ML_SIGNATURE_SIZE {
        return false;
    }
    let Ok(key) = EncodedVerifyingKey::<MlDsa65>::try_from(&input[..ML_PUBLIC_KEY_SIZE]) else {
        return false;
    };
    let Ok(signature) = ml_dsa::Signature::<MlDsa65>::try_from(&input[MESSAGE_END..]) else {
        return false;
    };
    ml_dsa::VerifyingKey::decode(&key).verify_with_context(
        &input[ML_PUBLIC_KEY_SIZE..MESSAGE_END],
        &[],
        &signature,
    )
}

fn verify_slh_dsa_sha2_128s(input: &[u8]) -> bool {
    const MESSAGE_END: usize = SLH_PUBLIC_KEY_SIZE + MESSAGE_SIZE;
    if input.len() != MESSAGE_END + SLH_SIGNATURE_SIZE {
        return false;
    }
    let Ok(key) = slh_dsa::VerifyingKey::<Sha2_128s>::try_from(&input[..SLH_PUBLIC_KEY_SIZE])
    else {
        return false;
    };
    let Ok(signature) = slh_dsa::Signature::<Sha2_128s>::try_from(&input[MESSAGE_END..]) else {
        return false;
    };
    key.try_verify_with_context(&input[SLH_PUBLIC_KEY_SIZE..MESSAGE_END], &[], &signature).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ml_dsa::{Keypair, Signer};
    use serde::Deserialize;

    /// One case in go-bsc's precompile test vector format.
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Vector {
        input: Bytes,
        expected: Bytes,
        gas: u64,
        name: String,
    }

    fn assert_vectors(precompile: Precompile, json: &str, count: usize) {
        let vectors: Vec<Vector> = serde_json::from_str(json).expect("valid vectors");
        assert_eq!(vectors.len(), count);
        let failed: Vec<_> = vectors
            .into_iter()
            .filter(|vector| {
                precompile.execute(&vector.input, vector.gas, 0).unwrap() !=
                    PrecompileOutput::new(vector.gas, vector.expected.clone(), 0)
            })
            .map(|vector| vector.name)
            .collect();
        assert!(failed.is_empty(), "{} failed: {failed:#?}", failed.len());
    }

    #[test]
    fn ml_dsa_65_known_answers() {
        // C2SP Wycheproof 20b256949e, testvectors_v1/mldsa_65_verify_test.json: the cases with a
        // 32-byte message and an empty context, plus three wrong input lengths.
        assert_vectors(MLDSA65_VERIFY, include_str!("testdata/mlDSA65Verify.json"), 56);
    }

    #[test]
    fn slh_dsa_sha2_128s_known_answers() {
        // Signed and checked with OpenSSL 3.5.9, plus three wrong input lengths.
        assert_vectors(
            SLHDSA_SHA2_128S_VERIFY,
            include_str!("testdata/slhDSASHA2128sVerify.json"),
            13,
        );
    }

    #[test]
    fn hooke_verifies_signatures_at_fixed_gas() {
        let message = [0x42; MESSAGE_SIZE];
        let ml_key = ml_dsa::SigningKey::<MlDsa65>::from_seed(&rand::random::<[u8; 32]>().into());
        let ml_sig = ml_key.sign(&message);
        let ml_input =
            [ml_key.verifying_key().encode().as_slice(), &message, ml_sig.encode().as_slice()]
                .concat();

        let slh_key = slh_dsa::SigningKey::<Sha2_128s>::slh_keygen_internal(
            &rand::random::<[u8; 16]>(),
            &rand::random::<[u8; 16]>(),
            &rand::random::<[u8; 16]>(),
        );
        let slh_sig = slh_key.try_sign_with_context(&message, &[], None).unwrap();
        let slh_input = [
            slh_key.verifying_key().to_bytes().as_slice(),
            &message,
            slh_sig.to_bytes().as_slice(),
        ]
        .concat();

        const RESERVOIR: u64 = 123;
        let mut success = [0; 32];
        success[31] = 1;
        for (precompile, gas, key_size, input) in [
            (MLDSA65_VERIFY, 9_000, ML_PUBLIC_KEY_SIZE, ml_input),
            (SLHDSA_SHA2_128S_VERIFY, 30_000, SLH_PUBLIC_KEY_SIZE, slh_input),
        ] {
            assert_eq!(
                precompile.execute(&input, gas, RESERVOIR).unwrap(),
                PrecompileOutput::new(gas, Bytes::copy_from_slice(&success), RESERVOIR)
            );

            let mut trailing = input.clone();
            trailing.push(0);
            let mut wrong_message = input.clone();
            wrong_message[key_size] ^= 1;
            for invalid in [&[][..], &input[..input.len() - 1], &trailing, &wrong_message] {
                assert_eq!(
                    precompile.execute(invalid, gas, RESERVOIR).unwrap(),
                    PrecompileOutput::new(gas, Bytes::from_static(&[0; 32]), RESERVOIR)
                );
            }
            assert_eq!(
                precompile.execute(&[], gas - 1, RESERVOIR).unwrap(),
                PrecompileOutput::halt(PrecompileHalt::OutOfGas, RESERVOIR)
            );
        }
    }
}
