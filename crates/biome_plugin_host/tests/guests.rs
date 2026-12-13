use std::path::PathBuf;

use biome_plugin_host::{ConfiguredPlugin, LanguageRuntime, PluginConfig, RuntimeLimits};

fn guest(file: &str) -> Option<Vec<u8>> {
    let dir = std::env::var_os("BIOME_PLUGIN_TEST_GUESTS")?;
    let path = PathBuf::from(dir).join(file);
    match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(_) => {
            eprintln!("skipped: {} not found", path.display());
            None
        }
    }
}

fn configure(bytes: &[u8], config: PluginConfig) -> ConfiguredPlugin {
    let runtime = LanguageRuntime::new(RuntimeLimits::default()).unwrap();
    let plugin = runtime.load(bytes).unwrap();
    plugin.configure(config).unwrap()
}

#[test]
fn toml_reports_unknown_options() {
    let Some(bytes) = guest("toml.wasm") else {
        return;
    };
    let mut plugin = serde_json::Map::new();
    plugin.insert("noSuchOption".to_string(), true.into());
    let configured = configure(
        &bytes,
        PluginConfig {
            plugin,
            ..PluginConfig::default()
        },
    );
    assert!(!configured.config_diagnostics().is_empty());
}
