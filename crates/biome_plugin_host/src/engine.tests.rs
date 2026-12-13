use biome_plugin_types::{Analysis, ByteRange, Diagnostic, LintInfo, RuleInfo, Severity, Span};

use super::*;
use crate::GlobalConfig;
use crate::testing::TestGuest as Guest;

fn test_limits() -> RuntimeLimits {
    RuntimeLimits {
        memory_base: 8 * 1024 * 1024,
        memory_max: 16 * 1024 * 1024,
        ..RuntimeLimits::default()
    }
}

fn configure(guest: &Guest) -> ConfiguredPlugin {
    configure_with(test_limits(), guest)
}

fn configure_with(limits: RuntimeLimits, guest: &Guest) -> ConfiguredPlugin {
    let runtime = LanguageRuntime::new(limits).unwrap();
    let plugin = runtime.load(&guest.bytes()).unwrap();
    plugin.configure(PluginConfig::default()).unwrap()
}

fn lint_guest() -> Guest {
    Guest::with_lint(&sample_lint_info(), &sample_analysis())
}

fn sample_lint_info() -> LintInfo {
    LintInfo::new("sample", "Sample").with_rules(vec![RuleInfo::new(
        "style",
        "noThing",
        Severity::Warning,
        "1.0.0",
        "Disallows things.",
    )])
}

fn sample_analysis() -> Analysis {
    Analysis::new().with_diagnostics(vec![
        Diagnostic::new(Severity::Warning, vec![Span::plain("A thing.")])
            .with_category("lint/style/noThing")
            .with_range(ByteRange::new(0, 1).unwrap()),
    ])
}

#[test]
fn loads_plugin_information() {
    let runtime = LanguageRuntime::new(test_limits()).unwrap();
    let plugin = runtime.load(&Guest::plain().bytes()).unwrap();
    assert_eq!(plugin.info().name, "test-plugin");
    assert_eq!(plugin.info().config_key, "test");
    assert_eq!(plugin.license_text(), "MIT");
    assert!(plugin.lint_info().is_none());
    assert!(!plugin.supports_range_formatting());
}

#[test]
fn configure_reads_file_matching() {
    let configured = configure(&Guest::plain());
    assert_eq!(configured.file_matching().file_extensions, ["test"]);
    assert!(configured.config_diagnostics().is_empty());
    assert!(!configured.file_matching().additive);
}

#[test]
fn configure_reads_additive_file_matching() {
    let mut guest = Guest::plain();
    guest.add(
        "matching",
        br#"{"fileExtensions":["md"],"fileNames":[],"additive":true}"#,
    );
    assert!(configure(&guest).file_matching().additive);
}

#[test]
fn configure_sends_global_keys() {
    let runtime = LanguageRuntime::new(test_limits()).unwrap();
    let plugin = runtime.load(&Guest::plain().bytes()).unwrap();
    let config = PluginConfig {
        plugin: serde_json::Map::new(),
        global: GlobalConfig {
            line_width: Some(100),
            ..GlobalConfig::default()
        },
    };
    let json = serde_json::to_string(&config).unwrap();
    assert_eq!(json, r#"{"plugin":{},"global":{"lineWidth":100}}"#);
    assert!(plugin.configure(config).is_ok());
}

#[test]
fn lint_extension_is_loaded() {
    let configured = configure(&lint_guest());
    let info = configured.plugin().lint_info().unwrap();
    assert_eq!(info.language_id, "sample");
    assert_eq!(info.rules.len(), 1);
    assert!(configured.plugin().shape().capabilities.fix_all);
}

#[test]
fn invalid_plugin_information_fails_the_load() {
    let mut guest = Guest::plain();
    guest.add("info", b"not json");
    let runtime = LanguageRuntime::new(test_limits()).unwrap();
    assert!(matches!(
        runtime.load(&guest.bytes()),
        Err(LoadError::Info(_))
    ));
}

#[test]
fn a_module_that_needs_more_than_the_cap_to_start_is_refused() {
    let mut guest = Guest::plain();
    guest.set_initial_pages(300);
    let runtime = LanguageRuntime::new(test_limits()).unwrap();
    let error = runtime.load(&guest.bytes()).unwrap_err();
    assert!(error.to_string().contains("to start"), "{error}");
}
