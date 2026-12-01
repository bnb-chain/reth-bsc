//! BSC-specific MEV settings in the node's reth.toml.
use alloy_primitives::Address;
use eyre::{Result, WrapErr};
use reth_bsc::chainspec::BscChainSpec;
use reth_bsc::node::miner::{
    builder_registry::{validate_report_url, RegistryConfig},
    MiningConfig,
};
use reth_config::PruneConfig;
use reth_node_builder::NodeConfig;
use serde::Deserialize;
use std::{
    env::VarError,
    fs,
    io::{ErrorKind, Write},
    path::Path,
    time::Duration,
};
use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item};

#[derive(Deserialize)]
struct Settings {
    mev: Option<Mev>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Mev {
    /// Empty by default. Set only when a trusted sentry checks all incoming bids.
    sentry_url: String,
    builder_registry: BuilderRegistry,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct BuilderRegistry {
    enabled: bool,
    contract_address: Option<Address>,
    poll_interval: Option<String>,
}

pub(super) fn load(
    node: &mut NodeConfig<BscChainSpec>,
    mining: &mut MiningConfig,
) -> Result<Option<NamedTempFile>> {
    let path = node.config.clone().unwrap_or_else(|| node.datadir().config());
    let file = load_with_env(&path, node.prune_config(), mining, |key| std::env::var(key))
        .wrap_err_with(|| format!("Loading MEV settings from {}", path.display()))?;
    if let Some(file) = &file {
        node.config = Some(file.path().to_owned());
    }
    Ok(file)
}

fn load_with_env(
    path: &Path,
    prune: Option<PruneConfig>,
    mining: &mut MiningConfig,
    env: impl Fn(&str) -> std::result::Result<String, VarError>,
) -> Result<Option<NamedTempFile>> {
    let mut doc = match fs::read_to_string(path) {
        Ok(text) => text.parse::<DocumentMut>()?,
        Err(err) if err.kind() == ErrorKind::NotFound => DocumentMut::new(),
        Err(err) => return Err(err.into()),
    };
    let settings: Settings = toml_edit::de::from_document(doc.clone())?;
    let mev = settings.mev.unwrap_or_default();
    let mut registry = mev.builder_registry;
    let get = |key| match env(key) {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(err) => Err(eyre::eyre!("{key}: {err}")),
    };
    if let Some(value) = get("BSC_BUILDER_REGISTRY_ENABLED")? {
        registry.enabled = value.parse().wrap_err("invalid BSC_BUILDER_REGISTRY_ENABLED")?;
    }
    if let Some(value) = get("BSC_BUILDER_REGISTRY_CONTRACT_ADDRESS")? {
        registry.contract_address =
            Some(value.parse().wrap_err("invalid BSC_BUILDER_REGISTRY_CONTRACT_ADDRESS")?);
    }
    let interval = get("BSC_BUILDER_REGISTRY_POLL_INTERVAL")?.or(registry.poll_interval.take());
    let interval = interval
        .as_deref()
        .map(humantime::parse_duration)
        .transpose()
        .wrap_err("invalid builder registry poll interval")?
        .unwrap_or(Duration::ZERO);
    mining.builder_registry = registry
        .enabled
        .then(|| RegistryConfig::new(registry.contract_address.unwrap_or_default(), interval))
        .transpose()?;
    let url = get("BSC_MEV_SENTRY_URL")?.unwrap_or(mev.sentry_url);
    mining.mev_sentry_url = if url.is_empty() {
        None
    } else {
        validate_report_url(&url).wrap_err("invalid MEV sentry URL")?;
        Some(url)
    };
    if doc.contains_key("mev") {
        preserve_mev_on_prune_save(path, &mut doc, prune)
    } else {
        Ok(None)
    }
}

// Reth's pruning migration writes a typed Config which drops extension tables.
// Merge the effective pruning settings before the launcher reads the file.
fn preserve_mev_on_prune_save(
    path: &Path,
    doc: &mut DocumentMut,
    cli: Option<PruneConfig>,
) -> Result<Option<NamedTempFile>> {
    let base: reth_config::Config = toml_edit::de::from_document(doc.clone())?;
    let mut effective = base.prune.clone();
    effective.segments.migrate();
    let effective = cli.unwrap_or(effective);
    if effective != base.prune {
        doc["prune"] = Item::Table(toml_edit::ser::to_document(&effective)?.into_table());
        let target = path.canonicalize()?;
        let mut tmp = NamedTempFile::new_in(target.parent().expect("config file has a parent"))?;
        tmp.write_all(doc.to_string().as_bytes())?;
        tmp.as_file().set_permissions(fs::metadata(&target)?.permissions())?;
        tmp.as_file().sync_all()?;
        tmp.persist(target)?;
    }
    // Explicit legacy receipt-pruning flags trigger a rewrite on every launch,
    // even if the saved settings match. Give reth a private copy in this case.
    if effective.segments.clone().migrate() {
        let mut tmp = tempfile::Builder::new().suffix(".toml").tempfile()?;
        tmp.write_all(doc.to_string().as_bytes())?;
        return Ok(Some(tmp));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_node_builder::LaunchContext;

    const SETTINGS: &str = r#"# validator settings
[mev]
sentry_url = "https://sentry.example.org"
[mev.builder_registry]
enabled = true
contract_address = "0x0000000000000000000000000000000000001234"
poll_interval = "2s"
"#;

    #[test]
    fn file_settings_and_environment_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("validator.toml");
        let mut mining = MiningConfig::default();
        load_with_env(&path, None, &mut mining, |_| Err(VarError::NotPresent)).unwrap();
        assert!(mining.builder_registry.is_none());
        assert!(mining.mev_sentry_url.is_none());
        assert!(!path.exists());

        fs::write(&path, SETTINGS).unwrap();
        let address = Address::with_last_byte(0x34);
        let file_address: Address = "0x0000000000000000000000000000000000001234".parse().unwrap();
        load_with_env(&path, None, &mut mining, |_| Err(VarError::NotPresent)).unwrap();
        assert_eq!(
            mining.builder_registry,
            Some(RegistryConfig::new(file_address, Duration::from_secs(2)).unwrap())
        );

        assert_eq!(mining.mev_sentry_url.as_deref(), Some("https://sentry.example.org"));
        load_with_env(&path, None, &mut mining, |key| match key {
            "BSC_MEV_SENTRY_URL" => Ok(String::new()),
            "BSC_BUILDER_REGISTRY_CONTRACT_ADDRESS" => Ok(address.to_string()),
            "BSC_BUILDER_REGISTRY_POLL_INTERVAL" => Ok("500ms".into()),
            _ => Err(VarError::NotPresent),
        })
        .unwrap();
        assert_eq!(
            mining.builder_registry,
            Some(RegistryConfig::new(address, Duration::from_millis(500)).unwrap())
        );
        assert!(mining.mev_sentry_url.is_none());
        load_with_env(&path, None, &mut mining, |key| match key {
            "BSC_BUILDER_REGISTRY_ENABLED" => Ok("false".into()),
            _ => Err(VarError::NotPresent),
        })
        .unwrap();
        assert!(mining.builder_registry.is_none());
        assert_eq!(fs::read_to_string(path).unwrap(), SETTINGS);
    }

    #[tokio::test]
    async fn reth_pruning_save_preserves_mev_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.toml");
        fs::write(&path, SETTINGS).unwrap();
        let mut node = NodeConfig::new(reth_chainspec::MAINNET.clone());
        let launcher = LaunchContext::new(reth_tasks::Runtime::test(), node.datadir());
        let mut mining = MiningConfig::default();
        for legacy in [false, true, true] {
            node.pruning.block_interval = Some(17);
            node.pruning.receipts_full = legacy;
            let prune = node.prune_config();
            let private =
                load_with_env(&path, prune.clone(), &mut mining, |_| Err(VarError::NotPresent))
                    .unwrap();
            node.config = Some(private.as_ref().map_or(path.as_path(), |f| f.path()).to_owned());
            assert_eq!(launcher.load_toml_config(&node).unwrap().prune, prune.unwrap());
            let saved = fs::read_to_string(&path).unwrap();
            assert!(saved.contains(SETTINGS));
            assert_eq!(reth_config::Config::from_path(&path).unwrap().prune.block_interval, 17);
        }
    }
}
