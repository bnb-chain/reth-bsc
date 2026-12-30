//! Reuse signature results between the BSC miner's prewarm, packing, and rebuilds.

use super::{bls::BLS_SIGNATURE_VALIDATION, tm_secp256k1::TM_SECP256K1_SIGNATURE_RECOVER};
use crate::hardforks::bsc::BscHardfork;
use alloy_primitives::Address;
use reth_engine_tree::tree::precompile_cache::{
    CachedPrecompile, CachedPrecompileMetrics, PrecompileCache,
};
use reth_evm::precompiles::{Precompile, PrecompilesMap};

#[derive(Debug)]
pub(crate) struct MinerSignatureCache {
    entries: [(Address, PrecompileCache<BscHardfork>, CachedPrecompileMetrics); 2],
}

impl Default for MinerSignatureCache {
    fn default() -> Self {
        Self {
            entries: [BLS_SIGNATURE_VALIDATION, TM_SECP256K1_SIGNATURE_RECOVER].map(|precompile| {
                let address = *precompile.address();
                (
                    address,
                    PrecompileCache::default(),
                    // The engine has an independent cache (and size gauge) at this address.
                    CachedPrecompileMetrics::new_with_labels(&[
                        ("address", format!("{address:#x}")),
                        ("source", "miner".to_owned()),
                    ]),
                )
            }),
        }
    }
}

impl MinerSignatureCache {
    pub(crate) fn install(&self, spec: BscHardfork, precompiles: &mut PrecompilesMap) {
        for (address, cache, metrics) in &self.entries {
            let cache = cache.clone();
            let metrics = metrics.clone();
            // map_precompile only wraps addresses already active in this fork.
            precompiles.map_precompile(address, move |precompile| {
                if precompile.supports_caching() {
                    CachedPrecompile::wrap(precompile, cache, spec, Some(metrics))
                } else {
                    precompile
                }
            });
        }
    }
}
