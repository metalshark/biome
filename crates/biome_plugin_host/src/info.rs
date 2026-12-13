use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The plugin information that `get_plugin_info` returns.
///
/// Fields added to dprint's schema 4 after its first release are optional,
/// and unknown fields are ignored, so plugins built for any release of the
/// schema load.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    /// The key of the plugin's section in a dprint configuration, such as
    /// `toml`. Biome uses it as the language name when the plugin has no lint
    /// extension.
    pub config_key: String,
    #[serde(default)]
    pub help_url: String,
    #[serde(default)]
    pub config_schema_url: String,
    #[serde(default)]
    pub update_url: Option<String>,
    /// `None` for plugins built before dprint added the field.
    #[serde(default)]
    pub supports_range_formatting: Option<bool>,
}

/// The files that a configured plugin formats, from `get_config_file_matching`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileMatching {
    /// Extensions without the leading dot, such as `toml`.
    #[serde(default)]
    pub file_extensions: Vec<String>,
    /// Exact file names, such as `Cargo.lock`.
    #[serde(default)]
    pub file_names: Vec<String>,
    /// Whether the plugin formats its files after the plugin whose language
    /// they are, instead of claiming them. Defaults to `false`.
    #[serde(default)]
    pub additive: bool,
}

/// A problem with the configuration of a plugin, from `get_config_diagnostics`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigDiagnostic {
    pub property_name: String,
    pub message: String,
}

/// The line ending a plugin writes, as dprint's global `newLineKind`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NewLineKind {
    Auto,
    Lf,
    Crlf,
    System,
}

/// dprint's global configuration keys. A key is sent only when the user sets
/// the matching Biome setting, so a plugin's own defaults apply otherwise.
#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_tabs: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indent_width: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_line_kind: Option<NewLineKind>,
}

/// The configuration registered with a plugin: its own options and dprint's
/// global keys.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PluginConfig {
    /// The plugin's own options, passed through unchanged.
    pub plugin: Map<String, Value>,
    pub global: GlobalConfig,
}
