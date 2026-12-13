use std::collections::BTreeMap;
use std::sync::Arc;

use biome_analyze::{RuleCategories, RuleCategoriesBuilder};
use std::str::FromStr;

use biome_configuration::analyzer::AnalyzerSelector;
use biome_configuration::{
    Configuration, LinterConfiguration, OverrideFormatterConfiguration, OverrideGlobs,
    OverridePattern, Overrides,
};
use biome_diagnostics::{Diagnostic, Severity};
use biome_fs::{BiomePath, MemoryFileSystem};
use biome_languages::{DocumentFileSource, PluginLanguageId};
use biome_plugin_host::testing::TestGuest;
use biome_plugin_loader::{
    PluginConfiguration, PluginLanguageSwitches, PluginToolSwitch, PluginWithOptions, Plugins,
};
use biome_plugin_types::{
    Analysis, AnalysisCategory, Diagnostic as GuestDiagnostic, LanguageInfo, LintInfo, RuleInfo,
    Severity as GuestSeverity, Span as GuestSpan, Tag as GuestTag,
};
use camino::{Utf8Path, Utf8PathBuf};

use crate::Workspace;
use crate::projects::ProjectKey;
use crate::settings::ModuleGraphResolutionKind;
use crate::workspace::{
    FeaturesBuilder, FileContent, FixFileMode, FixFileParams, FormatFileParams,
    GetSyntaxTreeParams, IgnoreKind, OpenFileParams, OpenProjectParams, OpenProjectResult,
    PullDiagnosticsParams, PullDiagnosticsResult, SupportsFeatureParams, UpdateSettingsParams,
    server,
};

/// Gives each test its own extension, because the language registry is
/// shared by every test in the process.
fn plain_guest(extension: &str) -> TestGuest {
    keyed_guest(extension, extension)
}

/// A plain guest for the language `key` that claims `extension`.
fn keyed_guest(key: &str, extension: &str) -> TestGuest {
    let mut guest = TestGuest::plain();
    guest.add(
        "info",
        format!(
            r#"{{"name":"test-plugin","version":"1.0.0","configKey":"{key}","helpUrl":"","configSchemaUrl":""}}"#
        )
        .as_bytes(),
    );
    guest.add(
        "matching",
        format!(r#"{{"fileExtensions":["{extension}"],"fileNames":[]}}"#).as_bytes(),
    );
    guest
}

fn lint_guest(extension: &str) -> TestGuest {
    let lint_info = LintInfo::new(extension, "Sample").with_rules(vec![RuleInfo::new(
        "style",
        "noThing",
        GuestSeverity::Warning,
        "1.0.0",
        "Disallows things.",
    )]);
    let analysis = Analysis::new().with_diagnostics(vec![
        GuestDiagnostic::new(GuestSeverity::Warning, vec![GuestSpan::plain("A thing.")])
            .with_category("lint/style/noThing")
            .with_range(biome_plugin_types::ByteRange::new(0, 1).unwrap())
            .with_link("https://example.com/rules/no-thing"),
    ]);
    let mut guest = TestGuest::with_lint(&lint_info, &analysis);
    guest.add(
        "matching",
        format!(r#"{{"fileExtensions":["{extension}"],"fileNames":[]}}"#).as_bytes(),
    );
    guest
}

/// A lint guest for the language `key` that claims `extension`.
fn lint_guest_claiming(key: &str, extension: &str) -> TestGuest {
    let mut guest = lint_guest(key);
    guest.add(
        "matching",
        format!(r#"{{"fileExtensions":["{extension}"],"fileNames":[]}}"#).as_bytes(),
    );
    guest
}

struct Project {
    workspace: Box<dyn Workspace>,
    project_key: ProjectKey,
}

fn project(
    guest: &TestGuest,
    files: &[(&str, &str)],
    entry: PluginWithOptions,
) -> Result<Project, crate::WorkspaceError> {
    project_with(
        guest,
        files,
        Configuration {
            plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(entry)])),
            ..Default::default()
        },
    )
}

/// Opens a project whose `/project/plugin.wasm` is `guest`.
fn project_with(
    guest: &TestGuest,
    files: &[(&str, &str)],
    configuration: Configuration,
) -> Result<Project, crate::WorkspaceError> {
    project_with_modules(&[("/project/plugin.wasm", guest)], files, configuration)
}

/// Opens a project with each module at its path.
fn project_with_modules(
    modules: &[(&str, &TestGuest)],
    files: &[(&str, &str)],
    configuration: Configuration,
) -> Result<Project, crate::WorkspaceError> {
    let fs = MemoryFileSystem::default();
    for (path, guest) in modules {
        fs.insert(Utf8PathBuf::from(*path), guest.bytes());
    }
    for (path, content) in files {
        fs.insert(Utf8PathBuf::from(*path), content.as_bytes().to_vec());
    }
    let workspace = server(Arc::new(fs), None);
    let OpenProjectResult { project_key } = workspace
        .open_project(OpenProjectParams {
            path: BiomePath::new("/project"),
            open_uninitialized: true,
        })
        .unwrap();
    workspace.update_settings(UpdateSettingsParams {
        project_key,
        configuration,
        workspace_directory: Some(BiomePath::new("/project")),
        extended_configurations: Default::default(),
        module_graph_resolution_kind: ModuleGraphResolutionKind::None,
    })?;
    Ok(Project {
        workspace,
        project_key,
    })
}

fn entry() -> PluginWithOptions {
    PluginWithOptions {
        path: "./plugin.wasm".to_string(),
        ..Default::default()
    }
}

impl Project {
    fn open(&self, path: &str) {
        self.workspace
            .open_file(OpenFileParams {
                project_key: self.project_key,
                path: BiomePath::new(path),
                content: FileContent::FromServer,
                document_file_source: None,
                persist_node_cache: false,
                inline_config: None,
                editor_features: None,
            })
            .unwrap();
    }

    fn open_editor(&self, path: &str, input: &str, inline_config: Option<Box<Configuration>>) {
        self.workspace
            .open_file(OpenFileParams {
                project_key: self.project_key,
                path: BiomePath::new(path),
                content: FileContent::from_client(input),
                document_file_source: None,
                persist_node_cache: true,
                inline_config,
                editor_features: None,
            })
            .unwrap();
    }

    fn format(&self, path: &str) -> Result<String, crate::WorkspaceError> {
        self.workspace
            .format_file(FormatFileParams {
                project_key: self.project_key,
                path: BiomePath::new(path),
                inline_config: None,
            })
            .map(|printed| printed.into_code())
    }

    fn format_write(&self, path: &str, content: FileContent) -> Option<String> {
        self.workspace
            .process_file(crate::workspace::ProcessFileParams {
                project_key: self.project_key,
                path: BiomePath::new(path),
                content,
                categories: RuleCategoriesBuilder::default().with_syntax().build(),
                only: vec![],
                skip: vec![],
                enabled_rules: vec![],
                fix_file_mode: None,
                suppression_reason: None,
                format: true,
                write: true,
                include_code_fix: false,
                max_diagnostics: None,
                diagnostic_level: Severity::Hint,
                enforce_assist: false,
                skip_parse_errors: false,
            })
            .unwrap()
            .output
    }

    fn formats(&self, path: &str) -> bool {
        self.format_features(path).supports_format()
    }

    fn format_features(&self, path: &str) -> crate::workspace::FeaturesSupported {
        self.workspace
            .file_features(SupportsFeatureParams {
                project_key: self.project_key,
                path: BiomePath::new(path),
                features: FeaturesBuilder::new().with_formatter().build(),
                inline_config: None,
                skip_ignore_check: false,
                not_requested_features: FeaturesBuilder::new().build(),
                ignore_kind: IgnoreKind::Ancestors,
            })
            .unwrap()
            .features_supported
    }

    fn fix(&self, path: &str, rule_categories: RuleCategories) -> String {
        self.workspace
            .fix_file(FixFileParams {
                project_key: self.project_key,
                path: BiomePath::new(path),
                fix_file_mode: FixFileMode::SafeFixes,
                should_format: false,
                only: Vec::new(),
                skip: Vec::new(),
                enabled_rules: Vec::new(),
                rule_categories,
                suppression_reason: None,
                inline_config: None,
            })
            .unwrap()
            .code
    }

    fn diagnostics(&self, path: &str) -> Vec<biome_diagnostics::serde::Diagnostic> {
        self.pull(path, None, Severity::Hint, false).diagnostics
    }

    fn pull(
        &self,
        path: &str,
        max_diagnostics: Option<u32>,
        diagnostic_level: Severity,
        enforce_assist: bool,
    ) -> PullDiagnosticsResult {
        self.workspace
            .pull_diagnostics(PullDiagnosticsParams {
                project_key: self.project_key,
                path: BiomePath::new(path),
                categories: RuleCategories::default(),
                only: Vec::new(),
                skip: Vec::new(),
                enabled_rules: Vec::new(),
                include_code_fix: false,
                inline_config: None,
                max_diagnostics,
                diagnostic_level,
                enforce_assist,
            })
            .unwrap()
    }
}

#[test]
fn formats_a_file_of_a_plain_dprint_plugin() {
    let project = project(
        &keyed_guest("svcPlain", "svcplain"),
        &[("/project/a.svcplain", "abc")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcplain");
    assert_eq!(project.format("/project/a.svcplain").unwrap(), "abc\n");
    let features = project
        .workspace
        .file_features(SupportsFeatureParams {
            project_key: project.project_key,
            path: BiomePath::new("/project/a.svcplain"),
            features: FeaturesBuilder::new().with_linter().with_assist().build(),
            inline_config: None,
            skip_ignore_check: false,
            not_requested_features: FeaturesBuilder::new().build(),
            ignore_kind: IgnoreKind::Ancestors,
        })
        .unwrap()
        .features_supported;
    assert!(!features.supports_lint());
    assert!(!features.supports_assist());
    assert!(project.diagnostics("/project/a.svcplain").is_empty());
}

#[test]
fn removing_plugins_disables_their_formatters() {
    let path = "/project/a.svcplain";
    let project = project(
        &keyed_guest("svcPlain", "svcplain"),
        &[(path, "abc")],
        entry(),
    )
    .unwrap();
    project.open(path);
    assert!(project.formats(path));
    project
        .workspace
        .update_settings(UpdateSettingsParams {
            project_key: project.project_key,
            configuration: Configuration::default(),
            workspace_directory: Some(BiomePath::new("/project")),
            extended_configurations: vec![],
            module_graph_resolution_kind: ModuleGraphResolutionKind::None,
        })
        .unwrap();
    assert!(!project.formats(path));
}

#[test]
fn reports_a_format_failure_as_a_plugin_error() {
    let project = project(
        &plain_guest("svcfail"),
        &[("/project/a.svcfail", "error")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcfail");
    let error = project.format("/project/a.svcfail").unwrap_err();
    assert_eq!(
        error.category().map(|category| category.name()),
        Some("plugin")
    );
    assert!(error.to_string().contains("bad input"), "{error}");
}

#[test]
fn lints_with_the_extension() {
    let project = project(
        &lint_guest("svclint"),
        &[("/project/a.svclint", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svclint");
    let diagnostics = project.diagnostics("/project/a.svclint");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let diagnostic = &diagnostics[0];
    // The category names the rule with its language, and links its page.
    assert_eq!(
        diagnostic.category().map(|category| category.name()),
        Some("lint/svclint/style/noThing")
    );
    assert_eq!(
        diagnostic.category().and_then(|category| category.link()),
        Some("https://example.com/rules/no-thing")
    );
    assert_eq!(diagnostic.severity(), Severity::Warning);
    let printed = format!("{diagnostic:?}");
    assert!(printed.contains("A thing."), "{printed}");
    assert!(printed.contains("svclint/style/noThing"), "{printed}");
}

#[test]
fn linter_switch_turns_plugin_rules_off() {
    let project = project(
        &lint_guest("svcoff"),
        &[("/project/a.svcoff", "abc\n")],
        PluginWithOptions {
            linter: Some(PluginToolSwitch {
                enabled: Some(false),
            }),
            ..entry()
        },
    )
    .unwrap();
    project.open("/project/a.svcoff");
    assert!(project.diagnostics("/project/a.svcoff").is_empty());
}

#[test]
fn fix_file_applies_the_plugin_fixes() {
    let mut guest = lint_guest("svcfix");
    guest.set_suffix(b"[formatted]");
    let project = project(&guest, &[("/project/a.svcfix", "abc\n")], entry()).unwrap();
    project.open("/project/a.svcfix");
    for (should_format, expected) in [(false, "fixed\n"), (true, "fixed\n[formatted]")] {
        let result = project
            .workspace
            .fix_file(FixFileParams {
                project_key: project.project_key,
                path: BiomePath::new("/project/a.svcfix"),
                fix_file_mode: FixFileMode::SafeFixes,
                should_format,
                only: Vec::new(),
                skip: Vec::new(),
                enabled_rules: Vec::new(),
                rule_categories: RuleCategories::default(),
                suppression_reason: None,
                inline_config: None,
            })
            .unwrap();
        assert_eq!(result.code, expected);
    }
}

#[test]
fn a_missing_module_fails_the_settings_update() {
    let fs_guest = plain_guest("svcmissing");
    let result = project(
        &fs_guest,
        &[],
        PluginWithOptions {
            path: "./missing.wasm".to_string(),
            ..Default::default()
        },
    );
    assert!(result.is_err());
}

#[test]
fn a_wrong_checksum_fails_the_settings_update() {
    let result = project(
        &plain_guest("svcsum"),
        &[],
        PluginWithOptions {
            checksum: Some("0".repeat(64)),
            ..entry()
        },
    );
    assert!(result.is_err());
}

#[test]
fn changed_range_trims_the_common_prefix_and_suffix() {
    use biome_rowan::{TextRange, TextSize};
    let range = |start: u32, end: u32| TextRange::new(TextSize::from(start), TextSize::from(end));
    assert_eq!(super::changed_range("abcdef", "abXYef"), range(2, 4));
    assert_eq!(super::changed_range("abc", "abc"), range(3, 3));
    assert_eq!(super::changed_range("abc", "abcd"), range(3, 3));
    assert_eq!(super::changed_range("éa", "éb"), range(2, 3));
    assert_eq!(super::changed_range("aa", "a"), range(1, 2));
}

fn lint_only() -> RuleCategories {
    RuleCategoriesBuilder::default().with_lint().build()
}

#[test]
fn fix_file_respects_the_global_linter_switch() {
    let project = project_with(
        &lint_guest("svcfixoff"),
        &[("/project/a.svcfixoff", "abc\n")],
        Configuration {
            plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(entry())])),
            linter: Some(LinterConfiguration {
                enabled: Some(false.into()),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .unwrap();
    project.open("/project/a.svcfixoff");
    assert_eq!(project.fix("/project/a.svcfixoff", lint_only()), "abc\n");
}

#[test]
fn fix_file_runs_assist_fixes_when_only_the_plugin_linter_is_off() {
    let project = project(
        &lint_guest("svcfixassist"),
        &[("/project/a.svcfixassist", "abc\n")],
        PluginWithOptions {
            linter: Some(PluginToolSwitch {
                enabled: Some(false),
            }),
            ..entry()
        },
    )
    .unwrap();
    project.open("/project/a.svcfixassist");
    assert_eq!(project.fix("/project/a.svcfixassist", lint_only()), "abc\n");
    assert_eq!(
        project.fix("/project/a.svcfixassist", RuleCategories::default()),
        "fixed\n"
    );
}

#[test]
fn syntax_tree_comes_from_the_plugin() {
    let project = project(
        &lint_guest("svctree"),
        &[("/project/a.svctree", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svctree");
    let tree = project
        .workspace
        .get_syntax_tree(GetSyntaxTreeParams {
            project_key: project.project_key,
            path: BiomePath::new("/project/a.svctree"),
        })
        .unwrap();
    assert_eq!(tree.cst, "Root@0..1");
}

#[test]
fn a_shared_extension_uses_the_language_these_settings_load() {
    // Both projects live in one process, so the registry holds both
    // languages, and detection picks the first one for `.svcshared`.
    let first = project(
        &keyed_guest("svcshared-a", "svcshared"),
        &[("/project/a.svcshared", "abc\n")],
        entry(),
    )
    .unwrap();
    first.open("/project/a.svcshared");
    let second = project(
        &lint_guest_claiming("svcshared-b", "svcshared"),
        &[("/project/a.svcshared", "abc\n")],
        entry(),
    )
    .unwrap();
    second.open("/project/a.svcshared");
    // Only the second project's plugin has lint rules.
    assert!(first.diagnostics("/project/a.svcshared").is_empty());
    assert_eq!(second.diagnostics("/project/a.svcshared").len(), 1);
}

#[test]
fn a_formatter_override_turns_plugin_formatting_off_for_matching_files() {
    let project = project_with(
        &plain_guest("svcoverfmt"),
        &[
            ("/project/a.svcoverfmt", "abc"),
            ("/project/generated/b.svcoverfmt", "abc"),
        ],
        Configuration {
            plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(entry())])),
            overrides: Some(Overrides(vec![OverridePattern {
                includes: Some(OverrideGlobs::Globs(Box::new([
                    biome_glob::NormalizedGlob::from_str("generated/**").unwrap(),
                ]))),
                formatter: Some(OverrideFormatterConfiguration {
                    enabled: Some(false.into()),
                    ..Default::default()
                }),
                ..OverridePattern::default()
            }])),
            ..Default::default()
        },
    )
    .unwrap();
    project.open("/project/a.svcoverfmt");
    project.open("/project/generated/b.svcoverfmt");
    assert!(project.formats("/project/a.svcoverfmt"));
    assert!(!project.formats("/project/generated/b.svcoverfmt"));
}

#[test]
fn includes_on_a_language_plugin_is_an_error() {
    let error = project(
        &plain_guest("svcincludes"),
        &[],
        PluginWithOptions {
            includes: Some(vec![
                biome_glob::NormalizedGlob::from_str("src/**").unwrap(),
            ]),
            ..entry()
        },
    )
    .err()
    .unwrap();
    assert!(format!("{error:?}").contains("sets"), "{error:?}");
}

#[test]
fn a_language_plugin_in_overrides_is_an_error() {
    let error = project_with(
        &plain_guest("svcoverride"),
        &[],
        Configuration {
            overrides: Some(Overrides(vec![OverridePattern {
                plugins: Some(Plugins(vec![PluginConfiguration::Path(
                    "./plugin.wasm".to_string(),
                )])),
                ..OverridePattern::default()
            }])),
            ..Default::default()
        },
    )
    .err()
    .unwrap();
    assert!(format!("{error:?}").contains("is listed in"), "{error:?}");
}

#[test]
fn two_entries_for_one_language_are_an_error() {
    let error = project_with(
        &plain_guest("svctwice"),
        &[],
        Configuration {
            plugins: Some(Plugins(vec![
                PluginConfiguration::Path("./plugin.wasm".to_string()),
                PluginConfiguration::PathWithOptions(entry()),
            ])),
            ..Default::default()
        },
    )
    .err()
    .unwrap();
    assert!(
        format!("{error:?}").contains("already provides"),
        "{error:?}"
    );
}

/// A lint guest for the language `key`, claiming `key` and `query`, with the
/// further language `key-query` taking `query`.
fn guest_with_query_language(key: &str, query: &str) -> TestGuest {
    let lint_info = LintInfo::new(key, "Sample")
        .with_rules(vec![RuleInfo::new(
            "style",
            "noThing",
            GuestSeverity::Warning,
            "1.0.0",
            "Disallows things.",
        )])
        .with_languages(vec![
            LanguageInfo::new(format!("{key}-query"), "Sample Query")
                .with_file_extensions(vec![query.to_string()]),
        ]);
    let analysis = Analysis::new().with_diagnostics(vec![
        GuestDiagnostic::new(GuestSeverity::Warning, vec![GuestSpan::plain("A thing.")])
            .with_category("lint/style/noThing")
            .with_range(biome_plugin_types::ByteRange::new(0, 1).unwrap()),
    ]);
    let mut guest = TestGuest::with_lint(&lint_info, &analysis);
    guest.add(
        "matching",
        format!(r#"{{"fileExtensions":["{key}","{query}"],"fileNames":[]}}"#).as_bytes(),
    );
    guest
}

#[test]
fn further_languages_are_registered_with_their_own_names() {
    let project = project(
        &guest_with_query_language("svcmain", "svcmainq"),
        &[
            ("/project/a.svcmain", "abc\n"),
            ("/project/b.svcmainq", "abc\n"),
        ],
        entry(),
    )
    .unwrap();
    for (path, key, name) in [
        ("/project/a.svcmain", "svcmain", "Sample"),
        ("/project/b.svcmainq", "svcmain-query", "Sample Query"),
    ] {
        let DocumentFileSource::Plugin(id) =
            DocumentFileSource::from_path(Utf8Path::new(path), false)
        else {
            panic!("{path} isn't in a plugin language");
        };
        assert_eq!(PluginLanguageId::from_key(key), Some(id), "{path}");
        assert_eq!(&*id.entry().unwrap().display_name, name);
        project.open(path);
        assert_eq!(project.diagnostics(path).len(), 1, "{path}");
    }
}

/// A switch of a language takes precedence over the switch of the entry.
#[test]
fn a_language_switch_overrides_the_entry_switch() {
    let project = project(
        &guest_with_query_language("svcsw", "svcswq"),
        &[
            ("/project/a.svcsw", "abc\n"),
            ("/project/b.svcswq", "abc\n"),
        ],
        PluginWithOptions {
            linter: Some(PluginToolSwitch {
                enabled: Some(false),
            }),
            languages: Some(BTreeMap::from([(
                "svcsw-query".to_string(),
                PluginLanguageSwitches {
                    linter: Some(PluginToolSwitch {
                        enabled: Some(true),
                    }),
                    ..Default::default()
                },
            )])),
            ..entry()
        },
    )
    .unwrap();
    project.open("/project/a.svcsw");
    project.open("/project/b.svcswq");
    assert!(project.diagnostics("/project/a.svcsw").is_empty());
    assert_eq!(project.diagnostics("/project/b.svcswq").len(), 1);
}

/// A language key with its extensions and file names.
type Claims = (String, Vec<String>, Vec<String>);

fn claims(
    further: &[LanguageInfo],
    extensions: &[&str],
    file_names: &[&str],
) -> Result<Vec<Claims>, String> {
    let extensions: Vec<_> = extensions.iter().map(ToString::to_string).collect();
    let file_names: Vec<_> = file_names.iter().map(ToString::to_string).collect();
    super::split_claims("main", "Main", further, &extensions, &file_names).map(|languages| {
        languages
            .into_iter()
            .map(|language| {
                (
                    language.key.to_string(),
                    language
                        .extensions
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    language
                        .file_names
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                )
            })
            .collect()
    })
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
}

#[test]
fn further_languages_take_their_claims_from_the_file_matching() {
    let further = [
        LanguageInfo::new("query", "Query")
            .with_file_extensions(strings(&["QRY", "absent"]))
            .with_file_names(strings(&["QUERY"])),
        LanguageInfo::new("empty", "Empty"),
    ];
    assert_eq!(
        claims(
            &further,
            &["main", "qry", ".QRY"],
            &["MAIN", "QUERY", "QUERY"]
        ),
        Ok(vec![
            ("main".into(), strings(&["main"]), strings(&["MAIN"])),
            ("query".into(), strings(&["qry"]), strings(&["QUERY"])),
            ("empty".into(), Vec::new(), Vec::new()),
        ])
    );
}

#[test]
fn a_language_declared_twice_is_an_error() {
    let further = [
        LanguageInfo::new("query", "Query"),
        LanguageInfo::new("query", "Query"),
    ];
    assert!(claims(&further, &["main"], &[]).is_err());
    assert!(claims(&[LanguageInfo::new("main", "Main")], &["main"], &[]).is_err());
}

#[test]
fn two_languages_claiming_one_file_are_an_error() {
    let further = [
        LanguageInfo::new("one", "One").with_file_extensions(strings(&["q"])),
        LanguageInfo::new("two", "Two").with_file_extensions(strings(&["Q"])),
    ];
    assert!(claims(&further, &["q"], &[]).is_err());
    assert!(claims(&further, &["q", "other", ".Q"], &[]).is_err());
    let further = [
        LanguageInfo::new("one", "One").with_file_names(strings(&["F"])),
        LanguageInfo::new("two", "Two").with_file_names(strings(&["F"])),
    ];
    assert!(claims(&further, &[], &["F"]).is_err());
    assert!(claims(&further, &[], &["F", "other", "F"]).is_err());
}

#[test]
fn additive_file_name_preserves_the_language_owner() {
    let path = "/project/special.svcshared";
    let mut additive = keyed_guest("svcjsonadd", "svcshared");
    additive.add(
        "matching",
        br#"{"fileNames":["special.svcshared"],"fileExtensions":[],"additive":true}"#,
    );
    additive.set_suffix(b"[add]");
    let project = project_with_modules(
        &[
            (
                "/project/main.wasm",
                &lint_guest_claiming("svcshared-b", "svcshared"),
            ),
            ("/project/add.wasm", &additive),
        ],
        &[(path, "abc")],
        plugins(&["./main.wasm", "./add.wasm"]),
    )
    .unwrap();
    project.open(path);
    assert_eq!(project.format(path).unwrap(), "abc\n[add]");
    assert_eq!(project.diagnostics(path).len(), 1);
}

#[test]
fn local_exact_names_take_priority_over_previous_project_claims() {
    let path = "/project/special.svclocal";
    let named = |key| {
        let mut guest = keyed_guest(key, "svclocal");
        guest.add(
            "matching",
            br#"{"fileNames":["special.svclocal"],"fileExtensions":[]}"#,
        );
        guest
    };
    let _first = project(&named("svcformatter"), &[(path, "abc")], entry()).unwrap();
    let mut exact = named("svclocalname");
    exact.set_suffix(b"[exact]");
    let second = project_with_modules(
        &[
            (
                "/project/ext.wasm",
                &keyed_guest("svcformatter", "svclocal"),
            ),
            ("/project/name.wasm", &exact),
        ],
        &[(path, "abc")],
        plugins(&["./ext.wasm", "./name.wasm"]),
    )
    .unwrap();
    second.open(path);
    assert_eq!(second.format(path).unwrap(), "abc[exact]");
}

#[test]
fn additive_formatters_follow_configuration_order() {
    for (paths, expected) in [
        (["./main.wasm", "./add.wasm"], "abc\n[add]"),
        (["./add.wasm", "./main.wasm"], "abc[add]\n"),
    ] {
        let project = project_with_modules(
            &[
                ("/project/main.wasm", &keyed_guest("svcaddmain", "svcadd")),
                (
                    "/project/add.wasm",
                    &additive_guest("svcaddon", "svcadd", "[add]"),
                ),
            ],
            &[("/project/a.svcadd", "abc")],
            plugins(&paths),
        )
        .unwrap();
        project.open("/project/a.svcadd");
        assert_eq!(project.format("/project/a.svcadd").unwrap(), expected);
    }
}

/// A language switch without `enabled` leaves the entry switch in force.
#[test]
fn a_language_switch_without_a_value_keeps_the_entry_switch() {
    let project = project(
        &guest_with_query_language("svcnone", "svcnoneq"),
        &[("/project/b.svcnoneq", "abc")],
        PluginWithOptions {
            formatter: Some(PluginToolSwitch {
                enabled: Some(false),
            }),
            languages: Some(BTreeMap::from([(
                "svcnone-query".to_string(),
                PluginLanguageSwitches {
                    formatter: Some(PluginToolSwitch { enabled: None }),
                    ..Default::default()
                },
            )])),
            ..entry()
        },
    )
    .unwrap();
    project.open("/project/b.svcnoneq");
    assert!(!project.formats("/project/b.svcnoneq"));
}

/// A plain guest for the language `key` whose matching is additive for
/// `extension` and whose `format` appends `suffix`.
fn additive_guest(key: &str, extension: &str, suffix: &str) -> TestGuest {
    let mut guest = keyed_guest(key, extension);
    guest.add(
        "matching",
        format!(r#"{{"fileExtensions":["{extension}"],"fileNames":[],"additive":true}}"#)
            .as_bytes(),
    );
    guest.set_suffix(suffix.as_bytes());
    guest
}

fn plugins(paths: &[&str]) -> Configuration {
    Configuration {
        plugins: Some(Plugins(
            paths
                .iter()
                .map(|path| PluginConfiguration::Path((*path).to_string()))
                .collect(),
        )),
        ..Default::default()
    }
}

#[test]
fn plugin_replaces_only_the_builtin_formatter() {
    let path = "/project/test.ts";
    let mut guest = keyed_guest("svcformatter", "ts");
    guest.set_suffix(b"// formatted\n");
    let project = project_with_modules(
        &[
            ("/project/plugin.wasm", &guest),
            (
                "/project/after.wasm",
                &additive_guest("svctsafter", "ts", "// after\n"),
            ),
        ],
        &[(path, "if(true){debugger;}\n")],
        plugins(&["./plugin.wasm", "./after.wasm"]),
    )
    .unwrap();
    project.open(path);
    let expected = "if(true){debugger;}\n// formatted\n// after\n";
    assert_eq!(project.format(path).unwrap(), expected);
    assert!(project.diagnostics(path).iter().any(|diagnostic| {
        diagnostic
            .category()
            .is_some_and(|category| category.name() == "lint/suspicious/noDebugger")
    }));
    let range = project
        .workspace
        .format_range(crate::workspace::FormatRangeParams {
            project_key: project.project_key,
            path: BiomePath::new(path),
            range: biome_rowan::TextRange::new(0.into(), 1.into()),
            inline_config: None,
        })
        .unwrap();
    assert_eq!(range.as_code(), expected);
}

#[test]
fn unchanged_exact_name_match_skips_extension_and_native_formatters() {
    let path = "/project/special.json";
    let input = "{\"a\":1}\n";
    let mut extension = keyed_guest("svcformatter", "json");
    extension.set_suffix(b"unexpected");
    let mut exact = keyed_guest("svcbyname", "json");
    exact.add(
        "matching",
        br#"{"fileExtensions":[],"fileNames":["special.json"]}"#,
    );
    let project = project_with_modules(
        &[
            ("/project/extension.wasm", &extension),
            ("/project/exact.wasm", &exact),
        ],
        &[(path, input)],
        plugins(&["./extension.wasm", "./exact.wasm"]),
    )
    .unwrap();
    project.open(path);
    assert_eq!(project.format(path).unwrap(), input);
}

#[test]
fn disabled_exact_formatter_falls_back_to_the_extension() {
    let path = "/project/special.json";
    let mut extension = keyed_guest("svcformatter", "json");
    extension.set_suffix(b"[extension]");
    let mut exact = keyed_guest("svcbyname", "json");
    exact.add("matching", br#"{"fileNames":["special.json"]}"#);
    let project = project_with_modules(
        &[
            ("/project/extension.wasm", &extension),
            ("/project/exact.wasm", &exact),
        ],
        &[(path, "{}")],
        Configuration {
            plugins: Some(Plugins(vec![
                PluginConfiguration::PathWithOptions(PluginWithOptions {
                    path: "./exact.wasm".into(),
                    formatter: Some(PluginToolSwitch {
                        enabled: Some(false),
                    }),
                    ..Default::default()
                }),
                PluginConfiguration::Path("./extension.wasm".into()),
            ])),
            ..Default::default()
        },
    )
    .unwrap();
    project.open(path);
    assert_eq!(project.format(path).unwrap(), "{}[extension]");
}

#[test]
fn process_file_uses_the_enabled_formatter_for_builtin_files() {
    let path = "/project/test.json";
    let guest = keyed_guest("svcformatter", "json");
    for (native, plugin, expected) in [
        (true, None, "{\"a\":1}\n"),
        (true, Some(false), "{ \"a\": 1 }\n"),
        (false, Some(true), "{\"a\":1}\n"),
    ] {
        let project = project_with(
            &guest,
            &[(path, "{\"a\":1}")],
            Configuration {
                formatter: Some(biome_configuration::FormatterConfiguration {
                    enabled: Some(native.into()),
                    ..Default::default()
                }),
                plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(
                    PluginWithOptions {
                        formatter: plugin.map(|enabled| PluginToolSwitch {
                            enabled: Some(enabled),
                        }),
                        ..entry()
                    },
                )])),
                ..Default::default()
            },
        )
        .unwrap();
        project.open(path);
        assert!(project.formats(path));
        let result = project.format_write(path, FileContent::FromServer);
        assert_eq!(result.as_deref(), Some(expected));
    }
}

/// The workspace's `format_file`, which editors use, runs additive plugins
/// after Biome's formatter.
#[test]
fn format_file_runs_additive_plugins_after_biome() {
    let project = project_with_modules(
        &[(
            "/project/additive.wasm",
            &additive_guest("svcjsonadd", "jsonc", "// a\n"),
        )],
        &[("/project/a.jsonc", "{ \"a\":1 }")],
        plugins(&["./additive.wasm"]),
    )
    .unwrap();
    project.open("/project/a.jsonc");
    assert_eq!(
        project.format("/project/a.jsonc").unwrap(),
        "{ \"a\": 1 }\n// a\n"
    );
}

#[cfg(feature = "lang_html")]
#[test]
fn component_formatters_receive_the_whole_document_by_default() {
    let mut guest = keyed_guest("svcformatter", "vue");
    guest.add(
        "matching",
        br#"{"fileExtensions":["vue","svelte","astro"],"fileNames":[]}"#,
    );
    let files = [
        ("/project/App.VuE", "<template><p>Hello</p></template>"),
        (
            "/project/App.svelte",
            "<script>const x=1</script><p>{x}</p>",
        ),
        ("/project/App.astro", "---\nconst x=1\n---\n<p>{x}</p>"),
    ];
    let project = project(&guest, &files, entry()).unwrap();
    for (path, input) in files {
        let expected = format!("{input}\n");
        assert!(project.format_features(path).supports_full_html_support());
        assert_eq!(
            project.format_write(path, FileContent::from_client(input)),
            Some(expected.clone()),
            "{path}"
        );
        project.open(path);
        assert!(project.format_features(path).supports_full_html_support());
        assert_eq!(project.format(path).unwrap(), expected, "{path}");
        assert_eq!(
            project.format_write(path, FileContent::FromServer),
            Some(expected),
            "{path}"
        );
    }
}

#[cfg(feature = "lang_html")]
#[test]
fn open_component_tracks_plugin_settings_changes() {
    let path = "/project/App.vue";
    let input = "<script>\nconst x=1\n</script>\n<p>Hello</p>";
    let fs = MemoryFileSystem::default();
    fs.insert(
        "/project/plugin.wasm".into(),
        keyed_guest("svcformatter", "vue").bytes(),
    );
    let mut workspace = crate::LocalWorkspace::new(
        Arc::new(fs),
        crossbeam::channel::unbounded().0,
        tokio::sync::watch::channel(crate::workspace::ServiceNotification::IndexUpdated).0,
        Arc::new(crate::workspace::NoopQueryProvider {}),
        None,
    );
    workspace.use_lsp_database();
    let OpenProjectResult { project_key } = workspace
        .open_project(OpenProjectParams {
            path: BiomePath::new("/project"),
            open_uninitialized: true,
        })
        .unwrap();
    let project = Project {
        workspace: Box::new(workspace),
        project_key,
    };
    let update = |configuration| {
        project
            .workspace
            .update_settings(UpdateSettingsParams {
                project_key,
                configuration,
                workspace_directory: Some(BiomePath::new("/project")),
                extended_configurations: Default::default(),
                module_graph_resolution_kind: ModuleGraphResolutionKind::None,
            })
            .unwrap();
    };
    let configured = |enabled: bool| Configuration {
        html: Some(biome_configuration::HtmlConfiguration {
            experimental_full_support_enabled: Some(enabled.into()),
            ..Default::default()
        }),
        ..plugins(&["./plugin.wasm"])
    };
    update(configured(true));
    project.open_editor(path, input, None);
    let whole = format!("{input}\n");
    let script = "const x = 1;\n";
    assert_eq!(project.format(path).unwrap(), whole);
    let check = |configuration, expected: &str| {
        update(configuration);
        assert_eq!(
            project.format_features(path).supports_full_html_support(),
            expected == whole
        );
        assert_eq!(project.format(path).unwrap(), expected);
    };
    check(configured(false), script);
    check(plugins(&["./plugin.wasm"]), &whole);
    check(plugins(&[]), script);
    check(plugins(&["./plugin.wasm"]), &whole);
    check(Configuration::default(), script);
}

#[cfg(feature = "lang_html")]
#[test]
fn component_formatter_uses_editor_settings() {
    let path = "/project/App.vue";
    let input = "<template><p>Hello</p></template>";
    let formatter = |enabled: bool| {
        Some(biome_configuration::FormatterConfiguration {
            enabled: Some(enabled.into()),
            ..Default::default()
        })
    };
    let mut guest = keyed_guest("svcformatter", "vue");
    guest.set_suffix(b"<!-- formatted -->");
    let project = project_with(
        &guest,
        &[],
        Configuration {
            formatter: formatter(false),
            ..plugins(&["./plugin.wasm"])
        },
    )
    .unwrap();
    let inline_config = Some(Box::new(Configuration {
        formatter: formatter(true),
        ..Default::default()
    }));
    project.open_editor(path, input, inline_config.clone());
    let formatted = project
        .workspace
        .format_file(FormatFileParams {
            project_key: project.project_key,
            path: BiomePath::new(path),
            inline_config,
        })
        .unwrap();
    assert_eq!(formatted.as_code(), format!("{input}<!-- formatted -->"));
}

#[cfg(feature = "lang_html")]
#[test]
fn component_formatting_respects_explicit_opt_out_and_plugin_switches() {
    let path = "/project/App.vue";
    let input = "<script>\nconst x=1\n</script>\n<p>Hello</p>";
    for (full_html, formatter) in [(Some(false), None), (None, Some(false))] {
        let project = project_with(
            &keyed_guest("svcformatter", "vue"),
            &[(path, input)],
            Configuration {
                html: Some(biome_configuration::HtmlConfiguration {
                    experimental_full_support_enabled: full_html.map(Into::into),
                    ..Default::default()
                }),
                plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(
                    PluginWithOptions {
                        formatter: formatter.map(|enabled| PluginToolSwitch {
                            enabled: Some(enabled),
                        }),
                        ..entry()
                    },
                )])),
                ..Default::default()
            },
        )
        .unwrap();
        project.open(path);
        assert!(!project.format_features(path).supports_full_html_support());
        assert_eq!(project.format(path).unwrap(), "const x = 1;\n");
    }
}

#[test]
fn additive_plugins_skip_mixed_case_component_scripts() {
    let path = "/project/App.VuE";
    let project = project_with_modules(
        &[(
            "/project/additive.wasm",
            &additive_guest("svcvueadd", "vue", "// appended\n"),
        )],
        &[(path, "<script>\nconst x=1\n</script>\n<p>Hello</p>")],
        plugins(&["./additive.wasm"]),
    )
    .unwrap();
    project.open(path);
    assert_eq!(project.format(path).unwrap(), "const x = 1;\n");
}

/// An additive plugin with the lint extension neither lints nor reports
/// syntax errors, whether or not another plugin claims the file.
#[test]
fn additive_plugins_only_format() {
    let mut additive = lint_guest("svcaddlint");
    additive.add(
        "matching",
        br#"{"fileExtensions":["svcaddl","svcaddo"],"fileNames":[],"additive":true}"#,
    );
    let project = project_with_modules(
        &[
            ("/project/main.wasm", &keyed_guest("svcaddlmain", "svcaddl")),
            ("/project/additive.wasm", &additive),
        ],
        &[
            ("/project/a.svcaddl", "abc\n"),
            ("/project/b.svcaddo", "abc\n"),
        ],
        plugins(&["./main.wasm", "./additive.wasm"]),
    )
    .unwrap();
    for path in ["/project/a.svcaddl", "/project/b.svcaddo"] {
        project.open(path);
        let diagnostics = project.diagnostics(path);
        assert!(diagnostics.is_empty(), "{path}: {diagnostics:#?}");
        assert!(project.formats(path), "{path}");
    }
}

/// A file that only additive plugins match is formatted by those whose
/// formatter is on, even when the first of them has it off.
#[test]
fn an_additive_plugin_with_its_formatter_off_leaves_the_file_to_the_others() {
    let project = project_with_modules(
        &[
            (
                "/project/first.wasm",
                &additive_guest("svcofffirst", "svcoff2", "[first]"),
            ),
            (
                "/project/second.wasm",
                &additive_guest("svcoffsecond", "svcoff2", "[second]"),
            ),
        ],
        &[("/project/a.svcoff2", "abc")],
        Configuration {
            plugins: Some(Plugins(vec![
                PluginConfiguration::PathWithOptions(PluginWithOptions {
                    path: "./first.wasm".to_string(),
                    formatter: Some(PluginToolSwitch {
                        enabled: Some(false),
                    }),
                    ..Default::default()
                }),
                PluginConfiguration::Path("./second.wasm".to_string()),
            ])),
            ..Default::default()
        },
    )
    .unwrap();
    project.open("/project/a.svcoff2");
    assert_eq!(project.format("/project/a.svcoff2").unwrap(), "abc[second]");
}

/// A lint guest for the language `extension` that reports `diagnostics` for
/// every file.
fn guest_reporting(extension: &str, diagnostics: Vec<GuestDiagnostic>) -> TestGuest {
    let lint_info = LintInfo::new(extension, "Sample").with_rules(vec![RuleInfo::new(
        "style",
        "noThing",
        GuestSeverity::Warning,
        "1.0.0",
        "Disallows things.",
    )]);
    let mut guest =
        TestGuest::with_lint(&lint_info, &Analysis::new().with_diagnostics(diagnostics));
    guest.add(
        "matching",
        format!(r#"{{"fileExtensions":["{extension}"],"fileNames":[]}}"#).as_bytes(),
    );
    guest
}

fn guest_diagnostic(severity: GuestSeverity, category: &str) -> GuestDiagnostic {
    GuestDiagnostic::new(severity, vec![GuestSpan::plain("A thing.")]).with_category(category)
}

/// The diagnostic limit caps the reported diagnostics, not the counts, so a
/// run with a limit of zero still fails on errors.
#[test]
fn max_diagnostics_caps_the_diagnostics_but_not_the_counts() {
    let error = guest_diagnostic(GuestSeverity::Error, "lint/style/noThing");
    let project = project(
        &guest_reporting("svcmax", vec![error; 3]),
        &[("/project/a.svcmax", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcmax");
    let result = project.pull("/project/a.svcmax", Some(0), Severity::Hint, false);
    assert_eq!(result.errors, 3);
    assert!(result.diagnostics.is_empty(), "{result:#?}");
    assert_eq!(result.skipped_diagnostics, 3);
}

/// Diagnostics below the diagnostic level are left out of the counts,
/// including the count of skipped diagnostics.
#[test]
fn diagnostics_below_the_level_are_not_counted() {
    let project = project(
        &guest_reporting(
            "svclevel",
            vec![
                guest_diagnostic(GuestSeverity::Warning, "lint/style/noThing"),
                guest_diagnostic(GuestSeverity::Information, "lint/style/noThing"),
            ],
        ),
        &[("/project/a.svclevel", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svclevel");
    let result = project.pull("/project/a.svclevel", None, Severity::Warning, false);
    assert_eq!(result.diagnostics.len(), 1, "{result:#?}");
    assert_eq!(result.warnings, 1);
    assert_eq!(result.infos, 0);
    assert_eq!(result.skipped_diagnostics, 0);
}

#[test]
fn enforce_assist_raises_assist_diagnostics_to_errors() {
    let project = project(
        &guest_reporting(
            "svcenforce",
            vec![guest_diagnostic(
                GuestSeverity::Information,
                "assist/source/useThing",
            )],
        ),
        &[("/project/a.svcenforce", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcenforce");
    let result = project.pull("/project/a.svcenforce", None, Severity::Hint, true);
    assert_eq!(result.errors, 1, "{result:#?}");
    assert_eq!(result.diagnostics[0].severity(), Severity::Error);
    let result = project.pull("/project/a.svcenforce", None, Severity::Hint, false);
    assert_eq!(result.errors, 0, "{result:#?}");
    assert_eq!(result.infos, 1);
}

/// The host keeps at most 1000 diagnostics of a file; the rest count as
/// skipped.
#[test]
fn diagnostics_the_host_drops_are_skipped() {
    // The smallest diagnostic, so that the guest's static data fits in its
    // first page of memory.
    let hint = GuestDiagnostic::new(GuestSeverity::Hint, Vec::new()).with_category("lint/a/b");
    let project = project(
        &guest_reporting("svcdropped", vec![hint; 1005]),
        &[("/project/a.svcdropped", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcdropped");
    let result = project.pull("/project/a.svcdropped", None, Severity::Hint, false);
    assert_eq!(result.diagnostics.len(), 1000);
    assert_eq!(result.skipped_diagnostics, 5);
}

/// The tags of a guest diagnostic reach Biome's diagnostic, and an internal
/// diagnostic is reported past the diagnostic limit.
#[test]
fn guest_tags_are_kept() {
    let internal = guest_diagnostic(GuestSeverity::Warning, "lint/style/noThing")
        .with_tags(vec![GuestTag::Internal, GuestTag::UnnecessaryCode]);
    let project = project(
        &guest_reporting("svctags", vec![internal; 3]),
        &[("/project/a.svctags", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svctags");
    let result = project.pull("/project/a.svctags", Some(0), Severity::Hint, false);
    assert_eq!(result.diagnostics.len(), 3, "{result:#?}");
    let tags = result.diagnostics[0].tags();
    assert!(tags.is_internal());
    assert!(tags.contains(biome_diagnostics::DiagnosticTags::UNNECESSARY_CODE));
}

/// A claimed extension may start with a dot, as in the registry.
#[test]
fn a_claimed_extension_may_start_with_a_dot() {
    let mut guest = plain_guest("svcdot");
    guest.add(
        "matching",
        br#"{"fileExtensions":[".svcdot",""],"fileNames":[]}"#,
    );
    let project = project(&guest, &[("/project/a.svcdot", "abc")], entry()).unwrap();
    project.open("/project/a.svcdot");
    assert_eq!(project.format("/project/a.svcdot").unwrap(), "abc\n");
}

/// An explicit plugin switch takes precedence over a top-level `false`, and
/// an override that sets the tool takes precedence over the plugin switch, as
/// for the language settings of built-in languages.
#[test]
fn a_plugin_switch_beats_the_top_level_switch_and_overrides_beat_both() {
    let project = project_with(
        &plain_guest("svcprec"),
        &[
            ("/project/a.svcprec", "abc"),
            ("/project/generated/b.svcprec", "abc"),
        ],
        Configuration {
            plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(
                PluginWithOptions {
                    formatter: Some(PluginToolSwitch {
                        enabled: Some(true),
                    }),
                    ..entry()
                },
            )])),
            formatter: Some(biome_configuration::FormatterConfiguration {
                enabled: Some(false.into()),
                ..Default::default()
            }),
            overrides: Some(Overrides(vec![OverridePattern {
                includes: Some(OverrideGlobs::Globs(Box::new([
                    biome_glob::NormalizedGlob::from_str("generated/**").unwrap(),
                ]))),
                formatter: Some(OverrideFormatterConfiguration {
                    enabled: Some(false.into()),
                    ..Default::default()
                }),
                ..OverridePattern::default()
            }])),
            ..Default::default()
        },
    )
    .unwrap();
    project.open("/project/a.svcprec");
    project.open("/project/generated/b.svcprec");
    assert!(project.formats("/project/a.svcprec"));
    assert!(!project.formats("/project/generated/b.svcprec"));
}

/// Without a plugin switch, the top-level `false` applies.
#[test]
fn the_top_level_switch_applies_without_a_plugin_switch() {
    let project = project_with(
        &plain_guest("svctopoff"),
        &[("/project/a.svctopoff", "abc")],
        Configuration {
            plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(entry())])),
            formatter: Some(biome_configuration::FormatterConfiguration {
                enabled: Some(false.into()),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .unwrap();
    project.open("/project/a.svctopoff");
    assert!(!project.formats("/project/a.svctopoff"));
}

/// Returns the lines that the test guest writes for a text starting with
/// `?`: the path, the override configuration and the registered
/// configuration.
fn echo(project: &Project, path: &str) -> Vec<String> {
    project
        .format(path)
        .unwrap()
        .lines()
        .map(ToString::to_string)
        .collect()
}

/// Paths reach the plugin relative to the directory of the configuration,
/// whatever the working directory of the process.
#[test]
fn paths_are_relative_to_the_configuration_directory() {
    let settings = super::Settings::default();
    assert!(matches!(
        super::guest_path(&settings, super::Utf8Path::new("src/a.svcpath")),
        std::borrow::Cow::Borrowed("src/a.svcpath")
    ));
    assert_eq!(
        super::guest_path(&settings, super::Utf8Path::new(r"src\a.svcpath")),
        "src/a.svcpath"
    );
    let project = project(
        &plain_guest("svcpath"),
        &[("/project/src/a.svcpath", "?")],
        entry(),
    )
    .unwrap();
    project.open("/project/src/a.svcpath");
    assert_eq!(echo(&project, "/project/src/a.svcpath")[0], "src/a.svcpath");
    let formatted = project
        .workspace
        .format_range(crate::workspace::FormatRangeParams {
            project_key: project.project_key,
            path: BiomePath::new("/project/src/a.svcpath"),
            range: biome_rowan::TextRange::new(0.into(), 1.into()),
            inline_config: None,
        })
        .unwrap();
    assert_eq!(formatted.as_code().lines().next(), Some("src/a.svcpath"));
}

/// A guest may report Biome's suppression categories, which keep their
/// category. Unused suppressions are left out when rules are skipped, as for
/// built-in languages.
#[test]
fn suppression_diagnostics_keep_their_category() {
    let project = project(
        &guest_reporting(
            "svcsupp",
            vec![
                guest_diagnostic(GuestSeverity::Warning, "suppressions/unused"),
                guest_diagnostic(GuestSeverity::Warning, "lint/style/noThing"),
            ],
        ),
        &[("/project/a.svcsupp", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcsupp");
    let diagnostics = project.diagnostics("/project/a.svcsupp");
    let categories: Vec<_> = diagnostics
        .iter()
        .map(|diagnostic| diagnostic.category().map(|category| category.name()))
        .collect();
    assert_eq!(
        categories,
        [
            Some("suppressions/unused"),
            Some("lint/svcsupp/style/noThing")
        ],
        "{diagnostics:#?}"
    );
    assert!(!format!("{:?}", diagnostics[0]).contains("Plugin:"));

    let skipped = project
        .workspace
        .pull_diagnostics(PullDiagnosticsParams {
            project_key: project.project_key,
            path: BiomePath::new("/project/a.svcsupp"),
            categories: RuleCategories::default(),
            only: Vec::new(),
            skip: vec![biome_configuration::analyzer::AnalyzerSelector::from_str("style").unwrap()],
            enabled_rules: Vec::new(),
            include_code_fix: false,
            inline_config: None,
            max_diagnostics: None,
            diagnostic_level: Severity::Hint,
            enforce_assist: false,
        })
        .unwrap();
    assert_eq!(skipped.diagnostics.len(), 1, "{skipped:#?}");
}

/// A syntax diagnostic below error severity is a lint result, not a parse
/// error, so it neither blocks formatting nor counts as an error.
#[test]
fn a_syntax_warning_is_not_a_parse_error() {
    let project = project(
        &guest_reporting(
            "svcsynwarn",
            vec![guest_diagnostic(GuestSeverity::Warning, "parse")],
        ),
        &[("/project/a.svcsynwarn", "abc")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcsynwarn");
    let result = project.pull("/project/a.svcsynwarn", None, Severity::Hint, false);
    assert_eq!((result.errors, result.warnings), (0, 1), "{result:#?}");
    assert_eq!(
        result.diagnostics[0]
            .category()
            .map(|category| category.name()),
        Some("parse")
    );
    assert_eq!(project.format("/project/a.svcsynwarn").unwrap(), "abc\n");
}

/// Styled spans become emphasis in the message and in the advices.
#[test]
fn styled_spans_become_markup() {
    let spans = vec![
        GuestSpan::plain("Use "),
        GuestSpan::code("thing"),
        GuestSpan::plain(" "),
        GuestSpan::emphasis("now"),
    ];
    let diagnostic = GuestDiagnostic::new(GuestSeverity::Warning, spans.clone())
        .with_category("lint/style/noThing")
        .with_advices(vec![biome_plugin_types::Advice::Log(
            biome_plugin_types::LogAdvice::new(biome_plugin_types::LogCategory::Info, spans),
        )]);
    let project = project(
        &guest_reporting("svcmarkup", vec![diagnostic]),
        &[("/project/a.svcmarkup", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcmarkup");
    let diagnostics = project.diagnostics("/project/a.svcmarkup");
    let json = serde_json::to_string(&diagnostics[0]).unwrap();
    for text in ["thing", "now"] {
        let emphasised = format!(r#"{{"elements":["Emphasis"],"content":"{text}"}}"#);
        assert_eq!(json.matches(&emphasised).count(), 2, "{json}");
    }
}

/// A lint guest whose diagnostic on `abc` has a fix that replaces `a` and a
/// suppression.
fn guest_with_actions(extension: &str, category: &str) -> TestGuest {
    let range = |start, end| biome_plugin_types::ByteRange::new(start, end).unwrap();
    let action = |kind: &str| {
        biome_plugin_types::Action::new(
            biome_plugin_types::ActionCategory::new(kind),
            biome_plugin_types::Applicability::Always,
            vec![GuestSpan::plain("Use x.")],
            vec![biome_plugin_types::TextEdit::new(range(0, 1), "x")],
        )
    };
    guest_reporting(
        extension,
        vec![
            guest_diagnostic(GuestSeverity::Warning, category)
                .with_range(range(0, 1))
                .with_actions(vec![
                    action("quickFix"),
                    action("quickFix.suppressRule.inline"),
                ]),
        ],
    )
}

fn pull_with_fixes(project: &Project, path: &str) -> Vec<biome_diagnostics::serde::Diagnostic> {
    project
        .workspace
        .pull_diagnostics(PullDiagnosticsParams {
            project_key: project.project_key,
            path: BiomePath::new(path),
            categories: RuleCategories::default(),
            only: Vec::new(),
            skip: Vec::new(),
            enabled_rules: Vec::new(),
            include_code_fix: true,
            inline_config: None,
            max_diagnostics: None,
            diagnostic_level: Severity::Hint,
            enforce_assist: false,
        })
        .unwrap()
        .diagnostics
}

/// The fixes of a guest diagnostic become code suggestions when the caller
/// asks for them, and the diagnostic is then fixable. Suppressions aren't
/// suggested.
#[test]
fn guest_fixes_become_code_suggestions() {
    let project = project(
        &guest_with_actions("svcsuggest", "lint/style/noThing"),
        &[("/project/a.svcsuggest", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcsuggest");
    let diagnostics = pull_with_fixes(&project, "/project/a.svcsuggest");
    assert!(
        diagnostics[0]
            .tags()
            .contains(biome_diagnostics::DiagnosticTags::FIXABLE)
    );
    let json = serde_json::to_string(&diagnostics[0]).unwrap();
    assert_eq!(json.matches("codeSuggestion").count(), 1, "{json}");
    assert!(json.contains("Safe fix: "), "{json}");

    let diagnostics = project.diagnostics("/project/a.svcsuggest");
    assert!(
        !diagnostics[0]
            .tags()
            .contains(biome_diagnostics::DiagnosticTags::FIXABLE)
    );
    let json = serde_json::to_string(&diagnostics[0]).unwrap();
    assert!(!json.contains("codeSuggestion"), "{json}");
}

/// Editors get the actions of the guest diagnostics around the cursor.
#[test]
fn editors_get_the_guest_actions_around_the_cursor() {
    use biome_rowan::{TextRange, TextSize};
    let project = project(
        &guest_with_actions("svcactions", "lint/style/noThing"),
        &[("/project/a.svcactions", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcactions");
    let pull = |start: u32| {
        project
            .workspace
            .pull_actions(crate::workspace::PullActionsParams {
                project_key: project.project_key,
                path: BiomePath::new("/project/a.svcactions"),
                range: Some(TextRange::empty(TextSize::from(start))),
                suppression_reason: None,
                only: Vec::new(),
                skip: Vec::new(),
                enabled_rules: Vec::new(),
                categories: RuleCategories::default(),
                inline_config: None,
                compute_actions: false,
            })
            .unwrap()
            .actions
    };
    let actions = pull(0);
    let kinds: Vec<_> = actions
        .iter()
        .map(|action| action.category.to_str().into_owned())
        .collect();
    assert_eq!(
        kinds,
        ["quickfix.biome", "quickfix.suppressRule.inline.biome"]
    );
    let suggestion = actions[0].suggestion.as_ref().unwrap();
    assert_eq!(suggestion.suggestion.new_string("abc\n"), "xbc\n");
    assert!(pull(3).is_empty());
}

#[test]
fn guest_action_kinds_map_to_biome_categories() {
    for (kind, expected) in [
        ("quickFix", "quickfix.biome"),
        ("quickFix.useThing", "quickfix.biome.useThing"),
        (
            "quickFix.suppressRule.inline",
            "quickfix.suppressRule.inline.biome",
        ),
        (
            "quickFix.suppressRule.topLevel",
            "quickfix.suppressRule.topLevel.biome",
        ),
        ("source.fixAll", "source.fixAll.biome"),
        ("source.fixAll.useThing", "source.fixAll.biome"),
        ("source", "source.biome"),
        ("source.sortThings", "source.biome.sortThings"),
        ("refactor", "refactor.biome"),
        ("refactor.extract", "refactor.extract.biome"),
        ("other", "other.biome"),
    ] {
        assert_eq!(super::action_category(kind).to_str(), expected, "{kind}");
    }
}

/// The formatter settings of the overrides that include a file reach the
/// plugin as the override configuration of the call.
#[test]
fn formatter_overrides_reach_the_plugin() {
    let project = project_with(
        &plain_guest("svcfmtover"),
        &[
            ("/project/a.svcfmtover", "?"),
            ("/project/generated/b.svcfmtover", "?"),
        ],
        Configuration {
            plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(entry())])),
            overrides: Some(Overrides(vec![OverridePattern {
                includes: Some(OverrideGlobs::Globs(Box::new([
                    biome_glob::NormalizedGlob::from_str("generated/**").unwrap(),
                ]))),
                formatter: Some(OverrideFormatterConfiguration {
                    line_width: Some(biome_formatter::LineWidth::try_from(100u16).unwrap()),
                    indent_style: Some(biome_formatter::IndentStyle::Tab),
                    ..Default::default()
                }),
                ..OverridePattern::default()
            }])),
            ..Default::default()
        },
    )
    .unwrap();
    project.open("/project/a.svcfmtover");
    project.open("/project/generated/b.svcfmtover");
    assert_eq!(echo(&project, "/project/a.svcfmtover")[1], "");
    assert_eq!(
        echo(&project, "/project/generated/b.svcfmtover")[1],
        r#"{"lineWidth":100,"useTabs":true}"#
    );
}

/// The Biome settings a plugin asks for in `globalKeys` reach it as plugin
/// options, unless the user sets the option, and overrides of them reach it
/// in the override configuration.
#[test]
fn global_keys_reach_the_plugin_as_options() {
    let lint_info = LintInfo::new("svcglobal", "Sample")
        .with_global_keys(vec![biome_plugin_types::GlobalKey::TrailingNewline]);
    let mut guest = TestGuest::with_lint(&lint_info, &Analysis::new());
    guest.add(
        "matching",
        br#"{"fileExtensions":["svcglobal"],"fileNames":[]}"#,
    );
    let project = project_with(
        &guest,
        &[
            ("/project/a.svcglobal", "?"),
            ("/project/generated/b.svcglobal", "?"),
        ],
        Configuration {
            plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(entry())])),
            formatter: Some(biome_configuration::FormatterConfiguration {
                trailing_newline: Some(false.into()),
                format_with_errors: Some(true.into()),
                ..Default::default()
            }),
            overrides: Some(Overrides(vec![OverridePattern {
                includes: Some(OverrideGlobs::Globs(Box::new([
                    biome_glob::NormalizedGlob::from_str("generated/**").unwrap(),
                ]))),
                formatter: Some(OverrideFormatterConfiguration {
                    trailing_newline: Some(true.into()),
                    ..Default::default()
                }),
                ..OverridePattern::default()
            }])),
            ..Default::default()
        },
    )
    .unwrap();
    project.open("/project/a.svcglobal");
    project.open("/project/generated/b.svcglobal");
    let lines = echo(&project, "/project/a.svcglobal");
    assert_eq!(lines[1], "");
    assert_eq!(
        lines[2],
        r#"{"plugin":{"trailingNewline":false},"global":{}}"#
    );
    assert_eq!(
        echo(&project, "/project/generated/b.svcglobal")[1],
        r#"{"trailingNewline":true}"#
    );
}

/// An error without a category is a syntax error, so it is reported once, by
/// `parse`, and not again as a lint result.
#[test]
fn an_uncategorised_error_is_reported_once() {
    let error = GuestDiagnostic::new(GuestSeverity::Error, vec![GuestSpan::plain("A thing.")]);
    let project = project(
        &guest_reporting("svcnocat", vec![error]),
        &[("/project/a.svcnocat", "abc")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcnocat");
    let result = project.pull("/project/a.svcnocat", None, Severity::Hint, false);
    assert_eq!(
        (result.errors, result.diagnostics.len()),
        (1, 1),
        "{result:#?}"
    );
}

/// Additive plugins follow the same switches as the plugin of the file: with
/// the top-level formatter off, only the one whose own switch is on runs.
#[test]
fn additive_plugins_follow_their_formatter_switches() {
    let switched_on = |path: &str| {
        PluginConfiguration::PathWithOptions(PluginWithOptions {
            path: path.to_string(),
            formatter: Some(PluginToolSwitch {
                enabled: Some(true),
            }),
            ..Default::default()
        })
    };
    let project = project_with_modules(
        &[
            ("/project/main.wasm", &keyed_guest("svcswmain", "svcsw")),
            (
                "/project/on.wasm",
                &additive_guest("svcswon", "svcsw", "[on]"),
            ),
            (
                "/project/off.wasm",
                &additive_guest("svcswoff", "svcsw", "[off]"),
            ),
        ],
        &[("/project/a.svcsw", "abc")],
        Configuration {
            plugins: Some(Plugins(vec![
                switched_on("./main.wasm"),
                switched_on("./on.wasm"),
                PluginConfiguration::Path("./off.wasm".to_string()),
            ])),
            formatter: Some(biome_configuration::FormatterConfiguration {
                enabled: Some(false.into()),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .unwrap();
    project.open("/project/a.svcsw");
    assert_eq!(project.format("/project/a.svcsw").unwrap(), "abc\n[on]");
}

/// In safe mode, the unsafe fixes of the diagnostics that remain after
/// `fix_all` are counted as skipped. Suppressions aren't fixes.
#[test]
fn unapplied_unsafe_fixes_are_counted() {
    let range = |start, end| biome_plugin_types::ByteRange::new(start, end).unwrap();
    let action = |kind: &str| {
        biome_plugin_types::Action::new(
            biome_plugin_types::ActionCategory::new(kind),
            biome_plugin_types::Applicability::MaybeIncorrect,
            vec![GuestSpan::plain("Use x.")],
            vec![biome_plugin_types::TextEdit::new(range(0, 1), "x")],
        )
    };
    let guest = guest_reporting(
        "svcskipfix",
        vec![
            guest_diagnostic(GuestSeverity::Warning, "lint/style/noThing")
                .with_range(range(0, 1))
                .with_actions(vec![
                    action("quickFix"),
                    action("quickFix.suppressRule.inline"),
                ]),
            guest_diagnostic(GuestSeverity::Warning, "parse")
                .with_range(range(0, 1))
                .with_actions(vec![action("quickFix")]),
            guest_diagnostic(GuestSeverity::Error, "assist/source/sort")
                .with_range(range(0, 1))
                .with_actions(vec![action("quickFix")]),
        ],
    );
    let project = project(&guest, &[("/project/a.svcskipfix", "abc\n")], entry()).unwrap();
    project.open("/project/a.svcskipfix");
    let fix = |fix_file_mode| {
        project
            .workspace
            .fix_file(FixFileParams {
                project_key: project.project_key,
                path: BiomePath::new("/project/a.svcskipfix"),
                fix_file_mode,
                should_format: false,
                only: Vec::new(),
                skip: Vec::new(),
                enabled_rules: Vec::new(),
                rule_categories: lint_only(),
                suppression_reason: None,
                inline_config: None,
            })
            .unwrap()
    };
    let safe = fix(FixFileMode::SafeFixes);
    assert_eq!(safe.errors, 0);
    assert_eq!(safe.skipped_suggested_fixes, 2);
    assert_eq!(
        fix(FixFileMode::SafeAndUnsafeFixes).skipped_suggested_fixes,
        0
    );
}

fn selectors(selectors: &[&str]) -> Vec<AnalyzerSelector> {
    selectors
        .iter()
        .map(|selector| AnalyzerSelector::from_str(selector).unwrap())
        .collect()
}

/// `only` with a rule of the plugin's language runs the plugin, and a rule
/// of another language or a built-in rule doesn't.
#[test]
fn only_selects_rules_by_language() {
    let project = project_with_modules(
        &[
            ("/project/only.wasm", &lint_guest("svconly")),
            ("/project/other.wasm", &lint_guest("svcother")),
        ],
        &[("/project/a.svconly", "abc\n")],
        plugins(&["./only.wasm", "./other.wasm"]),
    )
    .unwrap();
    project.open("/project/a.svconly");
    let count = |only: &[&str]| {
        project
            .workspace
            .pull_diagnostics(PullDiagnosticsParams {
                project_key: project.project_key,
                path: BiomePath::new("/project/a.svconly"),
                categories: RuleCategories::default(),
                only: selectors(only),
                skip: Vec::new(),
                enabled_rules: Vec::new(),
                include_code_fix: false,
                inline_config: None,
                max_diagnostics: None,
                diagnostic_level: Severity::Hint,
                enforce_assist: false,
            })
            .unwrap()
            .diagnostics
            .len()
    };
    assert_eq!(count(&["svconly/style/noThing"]), 1);
    assert_eq!(count(&["svcother/style/noThing"]), 0);
    assert_eq!(count(&["style/useConst"]), 0);
}

/// The plugin gets the rules of its language that `only` and `skip` select.
#[test]
fn the_request_names_the_selected_rules() {
    let fs = MemoryFileSystem::default();
    fs.insert(
        Utf8PathBuf::from("/project/plugin.wasm"),
        lint_guest("svcreq").bytes(),
    );
    let mut settings = crate::settings::Settings::default();
    settings
        .merge_with_configuration(
            Configuration {
                plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(entry())])),
                ..Default::default()
            },
            Some(Utf8PathBuf::from("/project")),
            vec![],
        )
        .unwrap();
    let (plugins, diagnostics) =
        super::load_language_plugins(&fs, Utf8Path::new("/project"), &settings);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let request = plugins.languages[0].lint_request(
        vec![AnalysisCategory::Lint],
        &selectors(&[
            "svcreq/style/noThing",
            "svcother/style/noThing",
            "style/useConst",
        ]),
        &selectors(&["svcreq/style/noOther"]),
        None,
    );
    assert_eq!(request.only, ["style/noThing"]);
    assert_eq!(request.skip, ["style/noOther"]);
}

/// A selector whose language no loaded plugin provides, such as a mistyped
/// `lint/` prefix, is an error instead of selecting nothing.
#[test]
fn a_selector_of_an_unknown_language_is_an_error() {
    let project = project(
        &lint_guest("svcunknown"),
        &[
            ("/project/a.svcunknown", "abc\n"),
            ("/project/b.json", "{}"),
        ],
        entry(),
    )
    .unwrap();
    for path in ["/project/a.svcunknown", "/project/b.json"] {
        project.open(path);
        let result = project.workspace.pull_diagnostics(PullDiagnosticsParams {
            project_key: project.project_key,
            path: BiomePath::new(path),
            categories: RuleCategories::default(),
            only: selectors(&["lnit/suspicious/noDebugger"]),
            skip: Vec::new(),
            enabled_rules: Vec::new(),
            include_code_fix: false,
            inline_config: None,
            max_diagnostics: None,
            diagnostic_level: Severity::Hint,
            enforce_assist: false,
        });
        assert!(
            matches!(result, Err(crate::WorkspaceError::UnknownPluginLanguage(_))),
            "{path}: {result:?}"
        );
    }
}

/// With the formatter of a file's language off, the additive plugins whose
/// formatter is on still format the file, from its code as it is.
#[test]
fn additive_plugins_format_when_the_language_formatter_is_off() {
    let switched_on = |path: &str| {
        PluginConfiguration::PathWithOptions(PluginWithOptions {
            path: path.to_string(),
            formatter: Some(PluginToolSwitch {
                enabled: Some(true),
            }),
            ..Default::default()
        })
    };
    // The owner formats ranges, and fails when it does.
    let mut main = keyed_guest("svcoffmain", "svcoffown");
    main.add(
        "info",
        br#"{"name":"test-plugin","version":"1.0.0","configKey":"svcoffmain","helpUrl":"","configSchemaUrl":"","supportsRangeFormatting":true}"#,
    );
    main.set_range_formatting();
    let project = project_with_modules(
        &[
            ("/project/main.wasm", &main),
            (
                "/project/json.wasm",
                &additive_guest("svcjsonadd", "jsonc", "// a\n"),
            ),
            (
                "/project/yaml.wasm",
                &additive_guest("svcoffyaml", "yaml", "# a\n"),
            ),
            (
                "/project/own.wasm",
                &additive_guest("svcoffadd", "svcoffown", "[add]"),
            ),
        ],
        &[
            ("/project/a.jsonc", "{ \"a\":1 }\n"),
            ("/project/b.svcoffown", "abc"),
            ("/project/c.yaml", "a:   1\n"),
        ],
        Configuration {
            plugins: Some(Plugins(vec![
                PluginConfiguration::Path("./main.wasm".to_string()),
                switched_on("./json.wasm"),
                switched_on("./yaml.wasm"),
                switched_on("./own.wasm"),
            ])),
            formatter: Some(biome_configuration::FormatterConfiguration {
                enabled: Some(false.into()),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .unwrap();
    project.open("/project/a.jsonc");
    project.open("/project/b.svcoffown");
    assert!(project.formats("/project/a.jsonc"));
    assert_eq!(
        project.format("/project/a.jsonc").unwrap(),
        "{ \"a\":1 }\n// a\n"
    );
    assert_eq!(project.format("/project/b.svcoffown").unwrap(), "abc[add]");
    // Range formatting formats the whole file with the additive plugins
    // alone, and formatting on type leaves the file as it is.
    let range = |path: &str| {
        project
            .workspace
            .format_range(crate::workspace::FormatRangeParams {
                project_key: project.project_key,
                path: BiomePath::new(path),
                range: biome_rowan::TextRange::new(0.into(), 1.into()),
                inline_config: None,
            })
            .unwrap()
            .into_code()
    };
    assert_eq!(range("/project/a.jsonc"), "{ \"a\":1 }\n// a\n");
    assert_eq!(range("/project/b.svcoffown"), "abc[add]");
    // YAML has no range formatter, which additive plugins don't need.
    project.open("/project/c.yaml");
    assert_eq!(range("/project/c.yaml"), "a:   1\n# a\n");
    // Additive plugins don't format on type, so neither does a file that
    // only they format, whether its language formats on type or not.
    for path in ["/project/a.jsonc", "/project/c.yaml"] {
        let on_type = project
            .workspace
            .format_on_type(crate::workspace::FormatOnTypeParams {
                project_key: project.project_key,
                path: BiomePath::new(path),
                offset: 1.into(),
                inline_config: None,
            })
            .unwrap();
        assert_eq!(on_type.as_code(), "", "{path}");
    }
}

/// An uncategorised error of a lint answer is dropped only when `parse`
/// reported the same error, so a guest that gives it only for lint requests
/// still has it reported.
#[test]
fn uncategorised_lint_errors_are_dropped_only_when_parse_reported_them() {
    let range = biome_plugin_types::ByteRange::new(1, 3).unwrap();
    let error = GuestDiagnostic::new(GuestSeverity::Error, vec![GuestSpan::plain("Bad.")])
        .with_range(range);
    let parsed = biome_parser::diagnostic::ParseDiagnostic::new(
        "Bad.",
        biome_rowan::TextRange::new(1.into(), 3.into()),
    );
    let elsewhere = biome_parser::diagnostic::ParseDiagnostic::new(
        "Bad.",
        biome_rowan::TextRange::new(0.into(), 1.into()),
    );
    assert!(super::reported_by_parse(&error, &[parsed]));
    assert!(!super::reported_by_parse(&error, &[elsewhere]));
    assert!(!super::reported_by_parse(&error, &[]));
}

/// Pulls the diagnostics of `path` with `only`.
fn pull_only(
    project: &Project,
    path: &str,
    only: &[&str],
) -> Result<PullDiagnosticsResult, crate::WorkspaceError> {
    project.workspace.pull_diagnostics(PullDiagnosticsParams {
        project_key: project.project_key,
        path: BiomePath::new(path),
        categories: RuleCategories::default(),
        only: selectors(only),
        skip: Vec::new(),
        enabled_rules: Vec::new(),
        include_code_fix: false,
        inline_config: None,
        max_diagnostics: None,
        diagnostic_level: Severity::Hint,
        enforce_assist: false,
    })
}

/// A selector of a language that the nested configuration of one package
/// loads selects nothing in the files of the other configurations instead of
/// failing there.
#[test]
fn a_selector_of_a_language_of_a_nested_configuration_is_accepted() {
    let project = project_with_modules(
        &[("/project/pkg/plugin.wasm", &lint_guest("svcnested"))],
        &[
            ("/project/pkg/a.svcnested", "abc\n"),
            ("/project/b.json", "{}"),
        ],
        Configuration::default(),
    )
    .unwrap();
    project
        .workspace
        .update_settings(UpdateSettingsParams {
            project_key: project.project_key,
            configuration: Configuration {
                root: Some(false.into()),
                plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(entry())])),
                ..Default::default()
            },
            workspace_directory: Some(BiomePath::new("/project/pkg")),
            extended_configurations: Default::default(),
            module_graph_resolution_kind: ModuleGraphResolutionKind::None,
        })
        .unwrap();
    project.open("/project/b.json");
    let result = pull_only(&project, "/project/b.json", &["svcnested/style/noThing"]).unwrap();
    assert!(result.diagnostics.is_empty(), "{result:#?}");
}

/// A selector of a language that only another workspace loads is an error:
/// the registry of languages is shared by the process, the selector isn't.
#[test]
fn a_selector_of_a_language_of_another_workspace_is_an_error() {
    let _elsewhere = project(
        &lint_guest("svcelsewhere"),
        &[("/project/a.svcelsewhere", "abc\n")],
        entry(),
    )
    .unwrap();
    let project = project(
        &plain_guest("svcelsewhereother"),
        &[("/project/b.json", "{}")],
        entry(),
    )
    .unwrap();
    project.open("/project/b.json");
    let result = pull_only(&project, "/project/b.json", &["svcelsewhere/style/noThing"]);
    assert!(
        matches!(result, Err(crate::WorkspaceError::UnknownPluginLanguage(_))),
        "{result:?}"
    );
}

/// A rule that the plugin doesn't declare gets the generic category, even
/// when it is named like one of Biome's rules.
#[test]
fn an_undeclared_rule_gets_the_plugin_category() {
    let project = project(
        &guest_reporting(
            "svcundeclared",
            vec![guest_diagnostic(
                GuestSeverity::Warning,
                "lint/style/useConst",
            )],
        ),
        &[("/project/a.svcundeclared", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcundeclared");
    let diagnostics = project.diagnostics("/project/a.svcundeclared");
    assert_eq!(
        diagnostics[0].category().map(|category| category.name()),
        Some("plugin"),
        "{diagnostics:#?}"
    );
}

/// A declared lint rule reported as an assist action gets the generic
/// category, because the plugin declares no such action.
#[test]
fn a_rule_reported_with_another_kind_gets_the_plugin_category() {
    let project = project(
        &guest_reporting(
            "svcwrongkind",
            vec![guest_diagnostic(
                GuestSeverity::Information,
                "assist/style/noThing",
            )],
        ),
        &[("/project/a.svcwrongkind", "abc\n")],
        entry(),
    )
    .unwrap();
    project.open("/project/a.svcwrongkind");
    let diagnostics = project.diagnostics("/project/a.svcwrongkind");
    assert_eq!(
        diagnostics[0].category().map(|category| category.name()),
        Some("plugin"),
        "{diagnostics:#?}"
    );
}

#[test]
fn rejected_duplicate_plugin_does_not_register_its_other_languages() {
    let first = lint_guest("svcdupfirst");
    let mut second = TestGuest::with_lint(
        &LintInfo::new("svcdupother", "Other")
            .with_languages(vec![LanguageInfo::new("svcdupfirst", "Dup")]),
        &Analysis::new(),
    );
    second.add(
        "matching",
        br#"{"fileExtensions":["svcdupother","svcdupfirst"],"fileNames":[]}"#,
    );
    let result = project_with_modules(
        &[
            ("/project/first.wasm", &first),
            ("/project/second.wasm", &second),
        ],
        &[],
        Configuration {
            plugins: Some(Plugins(vec![
                PluginConfiguration::Path("./first.wasm".into()),
                PluginConfiguration::Path("./second.wasm".into()),
            ])),
            ..Default::default()
        },
    );
    assert!(result.is_err());
    assert!(PluginLanguageId::from_key("svcdupfirst").is_some());
    assert!(PluginLanguageId::from_key("svcdupother").is_none());
}

#[test]
fn editor_settings_enable_a_plugin_owned_formatter() {
    let path = "/project/a.svcplain";
    let formatter = |enabled: bool| {
        Some(biome_configuration::FormatterConfiguration {
            enabled: Some(enabled.into()),
            ..Default::default()
        })
    };
    let guest = keyed_guest("svcPlain", "svcplain");
    let project = project_with(
        &guest,
        &[],
        Configuration {
            formatter: formatter(false),
            ..plugins(&["./plugin.wasm"])
        },
    )
    .unwrap();
    let inline_config = Some(Box::new(Configuration {
        formatter: formatter(true),
        ..Default::default()
    }));
    project.open_editor(path, "abc", inline_config.clone());
    let printed = project
        .workspace
        .format_file(FormatFileParams {
            project_key: project.project_key,
            path: BiomePath::new(path),
            inline_config,
        })
        .unwrap();
    assert_eq!(printed.as_code(), "abc\n");
}

#[test]
fn syntax_diagnostics_do_not_require_lint_rules() {
    let mut guest = keyed_guest("svcPlain", "svcplain");
    let error = GuestDiagnostic::new(
        GuestSeverity::Error,
        vec![GuestSpan::plain("Invalid syntax")],
    )
    .with_category("parse");
    guest.add(
        "syntax",
        &serde_json::to_vec(&Analysis::new().with_diagnostics(vec![error])).unwrap(),
    );
    let path = "/project/a.svcplain";
    let project = project(&guest, &[(path, "abc")], entry()).unwrap();
    project.open(path);
    assert_eq!(project.diagnostics(path).len(), 1);
}

#[test]
fn an_override_can_enable_the_only_additive_formatter() {
    let path = "/project/generated/a.svcoff2";
    let guest = additive_guest("svcofffirst", "svcoff2", "[first]");
    let mut configuration = Configuration {
        plugins: Some(Plugins(vec![PluginConfiguration::PathWithOptions(
            PluginWithOptions {
                formatter: Some(PluginToolSwitch {
                    enabled: Some(false),
                }),
                ..entry()
            },
        )])),
        overrides: Some(Overrides(vec![OverridePattern {
            includes: Some(OverrideGlobs::Globs(Box::new([
                biome_glob::NormalizedGlob::from_str("generated/**").unwrap(),
            ]))),
            formatter: Some(OverrideFormatterConfiguration {
                enabled: Some(true.into()),
                ..Default::default()
            }),
            ..Default::default()
        }])),
        ..Default::default()
    };
    let project = project_with(&guest, &[(path, "abc")], configuration.clone()).unwrap();
    project.open(path);
    assert!(project.formats(path));
    assert_eq!(project.format(path).unwrap(), "abc[first]");
    configuration.overrides = None;
    project
        .workspace
        .update_settings(UpdateSettingsParams {
            project_key: project.project_key,
            configuration,
            workspace_directory: Some(BiomePath::new("/project")),
            extended_configurations: Default::default(),
            module_graph_resolution_kind: ModuleGraphResolutionKind::None,
        })
        .unwrap();
    assert!(!project.formats(path));
}

#[test]
fn lint_only_guest_preserves_errors_when_no_fix_is_available() {
    let mut guest = guest_reporting(
        "svcmax",
        vec![
            guest_diagnostic(GuestSeverity::Error, "lint/style/noThing"),
            guest_diagnostic(GuestSeverity::Error, "assist/source/sort"),
        ],
    );
    guest.disable_fixes();
    let path = "/project/a.svcmax";
    let project = project(&guest, &[(path, "abc")], entry()).unwrap();
    project.open(path);
    let result = project
        .workspace
        .fix_file(FixFileParams {
            project_key: project.project_key,
            path: BiomePath::new(path),
            fix_file_mode: FixFileMode::SafeFixes,
            should_format: false,
            only: vec![],
            skip: vec![],
            enabled_rules: vec![],
            rule_categories: lint_only(),
            suppression_reason: None,
            inline_config: None,
        })
        .unwrap();
    assert_eq!(result.code, "abc");
    assert_eq!(result.errors, 1);
}

#[test]
fn inline_formatter_options_reach_whole_file_and_range_calls() {
    let path = "/project/a.svcplain";
    let mut guest = keyed_guest("svcPlain", "svcplain");
    guest.add("info", br#"{"name":"test-plugin","version":"1.0.0","configKey":"svcPlain","helpUrl":"","configSchemaUrl":"","supportsRangeFormatting":true}"#);
    guest.set_range_formatting();
    let config = |width: u16| Configuration {
        formatter: Some(biome_configuration::FormatterConfiguration {
            line_width: Some(biome_formatter::LineWidth::try_from(width).unwrap()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let project = project_with(
        &guest,
        &[],
        Configuration {
            plugins: plugins(&["./plugin.wasm"]).plugins,
            ..config(80)
        },
    )
    .unwrap();
    let inline_config = Some(Box::new(config(100)));
    project.open_editor(path, "?abc", inline_config.clone());
    let whole = project
        .workspace
        .format_file(FormatFileParams {
            project_key: project.project_key,
            path: BiomePath::new(path),
            inline_config: inline_config.clone(),
        })
        .unwrap();
    let range = project
        .workspace
        .format_range(crate::workspace::FormatRangeParams {
            project_key: project.project_key,
            path: BiomePath::new(path),
            range: biome_rowan::TextRange::new(0.into(), 1.into()),
            inline_config: inline_config.clone(),
        })
        .unwrap();
    let fixed = project
        .workspace
        .fix_file(FixFileParams {
            project_key: project.project_key,
            path: BiomePath::new(path),
            fix_file_mode: FixFileMode::SafeFixes,
            should_format: true,
            only: vec![],
            skip: vec![],
            enabled_rules: vec![],
            rule_categories: lint_only(),
            suppression_reason: None,
            inline_config,
        })
        .unwrap();
    assert_eq!(fixed.code, whole.as_code());
    for output in [whole, range] {
        assert_eq!(
            output.as_code().lines().nth(1),
            Some(r#"{"lineWidth":100}"#),
            "{output:?}"
        );
    }
}

#[test]
fn syntax_only_warnings_do_not_block_formatting() {
    let mut guest = keyed_guest("svcPlain", "svcplain");
    guest.add(
        "syntax",
        &serde_json::to_vec(
            &Analysis::new()
                .with_diagnostics(vec![guest_diagnostic(GuestSeverity::Warning, "parse")]),
        )
        .unwrap(),
    );
    let lint_guest = guest_with_actions("svcsynwarn", "parse");
    for (guest, path, actions) in [
        (&guest, "/project/a.svcplain", false),
        (&lint_guest, "/project/a.svcsynwarn", false),
        (&lint_guest, "/project/a.svcsynwarn", true),
    ] {
        let project = project(guest, &[(path, "abc")], entry()).unwrap();
        project.open(path);
        let result = project
            .workspace
            .pull_diagnostics(PullDiagnosticsParams {
                project_key: project.project_key,
                path: BiomePath::new(path),
                categories: RuleCategoriesBuilder::default().with_syntax().build(),
                only: vec![],
                skip: vec![],
                enabled_rules: vec![],
                include_code_fix: actions,
                inline_config: None,
                max_diagnostics: None,
                diagnostic_level: Severity::Hint,
                enforce_assist: false,
            })
            .unwrap();
        assert_eq!((result.errors, result.warnings), (0, 1), "{result:#?}");
        assert_eq!(
            result.diagnostics[0]
                .tags()
                .contains(biome_diagnostics::DiagnosticTags::FIXABLE),
            actions
        );
        assert_eq!(project.format(path).unwrap(), "abc\n");
    }
}

#[test]
fn syntax_diagnostics_dropped_by_the_host_are_counted() {
    let mut guest = keyed_guest("svcPlain", "svcplain");
    let hint = GuestDiagnostic::new(GuestSeverity::Hint, Vec::new()).with_category("parse");
    guest.add(
        "syntax",
        &serde_json::to_vec(&Analysis::new().with_diagnostics(vec![hint; 1005])).unwrap(),
    );
    let path = "/project/a.svcplain";
    let project = project(&guest, &[(path, "abc")], entry()).unwrap();
    project.open(path);
    let result = project.pull(path, None, Severity::Hint, false);
    assert_eq!(result.diagnostics.len(), 1000);
    assert_eq!(result.skipped_diagnostics, 5);
}

#[test]
fn fixes_count_remaining_syntax_errors() {
    let guest = guest_reporting(
        "svcmax",
        vec![
            guest_diagnostic(GuestSeverity::Error, "parse"),
            GuestDiagnostic::new(
                GuestSeverity::Error,
                vec![GuestSpan::plain("Invalid syntax")],
            ),
        ],
    );
    let path = "/project/a.svcmax";
    let project = project(&guest, &[(path, "abc")], entry()).unwrap();
    project.open(path);
    let result = project
        .workspace
        .fix_file(FixFileParams {
            project_key: project.project_key,
            path: BiomePath::new(path),
            fix_file_mode: FixFileMode::SafeFixes,
            should_format: false,
            only: vec![],
            skip: vec![],
            enabled_rules: vec![],
            rule_categories: RuleCategoriesBuilder::default()
                .with_syntax()
                .with_assist()
                .build(),
            suppression_reason: None,
            inline_config: None,
        })
        .unwrap();
    assert_eq!(result.errors, 2);
}

#[test]
fn fix_file_counts_parse_errors_introduced_by_formatting() {
    for (path, extension, input, suffix) in [
        ("/project/file.ts", "ts", "const x = 1;\n", "const =\n"),
        #[cfg(feature = "lang_md")]
        (
            "/project/file.md",
            "md",
            "# Title\n",
            "\n~~~js\nconst =\n~~~\n",
        ),
    ] {
        let guest = additive_guest("svctsafter", extension, suffix);
        let project = project_with(
            &guest,
            &[(path, input)],
            Configuration {
                #[cfg(feature = "lang_md")]
                markdown: Some(biome_configuration::MarkdownConfiguration {
                    analyze_embeds: Some(true.into()),
                    ..Default::default()
                }),
                ..plugins(&["./plugin.wasm"])
            },
        )
        .unwrap();
        project.open(path);
        let result = project
            .workspace
            .fix_file(FixFileParams {
                project_key: project.project_key,
                path: BiomePath::new(path),
                fix_file_mode: FixFileMode::SafeFixes,
                should_format: true,
                only: vec![],
                skip: vec![],
                enabled_rules: vec![],
                rule_categories: RuleCategories::default(),
                suppression_reason: None,
                inline_config: None,
            })
            .unwrap();
        assert!(result.code.contains("const ="));
        assert!(result.errors > 0);
    }
}
