use super::{
    bsc::bsc_mainnet, bsc_chapel::bsc_testnet, bsc_rialto::bsc_qanet, local::bsc_local,
    BscChainSpec,
};
use crate::hardforks::bsc::BscHardfork;
use alloy_genesis::Genesis;
use reth_chainspec::{ChainSpec, ForkCondition};
use reth_cli::chainspec::ChainSpecParser;
use reth_ethereum_forks::EthereumHardfork;
use serde_json::Value;
use std::{path::Path, sync::Arc};

/// Bsc chain specification parser.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct BscChainSpecParser;

impl ChainSpecParser for BscChainSpecParser {
    type ChainSpec = BscChainSpec;

    const SUPPORTED_CHAINS: &'static [&'static str] = &["bsc", "bsc-testnet", "bsc-qanet", "local"];

    fn parse(s: &str) -> eyre::Result<Arc<Self::ChainSpec>> {
        chain_value_parser(s)
    }
}

/// Clap value parser for [`BscChainSpec`]s.
///
/// The value parser matches either a known chain, the path
/// to a json file, or a json formatted string in-memory. The json needs to be a Genesis struct.
pub fn chain_value_parser(s: &str) -> eyre::Result<Arc<BscChainSpec>> {
    match s {
        "bsc" => Ok(Arc::new(BscChainSpec { inner: bsc_mainnet() })),
        "bsc-testnet" => Ok(Arc::new(BscChainSpec { inner: bsc_testnet() })),
        "bsc-qanet" => Ok(Arc::new(BscChainSpec { inner: bsc_qanet() })),
        "local" => Ok(Arc::new(BscChainSpec { inner: bsc_local() })),
        _ => {
            // Try to parse as file path or JSON string
            if Path::new(s).exists() {
                parse_genesis_file(s)
            } else if s.starts_with('{') {
                parse_genesis_json(s)
            } else {
                Err(eyre::eyre!("Unsupported chain or invalid genesis file: {}", s))
            }
        }
    }
}

/// Parse a genesis.json file and create a BscChainSpec with hard fork information
pub fn parse_genesis_file(path: &str) -> eyre::Result<Arc<BscChainSpec>> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| eyre::eyre!("Failed to read genesis file {}: {}", path, e))?;
    parse_genesis_json(&content)
}

/// Parse genesis JSON string and extract hard fork configuration
pub fn parse_genesis_json(json_str: &str) -> eyre::Result<Arc<BscChainSpec>> {
    let genesis: Genesis = serde_json::from_str(json_str)
        .map_err(|e| eyre::eyre!("Failed to parse genesis JSON: {}", e))?;

    let value: Value = serde_json::from_str(json_str)
        .map_err(|e| eyre::eyre!("Failed to parse genesis JSON as Value: {}", e))?;

    let mut chain_spec = ChainSpec::builder()
        .chain(genesis.config.chain_id.into())
        .genesis(genesis)
        .with_fork(EthereumHardfork::Frontier, ForkCondition::Block(0))
        .with_fork(EthereumHardfork::Homestead, ForkCondition::Block(0))
        .with_fork(EthereumHardfork::Tangerine, ForkCondition::Block(0))
        .with_fork(EthereumHardfork::SpuriousDragon, ForkCondition::Block(0))
        .with_fork(EthereumHardfork::Byzantium, ForkCondition::Block(0))
        .with_fork(EthereumHardfork::Constantinople, ForkCondition::Block(0))
        .with_fork(EthereumHardfork::Petersburg, ForkCondition::Block(0))
        .with_fork(EthereumHardfork::Istanbul, ForkCondition::Block(0))
        .with_fork(EthereumHardfork::MuirGlacier, ForkCondition::Block(0));

    // Extract and add hard fork configuration from the genesis config
    if let Some(config) = value.get("config") {
        chain_spec = add_hardforks_to_chainspec(chain_spec, config)?;
    } else {
        // Add local development hardforks - just add Bohr at block 0 for development
        chain_spec = chain_spec.with_fork(BscHardfork::Bohr, ForkCondition::Block(0));
    }

    let chain_spec = chain_spec.build();
    Ok(Arc::new(BscChainSpec { inner: chain_spec }))
}

/// Add hard forks from genesis config to chain spec builder
fn add_hardforks_to_chainspec(
    mut chain_spec: reth_chainspec::ChainSpecBuilder,
    config: &Value,
) -> eyre::Result<reth_chainspec::ChainSpecBuilder> {
    // Handle BSC-specific hard forks with timestamps
    if let Some(ramanujan_block) = config.get("ramanujanBlock").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::Ramanujan, ForkCondition::Block(ramanujan_block));
    }

    if let Some(niels_block) = config.get("nielsBlock").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Niels, ForkCondition::Block(niels_block));
    }

    if let Some(mirror_sync_block) = config.get("mirrorSyncBlock").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::MirrorSync, ForkCondition::Block(mirror_sync_block));
    }

    if let Some(bruno_block) = config.get("brunoBlock").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Bruno, ForkCondition::Block(bruno_block));
    }

    if let Some(euler_block) = config.get("eulerBlock").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Euler, ForkCondition::Block(euler_block));
    }

    if let Some(nano_block) = config.get("nanoBlock").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Nano, ForkCondition::Block(nano_block));
    }

    if let Some(moran_block) = config.get("moranBlock").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Moran, ForkCondition::Block(moran_block));
    }

    if let Some(gibbs_block) = config.get("gibbsBlock").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Gibbs, ForkCondition::Block(gibbs_block));
    }

    if let Some(planck_block) = config.get("planckBlock").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Planck, ForkCondition::Block(planck_block));
    }

    if let Some(luban_block) = config.get("lubanBlock").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Luban, ForkCondition::Block(luban_block));
    }

    if let Some(plato_block) = config.get("platoBlock").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Plato, ForkCondition::Block(plato_block));
    }

    if let Some(hertz_block) = config.get("hertzBlock").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Hertz, ForkCondition::Block(hertz_block));
    }

    if let Some(hertz_fix_block) = config.get("hertzfixBlock").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::HertzFix, ForkCondition::Block(hertz_fix_block));
    }

    // Handle block-based forks from geth genesis format
    if let Some(berlin_block) = config.get("berlinBlock").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(EthereumHardfork::Berlin, ForkCondition::Block(berlin_block));
    }

    if let Some(london_block) = config.get("londonBlock").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(EthereumHardfork::London, ForkCondition::Block(london_block));
    }

    // Handle timestamp-based forks
    if let Some(shanghai_time) = config.get("shanghaiTime").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec
            .with_fork(EthereumHardfork::Shanghai, ForkCondition::Timestamp(shanghai_time));
    }

    if let Some(kepler_time) = config.get("keplerTime").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::Kepler, ForkCondition::Timestamp(kepler_time));
    }

    if let Some(feynman_time) = config.get("feynmanTime").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::Feynman, ForkCondition::Timestamp(feynman_time));
    }

    if let Some(feynman_fix_time) = config.get("feynmanFixTime").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec
            .with_fork(BscHardfork::FeynmanFix, ForkCondition::Timestamp(feynman_fix_time));
    }

    if let Some(cancun_time) = config.get("cancunTime").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(EthereumHardfork::Cancun, ForkCondition::Timestamp(cancun_time));
        chain_spec =
            chain_spec.with_fork(BscHardfork::Cancun, ForkCondition::Timestamp(cancun_time));
    }

    if let Some(haber_time) = config.get("haberTime").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Haber, ForkCondition::Timestamp(haber_time));
    }

    if let Some(haber_fix_time) = config.get("haberFixTime").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::HaberFix, ForkCondition::Timestamp(haber_fix_time));
    }

    if let Some(bohr_time) = config.get("bohrTime").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Bohr, ForkCondition::Timestamp(bohr_time));
    }

    if let Some(tycho_time) = config.get("tychoTime").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Tycho, ForkCondition::Timestamp(tycho_time));
    }

    if let Some(prague_time) = config.get("pragueTime").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(EthereumHardfork::Prague, ForkCondition::Timestamp(prague_time));
    }

    if let Some(osaka_time) = config.get("osakaTime").and_then(|v| v.as_u64()) {
        // Only register BscHardfork::Osaka here. EthereumHardfork::Osaka is blocked in
        // BscChainSpec::ethereum_fork_activation() to prevent EIP-7594 sidecar conversion.
        // Note: BscHardfork::Osaka and EthereumHardfork::Osaka share the same name() = "Osaka",
        // so the ChainHardforks map key collision is handled at the trait level.
        chain_spec = chain_spec.with_fork(BscHardfork::Osaka, ForkCondition::Timestamp(osaka_time));
    }

    if let Some(pascal_time) = config.get("pascalTime").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::Pascal, ForkCondition::Timestamp(pascal_time));
    }

    if let Some(lorentz_time) = config.get("lorentzTime").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::Lorentz, ForkCondition::Timestamp(lorentz_time));
    }

    if let Some(maxwell_time) = config.get("maxwellTime").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::Maxwell, ForkCondition::Timestamp(maxwell_time));
    }

    if let Some(fermi_time) = config.get("fermiTime").and_then(|v| v.as_u64()) {
        chain_spec = chain_spec.with_fork(BscHardfork::Fermi, ForkCondition::Timestamp(fermi_time));
    }

    if let Some(mendel_time) = config.get("mendelTime").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::Mendel, ForkCondition::Timestamp(mendel_time));
    }

    if let Some(pasteur_time) = config.get("pasteurTime").and_then(|v| v.as_u64()) {
        chain_spec =
            chain_spec.with_fork(BscHardfork::Pasteur, ForkCondition::Timestamp(pasteur_time));
    }

    let jenner_time = config.get("jennerTime").and_then(Value::as_u64);
    if let Some(jenner_time) = jenner_time {
        chain_spec =
            chain_spec.with_fork(BscHardfork::Jenner, ForkCondition::Timestamp(jenner_time));
    }

    if let Some(hooke_time) = config.get("hookeTime").filter(|value| !value.is_null()) {
        let hooke_time =
            hooke_time.as_u64().ok_or_else(|| eyre::eyre!("hookeTime must be a u64 timestamp"))?;
        eyre::ensure!(
            config.get("parlia").is_some_and(Value::is_object),
            "hookeTime is only supported on BSC chains"
        );
        eyre::ensure!(
            jenner_time.is_some_and(|jenner| jenner < hooke_time),
            "hookeTime must be after jennerTime"
        );
        chain_spec = chain_spec.with_fork(BscHardfork::Hooke, ForkCondition::Timestamp(hooke_time));
    }

    if let Some(value) = config.get("bep732Time") {
        let timestamp = value
            .as_u64()
            .ok_or_else(|| eyre::eyre!("bep732Time must be an unsigned timestamp"))?;
        for prerequisite in ["jennerTime", "pragueTime", "bohrTime"] {
            eyre::ensure!(
                config
                    .get(prerequisite)
                    .and_then(|v| v.as_u64())
                    .is_some_and(|time| time <= timestamp),
                "bep732Time requires {prerequisite} at or before activation"
            );
        }
        chain_spec = chain_spec.with_fork(BscHardfork::Bep732, ForkCondition::Timestamp(timestamp));
    }

    Ok(chain_spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardforks::BscHardforks;

    fn genesis_json(config_extra: &str) -> String {
        format!(
            r#"{{
                "config": {{
                    "chainId": 714,
                    "ramanujanBlock": 0,
                    "nielsBlock": 0,
                    "berlinBlock": 0,
                    "londonBlock": 0,
                    "shanghaiTime": 0,
                    "keplerTime": 0,
                    "cancunTime": 0,
                    "pasteurTime": 1785920400{config_extra}
                }},
                "difficulty": "0x1",
                "gasLimit": "0x2625a00",
                "alloc": {{}}
            }}"#
        )
    }

    #[test]
    fn bep732_activation_is_explicit_and_requires_prior_forks() {
        let spec = parse_genesis_json(&genesis_json(
            r#", "bohrTime": 0, "pragueTime": 0, "jennerTime": 0, "bep732Time": 100"#,
        ))
        .unwrap();
        assert!(!spec.is_bep732_active_at_timestamp(1, 99));
        assert!(spec.is_bep732_active_at_timestamp(1, 100));
        assert!(!parse_genesis_json(&genesis_json(""))
            .unwrap()
            .is_bep732_active_at_timestamp(1, u64::MAX));
        for chain in BscChainSpecParser::SUPPORTED_CHAINS {
            assert!(!chain_value_parser(chain).unwrap().is_bep732_active_at_timestamp(1, u64::MAX));
        }
        let err = parse_genesis_json(&genesis_json(r#", "bep732Time": "100""#)).unwrap_err();
        assert_eq!(err.to_string(), "bep732Time must be an unsigned timestamp");
        for prerequisite in ["jennerTime", "pragueTime", "bohrTime"] {
            let mut config =
                serde_json::json!({"jennerTime":0,"pragueTime":0,"bohrTime":0,"bep732Time":100});
            config[prerequisite] = serde_json::json!(101);
            let extra = config
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| format!(", \"{k}\": {v}"))
                .collect::<String>();
            assert_eq!(
                parse_genesis_json(&genesis_json(&extra)).unwrap_err().to_string(),
                format!("bep732Time requires {prerequisite} at or before activation")
            );
        }
    }

    #[test]
    fn named_chains_use_bsc_prune_delete_limit() {
        use reth_chainspec::EthChainSpec;
        for chain in BscChainSpecParser::SUPPORTED_CHAINS {
            let spec = chain_value_parser(chain).unwrap();
            assert_eq!(
                spec.prune_delete_limit(),
                crate::chainspec::BSC_PRUNE_DELETE_LIMIT,
                "{chain}"
            );
        }
    }

    #[test]
    fn test_parse_jenner_time_from_genesis() {
        // `jennerTime` in the genesis config activates Jenner at that timestamp
        // (the geth genesis key introduced by BEP-706, mirroring go-bsc's
        // `JennerTime *uint64` json tag `jennerTime,omitempty`).
        let jenner_time = 1_790_000_000u64;
        let spec = parse_genesis_json(&genesis_json(&format!(r#", "jennerTime": {jenner_time}"#)))
            .expect("genesis with jennerTime should parse");

        assert_eq!(
            spec.inner.hardforks.fork(BscHardfork::Jenner),
            ForkCondition::Timestamp(jenner_time)
        );
        assert!(!spec.is_jenner_active_at_timestamp(1, jenner_time - 1));
        assert!(spec.is_jenner_active_at_timestamp(1, jenner_time));
        // Coexists with the adjacent fork key: Pasteur keeps its own activation.
        assert_eq!(
            spec.inner.hardforks.fork(BscHardfork::Pasteur),
            ForkCondition::Timestamp(1_785_920_400)
        );
    }

    #[test]
    fn hooke_and_bep732_activate_independently() {
        use crate::node::evm::config::revm_spec_by_timestamp_and_block_number;
        use BscHardfork::{Bep732, Hooke, HookeBep732, Jenner};

        for (hooke, bep732, at_first_fork) in
            [(100, 200, Hooke), (200, 100, Bep732), (100, 100, HookeBep732)]
        {
            let spec = parse_genesis_json(&genesis_json(&format!(
                r#", "parlia": {{}}, "bohrTime": 0, "pragueTime": 0, "jennerTime": 0, "hookeTime": {hooke}, "bep732Time": {bep732}"#
            ))).unwrap();
            for (timestamp, expected) in [(99, Jenner), (100, at_first_fork), (200, HookeBep732)] {
                let active = revm_spec_by_timestamp_and_block_number(spec.clone(), timestamp, 1);
                assert_eq!(active, expected);
                assert_eq!(active.is_bep732(), timestamp >= bep732);
            }
        }
    }

    #[test]
    fn hooke_config_and_activation() {
        use crate::node::evm::config::revm_spec_by_timestamp_and_block_number;

        const ACTIVATION: u64 = 1_790_000_010;
        let mut genesis: Value = serde_json::from_str(&genesis_json(
            r#", "parlia": {}, "jennerTime": 1790000000, "hookeTime": 1790000010"#,
        ))
        .unwrap();
        genesis["config"]["londonBlock"] = 2.into();
        let spec = parse_genesis_json(&genesis.to_string()).unwrap();
        assert!(!spec.is_hooke_active_at_timestamp(1, ACTIVATION));
        assert_eq!(
            revm_spec_by_timestamp_and_block_number(spec.clone(), ACTIVATION - 1, 2),
            BscHardfork::Jenner
        );
        assert_eq!(
            revm_spec_by_timestamp_and_block_number(spec, ACTIVATION, 2),
            BscHardfork::Hooke
        );

        for extra in [
            r#", "parlia": {}, "hookeTime": 1790000010"#,
            r#", "parlia": {}, "jennerTime": 1790000010, "hookeTime": 1790000010"#,
            r#", "parlia": {}, "jennerTime": 1790000011, "hookeTime": 1790000010"#,
            r#", "parlia": {}, "jennerTime": 1790000000, "hookeTime": "1790000010""#,
            r#", "jennerTime": 1790000000, "hookeTime": 1790000010"#,
        ] {
            assert!(parse_genesis_json(&genesis_json(extra)).is_err(), "{extra}");
        }

        for chain in BscChainSpecParser::SUPPORTED_CHAINS {
            let spec = chain_value_parser(chain).unwrap();
            let expected = match *chain {
                "bsc-testnet" => ForkCondition::Timestamp(1797834600),
                _ => ForkCondition::Never,
            };
            assert_eq!(spec.bsc_fork_activation(BscHardfork::Hooke), expected, "{chain}");
        }
        let spec = parse_genesis_json(&genesis_json(r#", "hookeTime": null"#)).unwrap();
        assert_eq!(spec.bsc_fork_activation(BscHardfork::Hooke), ForkCondition::Never);
    }

    #[test]
    fn test_jenner_absent_from_genesis_stays_unscheduled() {
        // Without the key, Jenner must not activate — matching every other
        // unscheduled fork and go-bsc's `nil` semantics.
        let spec = parse_genesis_json(&genesis_json("")).expect("genesis should parse");
        assert_eq!(spec.inner.hardforks.fork(BscHardfork::Jenner), ForkCondition::Never);
        assert!(!spec.is_jenner_active_at_timestamp(1, u64::MAX));
    }
}
