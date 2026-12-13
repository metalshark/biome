use biome_analyze::RuleCategories;
use std::collections::BTreeMap;
use std::sync::Arc;

use std::str::FromStr;

use biome_configuration::{
    Configuration, OverrideFormatterConfiguration, OverrideGlobs, OverridePattern, Overrides,
};
use biome_diagnostics::{Diagnostic, Severity};
use biome_fs::{BiomePath, MemoryFileSystem};
use biome_languages::PluginLanguageId;
use biome_plugin_host::testing::TestGuest;
use biome_plugin_loader::{
    PluginConfiguration, PluginLanguageSwitches, PluginToolSwitch, PluginWithOptions, Plugins,
};
use biome_plugin_types::{
    Analysis, Diagnostic as GuestDiagnostic, LanguageInfo, LintInfo, RuleInfo,
    Severity as GuestSeverity, Span as GuestSpan,
};
use camino::Utf8PathBuf;

use crate::Workspace;
use crate::projects::ProjectKey;
use crate::settings::ModuleGraphResolutionKind;
use crate::workspace::{
    FeaturesBuilder, FileContent, FormatFileParams, GetSyntaxTreeParams, IgnoreKind,
    OpenFileParams, OpenProjectParams, OpenProjectResult, PullDiagnosticsParams,
    PullDiagnosticsResult, SupportsFeatureParams, UpdateSettingsParams, server,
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
                categories: biome_analyze::RuleCategoriesBuilder::default()
                    .with_syntax()
                    .build(),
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
            inline_config,
        })
        .unwrap();
    for output in [whole, range] {
        assert_eq!(
            output.as_code().lines().nth(1),
            Some(r#"{"lineWidth":100}"#),
            "{output:?}"
        );
    }
}
