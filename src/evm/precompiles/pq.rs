use alloy_primitives::Bytes;
use ml_dsa::{EncodedVerifyingKey, MlDsa44};
use revm::precompile::{
    u64_to_address, Precompile, PrecompileHalt, PrecompileId, PrecompileOutput, PrecompileResult,
};
use slh_dsa::Sha2_128s;
use std::borrow::Cow;

pub(super) const MLDSA44_VERIFY: Precompile = Precompile::new(
    PrecompileId::Custom(Cow::Borrowed("MLDSA44VERIFY")),
    u64_to_address(0x71),
    |input, gas_limit, reservoir| {
        run_verification(input, gas_limit, reservoir, 10_000, verify_ml_dsa_44)
    },
);

pub(super) const SLHDSA_SHA2_128S_VERIFY: Precompile = Precompile::new(
    PrecompileId::Custom(Cow::Borrowed("SLHDSASHA2128SVERIFY")),
    u64_to_address(0x72),
    |input, gas_limit, reservoir| {
        run_verification(input, gas_limit, reservoir, 60_000, verify_slh_dsa_sha2_128s)
    },
);

const MESSAGE_SIZE: usize = 32;
const ML_PUBLIC_KEY_SIZE: usize = 1312;
const ML_SIGNATURE_SIZE: usize = 2420;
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

fn verify_ml_dsa_44(input: &[u8]) -> bool {
    const MESSAGE_END: usize = ML_PUBLIC_KEY_SIZE + MESSAGE_SIZE;
    if input.len() != MESSAGE_END + ML_SIGNATURE_SIZE {
        return false;
    }
    let Ok(key) = EncodedVerifyingKey::<MlDsa44>::try_from(&input[..ML_PUBLIC_KEY_SIZE]) else {
        return false;
    };
    let Ok(signature) = ml_dsa::Signature::<MlDsa44>::try_from(&input[MESSAGE_END..]) else {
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

    #[test]
    fn ptolemy_pq_verifies_signatures_at_fixed_gas() {
        let message = [0x42; MESSAGE_SIZE];
        let ml_key = ml_dsa::SigningKey::<MlDsa44>::from_seed(&rand::random::<[u8; 32]>().into());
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
            (MLDSA44_VERIFY, 10_000, ML_PUBLIC_KEY_SIZE, ml_input),
            (SLHDSA_SHA2_128S_VERIFY, 60_000, SLH_PUBLIC_KEY_SIZE, slh_input),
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
