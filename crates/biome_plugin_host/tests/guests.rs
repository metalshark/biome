//! Runs published dprint plugins through the host.
//!
//! The modules are not checked in. Set `BIOME_PLUGIN_TEST_GUESTS` to a
//! directory that holds any of `toml.wasm`, `markdown.wasm`, `pretty_yaml.wasm`,
//! `dprint_plugin_4gl.wasm` and `sdk_guest.wasm` (built from
//! `biome-plugin-sdk`'s `tests/guest`); each test skips when its module is
//! missing.

use std::path::PathBuf;

use biome_plugin_host::{
    CallError, ConfiguredPlugin, DebugKind, FormatOutcome, GlobalConfig, LanguageRuntime,
    PluginConfig, RuntimeLimits,
};
use biome_plugin_types::{AnalysisCategory, LintRequest};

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
fn toml_formats() {
    let Some(bytes) = guest("toml.wasm") else {
        return;
    };
    let configured = configure(&bytes, PluginConfig::default());
    assert_eq!(configured.plugin().info().config_key, "toml");
    assert!(configured.plugin().lint_info().is_none());
    assert!(
        configured
            .file_matching()
            .file_extensions
            .iter()
            .any(|extension| extension == "toml")
    );

    let outcome = configured
        .format("Cargo.toml", "a   =   1\n[b]\nc=2\n")
        .unwrap();
    assert_eq!(
        outcome,
        FormatOutcome::Changed("a = 1\n[b]\nc = 2\n".to_string())
    );
    assert_eq!(
        configured.format("Cargo.toml", "a = 1\n").unwrap(),
        FormatOutcome::Unchanged
    );
}

#[test]
fn toml_parse_error_is_a_failure() {
    let Some(bytes) = guest("toml.wasm") else {
        return;
    };
    let configured = configure(&bytes, PluginConfig::default());
    let result = configured.format("a.toml", "a = = 1\n");
    assert!(matches!(result, Err(CallError::Failure(_))), "{result:?}");
    // The instance survives an ordinary failure.
    assert!(configured.format("a.toml", "a = 1\n").is_ok());
}

#[test]
fn toml_honours_global_indent() {
    let Some(bytes) = guest("toml.wasm") else {
        return;
    };
    let config = PluginConfig {
        global: GlobalConfig {
            indent_width: Some(4),
            ..GlobalConfig::default()
        },
        ..PluginConfig::default()
    };
    let configured = configure(&bytes, config);
    assert!(configured.config_diagnostics().is_empty());
    let outcome = configured.format("a.toml", "a = [\n1,\n2,\n]\n").unwrap();
    let FormatOutcome::Changed(text) = outcome else {
        panic!("expected a change")
    };
    assert!(text.contains("\n    1,"), "{text}");
}

#[test]
fn toml_honours_an_override_indent() {
    let Some(bytes) = guest("toml.wasm") else {
        return;
    };
    let configured = configure(&bytes, PluginConfig::default());
    let overrides = serde_json::json!({ "indentWidth": 4 });
    let outcome = configured
        .format_with_overrides(
            "a.toml",
            "a = [\n1,\n2,\n]\n",
            None,
            overrides.as_object().unwrap(),
        )
        .unwrap();
    let FormatOutcome::Changed(text) = outcome else {
        panic!("expected a change")
    };
    assert!(text.contains("\n    1,"), "{text}");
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

#[test]
fn markdown_formats() {
    let Some(bytes) = guest("markdown.wasm") else {
        return;
    };
    let configured = configure(&bytes, PluginConfig::default());
    assert_eq!(configured.plugin().info().config_key, "markdown");
    let outcome = configured
        .format("README.md", "# Title\n\n\n\ntext\n")
        .unwrap();
    assert_eq!(
        outcome,
        FormatOutcome::Changed("# Title\n\ntext\n".to_string())
    );
}

#[test]
fn many_files_on_one_configuration() {
    let Some(bytes) = guest("toml.wasm") else {
        return;
    };
    let configured = configure(&bytes, PluginConfig::default());
    for index in 0..200 {
        let text = format!("key{index}   =   {index}\n");
        assert_eq!(
            configured.format("a.toml", &text).unwrap(),
            FormatOutcome::Changed(format!("key{index} = {index}\n"))
        );
    }
}

/// Loads a guest that may export the lint extension and runs every
/// capability it declares.
#[test]
fn lint_extension_guest_runs_its_capabilities() {
    let Some(bytes) = guest("dprint_plugin_4gl.wasm") else {
        return;
    };
    let configured = configure(&bytes, PluginConfig::default());
    let extension = configured
        .file_matching()
        .file_extensions
        .first()
        .cloned()
        .expect("the guest matches at least one extension");
    let path = format!("sample.{extension}");
    let text = "Local Integer I\nI = 1\nEnd\n";
    assert!(configured.format(&path, text).is_ok());

    let shape = configured.plugin().shape();
    if shape.capabilities.lint {
        assert!(configured.plugin().lint_info().is_some());
        configured.lint(&path, text, &LintRequest::new(1)).unwrap();
        configured
            .lint(
                &path,
                text,
                &LintRequest::new(1).with_categories(vec![AnalysisCategory::Syntax]),
            )
            .unwrap();
    }
}

/// A guest built with `biome_plugin_sdk` exposes every capability it lists
/// and follows the protocol for each.
#[test]
fn sdk_guest_runs_every_capability() {
    let Some(bytes) = guest("sdk_guest.wasm") else {
        return;
    };
    let configured = configure(&bytes, PluginConfig::default());
    let shape = configured.plugin().shape();
    assert_eq!(shape.lint_version, Some(1));
    assert!(shape.capabilities.lint);
    assert!(shape.capabilities.fix_all);
    assert!(shape.capabilities.debug_tree);
    assert!(shape.capabilities.debug_formatter_ir);
    assert!(shape.capabilities.config_issues);
    assert!(configured.config_issues().is_empty());
    assert_eq!(configured.plugin().lint_info().unwrap().language_id, "sdk");
    assert_eq!(configured.file_matching().file_extensions, ["sdk"]);

    assert_eq!(
        configured.format("a.sdk", "abc").unwrap(),
        FormatOutcome::Changed("abc\n".to_string())
    );
    assert_eq!(
        configured.format("a.sdk", "abc\n").unwrap(),
        FormatOutcome::Unchanged
    );
    assert!(matches!(
        configured.format("a.sdk", "!x\n"),
        Err(CallError::Failure(message)) if message.contains("`!`")
    ));

    let analysis = configured
        .lint("a.sdk", "a thing\n", &LintRequest::new(1))
        .unwrap()
        .analysis;
    assert_eq!(analysis.diagnostics.len(), 1);
    assert_eq!(
        analysis.diagnostics[0].category.as_deref(),
        Some("lint/style/noThing")
    );
    assert!(
        configured
            .lint(
                "a.sdk",
                "nothing here\n".replace("nothing", "none").as_str(),
                &LintRequest::new(1)
            )
            .unwrap()
            .analysis
            .diagnostics
            .is_empty()
    );

    let syntax = configured
        .syntax_diagnostics("a.sdk", "!x thing\n")
        .unwrap();
    assert!(syntax.has_errors);
    assert_eq!(syntax.diagnostics.len(), 1);
    assert_eq!(syntax.diagnostics[0].category.as_deref(), Some("parse"));

    let fixed = configured
        .fix_all("a.sdk", "a thing\n", &LintRequest::new(1))
        .unwrap();
    assert_eq!(fixed.text.as_deref(), Some("a item\n"));
    assert!(fixed.analysis.diagnostics.is_empty());
    let unchanged = configured
        .fix_all("a.sdk", "an item\n", &LintRequest::new(1))
        .unwrap();
    assert_eq!(unchanged.text, None);

    assert_eq!(
        configured.debug(DebugKind::Tree, "a.sdk", "abc").unwrap(),
        "Root@0..3"
    );
    assert_eq!(
        configured
            .debug(DebugKind::FormatterIr, "a.sdk", "abc\n")
            .unwrap(),
        r#"["abc", hard_line_break]"#
    );

    let mut config = PluginConfig::default();
    config.plugin.insert("bogus".to_string(), true.into());
    let configured = configure(&bytes, config);
    let issues = configured.config_issues();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].path, ["bogus"]);
    assert_eq!(issues[0].message, "Unknown option.");
}

#[test]
fn schema_three_switches_configurations_and_transfers_multiple_chunks() {
    let Some(bytes) = guest("pretty_yaml.wasm") else {
        return;
    };
    let runtime = LanguageRuntime::new(RuntimeLimits::default()).unwrap();
    let plugin = runtime.load(&bytes).unwrap();
    let default = plugin.configure(PluginConfig::default()).unwrap();
    let wide = plugin
        .configure(PluginConfig {
            global: GlobalConfig {
                indent_width: Some(4),
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap();
    assert!(
        default
            .file_matching()
            .file_extensions
            .iter()
            .any(|ext| ext == "yaml")
    );
    let prefix = "# comment\n".repeat(500);
    let text = format!("{prefix}a:\n b: 1\n");
    for (config, indent) in [(&default, "  "), (&wide, "    "), (&default, "  ")] {
        assert_eq!(
            config.format("test.yaml", &text).unwrap(),
            FormatOutcome::Changed(format!("{prefix}a:\n{indent}b: 1\n"))
        );
    }
}
