//! Files in languages provided by plugins.
//!
//! A language plugin is a dprint plugin, optionally with Biome's lint
//! extension, compiled to WebAssembly. The plugin keeps its own syntax tree,
//! so the workspace stores a stand-in tree holding the text
//! ([`PluginRoot`]) and every operation sends the text to the plugin.
//!
//! The capabilities below are the same for every plugin language; each
//! function finds the plugin for the file's language in the settings it
//! receives and reports an error when the plugin lacks the capability.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use biome_configuration::bool::Bool;
use biome_console::{MarkupBuf, markup};
use biome_diagnostics::Severity;
use biome_formatter::rowan::Printed;
use biome_formatter::{IndentStyle, LineEnding};
use biome_fs::BiomePath;
use biome_languages::plugin::{LanguageKey, PluginLanguageEntry};
use biome_parser::AnyParse;
use biome_parser::NodeParse;
use biome_parser::db::AnalyzedSource;
use biome_parser::diagnostic::ParseDiagnostic;
use biome_plugin_host::syntax::PluginRoot;
use biome_plugin_host::{
    CallError, ConfiguredPlugin, DebugKind, FormatOutcome, GlobalConfig, LanguageRuntime,
    LoadedPlugin, NewLineKind, PluginConfig,
};
use biome_plugin_loader::{
    OptionIssue, PluginDiagnostic, PluginLanguageSwitches, PluginToolSwitch, read_language_plugin,
};
use biome_plugin_types::{ByteRange, GlobalKey, LanguageInfo, Span, SpanStyle};
use biome_resolver::FsWithResolverProxy;
use biome_rowan::{AstNode, NodeCache, SendNode, TextRange, TextSize};
use biome_string_case::StrLikeExtension;
use camino::{Utf8Path, Utf8PathBuf};
use serde_json::{Map, Value};

use super::{
    AnalyzerCapabilities, Capabilities, DebugCapabilities, DocumentFileSource, EditorCapabilities,
    EnabledForPath, ExtensionHandler, FormatterCapabilities, ParseResult, ParsedOrigin,
    ParserCapabilities, SearchCapabilities, format_on_type_noop,
};
use crate::WorkspaceError;
use crate::db::WorkspaceDb;
use crate::diagnostics::LanguagePluginError;
use crate::settings::{
    FormatSettings, OverrideSettingPattern, Settings, SettingsWithEditor, check_feature_activity,
};
use crate::workspace::GetSyntaxTreeResult;

/// The language plugins loaded for one set of settings.
#[derive(Clone, Debug, Default)]
pub struct LanguagePlugins {
    languages: Arc<[LanguagePlugin]>,
}

impl LanguagePlugins {
    /// Global detection includes claims from other projects. Prefer local
    /// exact names, then extensions.
    fn resolve(&self, path: &Utf8Path) -> Option<&LanguagePlugin> {
        let name = path.file_name()?;
        self.languages
            .iter()
            .find(|plugin| plugin.language.claims_file_name(name))
            .or_else(|| self.languages.iter().find(|plugin| plugin.claims(path)))
    }
}

/// A loaded language plugin with its configuration and switches.
#[derive(Clone, Debug)]
struct LanguagePlugin {
    plugin: ConfiguredPlugin,
    origin: Utf8PathBuf,
    language: PluginLanguageEntry,
    /// The switches of the plugin's entry, or of its language in the entry,
    /// unset when the configuration leaves them out.
    formatter: Option<bool>,
}

impl LanguagePlugin {
    fn claims(&self, path: &Utf8Path) -> bool {
        path.file_name()
            .is_some_and(|name| self.language.claims_file_name(name))
            || path
                .extension()
                .is_some_and(|extension| self.language.claims_extension(extension))
    }

    fn name(&self) -> String {
        let info = self.plugin.plugin().info();
        format!("{} {}", info.name, info.version)
    }

    fn error(&self, error: CallError) -> WorkspaceError {
        WorkspaceError::LanguagePlugin(LanguagePluginError {
            plugin: self.name(),
            reason: error.to_string(),
        })
    }
}

/// Compiled modules, keyed by the SHA-256 of their bytes, so a settings
/// reload does not compile an unchanged module again.
fn module_cache() -> &'static Mutex<BTreeMap<String, LoadedPlugin>> {
    static CACHE: OnceLock<Mutex<BTreeMap<String, LoadedPlugin>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// Loads the language plugins listed in the top-level `plugins` of
/// `settings` and registers their languages.
///
/// Every failure is returned as a diagnostic; a plugin that fails is left out.
/// A language plugin listed in `overrides` is an error: it would apply to
/// every file it claims, whatever the override's `includes` say.
pub(crate) fn load_language_plugins(
    fs: &dyn FsWithResolverProxy,
    base_path: &Utf8Path,
    settings: &Settings,
) -> (LanguagePlugins, Vec<PluginDiagnostic>) {
    // Drop the modules no live settings use any more.
    module_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|_, plugin| plugin.handle_count() > 1);

    let mut loaded: Vec<LanguagePlugin> = Vec::new();
    let mut diagnostics = Vec::new();
    for entry in settings
        .override_settings
        .patterns
        .iter()
        .flat_map(|pattern| pattern.plugins.iter())
        .filter(|entry| entry.is_language_plugin())
    {
        diagnostics.push(PluginDiagnostic::invalid_manifest(
            markup! {
                "The language plugin "<Emphasis>{entry.path()}</Emphasis>" is listed in \"overrides\". A language plugin applies to every file it claims, so list it in the top-level \"plugins\" instead."
            },
            None,
        ));
    }
    for entry in settings
        .plugins
        .iter()
        .filter(|entry| entry.is_language_plugin())
    {
        match load_one(
            fs,
            base_path,
            entry,
            &settings.formatter,
            loaded.iter(),
            &mut diagnostics,
        ) {
            Ok(languages) => {
                loaded.extend(languages);
            }
            Err(diagnostic) => diagnostics.push(diagnostic),
        }
    }

    (
        LanguagePlugins {
            languages: loaded.into(),
        },
        diagnostics,
    )
}

/// Loads one language plugin and
/// registers its languages, returning them with the main language first. The
/// problems the plugin finds in its options go to `reported`; one of error
/// severity also fails the load.
fn load_one<'a>(
    fs: &dyn FsWithResolverProxy,
    base_path: &Utf8Path,
    entry: &biome_plugin_loader::PluginConfiguration,
    format: &FormatSettings,
    known: impl Iterator<Item = &'a LanguagePlugin> + Clone,
    reported: &mut Vec<PluginDiagnostic>,
) -> Result<Vec<LanguagePlugin>, PluginDiagnostic> {
    if entry.includes().is_some() {
        return Err(PluginDiagnostic::invalid_manifest(
            markup! {
                "The language plugin "<Emphasis>{entry.path()}</Emphasis>" sets \"includes\". A language plugin handles every file it claims; use \"files.includes\" to limit which files Biome processes."
            },
            None,
        ));
    }
    let options = entry.as_options();
    let file = read_language_plugin(
        fs,
        entry.path(),
        base_path,
        options.and_then(|options| options.checksum.as_deref()),
    )?;
    let path = file.path;
    let fail = |reason: String| load_failure(&path, &reason);

    let loaded = {
        let mut cache = module_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match cache.get(&file.sha256) {
            Some(loaded) => loaded.clone(),
            None => {
                let runtime = LanguageRuntime::shared().map_err(|error| fail(error.to_string()))?;
                let loaded = runtime
                    .load(&file.bytes)
                    .map_err(|error| fail(error.to_string()))?;
                cache.insert(file.sha256, loaded.clone());
                loaded
            }
        }
    };
    drop(file.bytes);
    if !loaded.shape().unsupported_lint_versions.is_empty() && loaded.shape().lint_version.is_none()
    {
        return Err(fail(format!(
            "it needs version {:?} of the lint extension, which this version of Biome doesn't support",
            loaded.shape().unsupported_lint_versions
        )));
    }

    let mut plugin_options = match options.and_then(|options| options.options.clone()) {
        None => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(fail("\"options\" must be an object".to_string())),
    };
    // A plugin option the user sets takes precedence over the Biome setting.
    for (key, value) in global_key_options(&loaded, format) {
        plugin_options.entry(key).or_insert(value);
    }
    let configured = loaded
        .configure(PluginConfig {
            plugin: plugin_options,
            global: global_config(format),
        })
        .map_err(|error| fail(error.to_string()))?;
    let issues = configured.config_issues();
    // Biome shows configuration diagnostics from warnings up, so a lesser
    // issue is raised to a warning rather than dropped.
    reported.extend(issues.iter().map(|issue| {
        PluginDiagnostic::OptionIssue(OptionIssue::new(
            path.as_str(),
            &issue.path,
            severity(issue.severity).max(Severity::Warning),
            &issue.message,
            issue.hint.as_deref(),
            &issue.known_keys,
        ))
    }));
    if issues
        .iter()
        .any(|issue| severity(issue.severity) >= Severity::Error)
    {
        return Err(fail("its options have errors".to_string()));
    }
    if let Some(problem) = configured.config_diagnostics().first() {
        return Err(fail(format!(
            "the option \"{}\" is invalid: {}",
            problem.property_name, problem.message
        )));
    }

    let info = loaded.info();
    let (main_key, main_name, further) = match loaded.lint_info() {
        Some(lint_info) => (
            Cow::Borrowed(lint_info.language_id.as_str()),
            &lint_info.display_name,
            lint_info.languages.as_slice(),
        ),
        None => (
            info.config_key.to_ascii_lowercase_cow(),
            &info.config_key,
            &[][..],
        ),
    };
    let matching = configured.file_matching();
    if matching.additive {
        return Err(fail("additive formatting is unsupported".to_string()));
    }
    let languages = split_claims(
        &main_key,
        main_name,
        further,
        &matching.file_extensions,
        &matching.file_names,
    )
    .map_err(fail)?;
    if let Some(unknown) = options
        .and_then(|options| options.languages.as_ref())
        .into_iter()
        .flat_map(|switches| switches.keys())
        .find(|key| {
            languages
                .iter()
                .all(|language| language.key.as_str() != key.as_str())
        })
    {
        let known: Vec<_> = languages
            .iter()
            .map(|language| language.key.as_str())
            .collect();
        return Err(fail(format!(
            "\"languages\" names the language \"{unknown}\", which the plugin doesn't provide. Its languages are: {}.",
            known.join(", ")
        )));
    }

    if let Some((language, other)) = languages.iter().find_map(|language| {
        known
            .clone()
            .find(|other| other.language.key == language.key)
            .map(|other| (language, other))
    }) {
        return Err(PluginDiagnostic::invalid_manifest(
            markup! {
                "The language plugin "<Emphasis>{path.as_str()}</Emphasis>
                " provides the language "<Emphasis>{language.key.as_str()}</Emphasis>
                ", which "<Emphasis>{other.origin.as_str()}</Emphasis>" already provides. Remove one of the two entries."
            },
            None,
        ));
    }

    // A switch of the language takes precedence over the one of the entry.
    let entry_switches = options.map(|options| PluginLanguageSwitches {
        formatter: options.formatter,
        linter: options.linter,
        assist: options.assist,
    });
    let switch = |key: &str, tool: fn(&PluginLanguageSwitches) -> Option<PluginToolSwitch>| {
        let enabled = |switches: &PluginLanguageSwitches| tool(switches)?.enabled;
        options
            .and_then(|options| options.languages.as_ref()?.get(key))
            .and_then(enabled)
            .or_else(|| entry_switches.as_ref().and_then(enabled))
    };
    let mut loaded = Vec::with_capacity(languages.len());
    for language in languages {
        biome_languages::plugin::register(language.clone())
            .map_err(|error| fail(error.to_string()))?;
        let key = language.key.as_str();
        loaded.push(LanguagePlugin {
            origin: path.clone(),
            formatter: switch(key, |switches| switches.formatter),
            language,
            plugin: configured.clone(),
        });
    }
    Ok(loaded)
}

/// The diagnostic of the language plugin at `path` that couldn't be loaded.
fn load_failure(path: &Utf8Path, reason: &str) -> PluginDiagnostic {
    PluginDiagnostic::invalid_manifest(
        markup! {
            "The language plugin "<Emphasis>{path.as_str()}</Emphasis>" couldn't be loaded: "{reason}
        },
        None,
    )
}

/// Divides the extensions and file names of a plugin's file matching among
/// its languages. A further language takes the claims it lists that the file
/// matching has; the main language keeps the rest. Returns the main language
/// first.
fn split_claims(
    main_key: &str,
    main_name: &str,
    further: &[LanguageInfo],
    extensions: &[String],
    file_names: &[String],
) -> Result<Vec<PluginLanguageEntry>, String> {
    let entry = |key: &str, display_name: &str, extensions: &[String], file_names: &[String]| {
        let boxed = |values: &[String]| -> Vec<Box<str>> {
            values.iter().map(|value| value.as_str().into()).collect()
        };
        let mut entry = PluginLanguageEntry {
            key: LanguageKey::try_new(key).map_err(|error| error.to_string())?,
            display_name: display_name.into(),
            extensions: boxed(extensions),
            file_names: boxed(file_names),
        };
        entry.normalize_claims();
        Ok::<_, String>(entry)
    };
    let mut main = entry(main_key, main_name, extensions, file_names)?;
    let mut languages: Vec<PluginLanguageEntry> = Vec::with_capacity(further.len() + 1);
    for language in further {
        let key = language.language_id.as_str();
        if main.key.as_str() == key || languages.iter().any(|known| known.key.as_str() == key) {
            return Err(format!("it declares the language \"{key}\" twice"));
        }
        // The language starts without claims and takes the ones it wants
        // from the main language.
        let mut claims = entry(
            key,
            &language.display_name,
            &language.file_extensions,
            &language.file_names,
        )?;
        let wanted_extensions = std::mem::take(&mut claims.extensions);
        let wanted_file_names = std::mem::take(&mut claims.file_names);
        for wanted in &wanted_extensions {
            if let Some(extension) = main
                .extensions
                .extract_if(.., |extension| extension.eq_ignore_ascii_case(wanted))
                .reduce(|first, _| first)
            {
                claims.extensions.push(extension);
            } else if let Some(owner) = languages
                .iter()
                .find(|known| known.claims_extension(wanted))
            {
                return Err(format!(
                    "the languages \"{}\" and \"{key}\" both claim the extension \"{wanted}\"",
                    owner.key
                ));
            }
        }
        for wanted in &wanted_file_names {
            if let Some(name) = main
                .file_names
                .extract_if(.., |name| **name == **wanted)
                .reduce(|first, _| first)
            {
                claims.file_names.push(name);
            } else if let Some(owner) = languages
                .iter()
                .find(|known| known.claims_file_name(wanted))
            {
                return Err(format!(
                    "the languages \"{}\" and \"{key}\" both claim the file name \"{wanted}\"",
                    owner.key
                ));
            }
        }
        languages.push(claims);
    }
    languages.insert(0, main);
    Ok(languages)
}

/// Maps the global formatter settings the user set to dprint's global keys.
/// Unset values stay unset, so the plugin applies its own defaults.
fn global_config(format: &FormatSettings) -> GlobalConfig {
    GlobalConfig {
        line_width: format.line_width.map(|width| u32::from(width.value())),
        use_tabs: format
            .indent_style
            .map(|style| matches!(style, IndentStyle::Tab)),
        indent_width: format.indent_width.map(|width| width.value()),
        new_line_kind: format.line_ending.and_then(|ending| match ending {
            LineEnding::Lf => Some(NewLineKind::Lf),
            LineEnding::Crlf => Some(NewLineKind::Crlf),
            // Biome's `auto` is the platform's line ending, which is dprint's
            // `system`.
            LineEnding::Auto => Some(NewLineKind::System),
            // dprint has no CR-only line ending; the plugin uses its own
            // default.
            LineEnding::Cr => None,
        }),
    }
}

/// Returns the Biome settings in `format` that `plugin` asks for in
/// `LintInfo.global_keys`, as plugin options. Unset settings are left out.
fn global_key_options(plugin: &LoadedPlugin, format: &FormatSettings) -> Map<String, Value> {
    let keys = plugin
        .lint_info()
        .map_or(&[][..], |info| info.global_keys.as_slice());
    keys.iter()
        .filter_map(|key| {
            let (name, value) = match key {
                GlobalKey::TrailingNewline => (
                    "trailingNewline",
                    format.trailing_newline.map(|value| value.value()),
                ),
                GlobalKey::FormatWithErrors => (
                    "formatWithErrors",
                    format.format_with_errors.map(|value| value.value()),
                ),
            };
            Some((name.to_string(), Value::Bool(value?)))
        })
        .collect()
}

/// Returns the override configuration for formatting `path` with `plugin`:
/// the formatter settings that the overrides including `path` set, as dprint
/// global keys and the plugin's global keys. dprint plugins read their global
/// keys from their own options too, where these take precedence over the
/// options the plugin was configured with.
fn override_config(
    plugin: &LanguagePlugin,
    settings: &Settings,
    path: &Utf8Path,
) -> Map<String, Value> {
    let mut format = FormatSettings::default();
    for pattern in settings
        .override_settings
        .patterns
        .iter()
        .filter(|pattern| pattern.is_file_included(path))
    {
        let overrides = &pattern.formatter;
        format.line_width = overrides.line_width.or(format.line_width);
        format.indent_style = overrides.indent_style.or(format.indent_style);
        format.indent_width = overrides.indent_width.or(format.indent_width);
        format.line_ending = overrides.line_ending.or(format.line_ending);
        format.trailing_newline = overrides.trailing_newline.or(format.trailing_newline);
        format.format_with_errors = overrides.format_with_errors.or(format.format_with_errors);
    }
    let mut config = match serde_json::to_value(global_config(&format)) {
        Ok(Value::Object(config)) => config,
        _ => Map::new(),
    };
    config.extend(global_key_options(plugin.plugin.plugin(), &format));
    config
}

fn plugin_for<'a>(
    settings: &'a Settings,
    source: &DocumentFileSource,
    path: &Utf8Path,
) -> Option<&'a LanguagePlugin> {
    let DocumentFileSource::Plugin(_) = source else {
        return None;
    };
    settings.language_plugins.resolve(path)
}

fn plugin_for_path<'a>(settings: &'a Settings, path: &Utf8Path) -> Option<&'a LanguagePlugin> {
    plugin_for(settings, &DocumentFileSource::from_path(path, false), path)
}

fn missing_plugin(source: &DocumentFileSource, path: &BiomePath) -> WorkspaceError {
    WorkspaceError::source_file_not_supported(
        *source,
        path.to_string(),
        path.extension().map(ToString::to_string),
    )
}

/// The path sent to a plugin, with `/` separators: relative to the directory
/// of the configuration when the file is inside it, as dprint sends paths
/// relative to its working directory, and absolute otherwise.
fn guest_path<'a>(settings: &Settings, path: &'a Utf8Path) -> Cow<'a, str> {
    let relative = settings
        .source_path()
        .and_then(|dir| path.strip_prefix(dir).ok())
        .unwrap_or(path);
    let path = relative.as_str();
    if path.contains('\\') {
        Cow::Owned(path.replace('\\', "/"))
    } else {
        Cow::Borrowed(path)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PluginFileHandler;

impl ExtensionHandler for PluginFileHandler {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            enabled_for_path: EnabledForPath {
                formatter: Some(formatter_enabled),
                linter: None,
                assist: None,
                search: None,
            },
            parser: ParserCapabilities {
                parse: Some(parse),
                parse_embedded_nodes: None,
            },
            debug: DebugCapabilities {
                debug_syntax_tree: Some(debug_syntax_tree),
                debug_control_flow: None,
                debug_formatter_ir: Some(debug_formatter_ir),
                debug_type_info: None,
                debug_registered_types: None,
                debug_semantic_model: None,
            },
            analyzer: AnalyzerCapabilities {
                lint: None,
                code_actions: None,
                rename: None,
                fix_all: None,
                update_snippets: None,
                pull_diagnostics_and_actions: None,
            },
            formatter: FormatterCapabilities {
                format: Some(format),
                format_range: Some(format_range),
                format_on_type: Some(format_on_type),
                format_embedded: None,
            },
            search: SearchCapabilities { search: None },
            editors: EditorCapabilities {
                resolve_binding: None,
                resolve_definition: None,
            },
        }
    }
}

/// Whether a tool is on for `path`, in the precedence that built-in languages
/// use: the last override that includes the path and sets the tool, then the
/// switch of `plugin`, the plugin of the file's language, then a top-level
/// `false`. A tool is on when none of them is set.
fn tool_on(
    settings: &Settings,
    path: &Utf8Path,
    plugin_switch: Option<bool>,
    top_level: Option<Bool<true>>,
    in_override: impl Fn(&OverrideSettingPattern) -> Option<Bool<true>>,
) -> bool {
    settings
        .override_settings
        .patterns
        .iter()
        .rev()
        .find_map(|pattern| in_override(pattern).filter(|_| pattern.is_file_included(path)))
        .or(check_feature_activity(
            plugin_switch.map(Bool::<true>::from),
            top_level,
        ))
        .unwrap_or_default()
        .into()
}

fn formatter_on(settings: &Settings, path: &Utf8Path, plugin: Option<&LanguagePlugin>) -> bool {
    tool_on(
        settings,
        path,
        plugin.and_then(|plugin| plugin.formatter),
        settings.formatter.enabled,
        |pattern| pattern.formatter.enabled,
    )
}

fn formatter_enabled(path: &Utf8Path, settings: &SettingsWithEditor) -> bool {
    let settings = settings.effective_settings();
    plugin_for_path(settings, path).is_some_and(|plugin| formatter_on(settings, path, Some(plugin)))
}

/// Builds the stand-in tree. A plugin with the lint extension also reports
/// its syntax errors here, so they block formatting as Biome's own parse
/// errors do.
fn parse(
    path: &BiomePath,
    file_source: DocumentFileSource,
    text: &str,
    settings: &SettingsWithEditor,
    _cache: &mut NodeCache,
) -> ParseResult {
    let mut diagnostics = Vec::new();
    if let Some(plugin) = plugin_for(settings.as_ref(), &file_source, path.as_path())
        && {
            let capabilities = plugin.plugin.plugin().shape().capabilities;
            capabilities.lint || capabilities.syntax_diagnostics
        }
    {
        match plugin
            .plugin
            .syntax_diagnostics(&guest_path(settings.as_ref(), path.as_path()), text)
        {
            Ok(analysis) => {
                for diagnostic in analysis
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| severity(diagnostic.severity) >= Severity::Error)
                {
                    let span = diagnostic
                        .range
                        .map_or_else(|| TextRange::empty(TextSize::from(0)), text_range);
                    diagnostics.push(ParseDiagnostic::new(markup_of(&diagnostic.message), span));
                }
            }
            Err(error) => {
                diagnostics.push(ParseDiagnostic::new(
                    plugin.error(error).to_string(),
                    TextRange::empty(TextSize::from(0)),
                ));
            }
        }
    }
    ParseResult {
        any_parse: AnyParse::from(NodeParse::new(send_root(text), diagnostics)),
        language: Some(file_source),
    }
}

fn send_root(text: &str) -> SendNode {
    PluginRoot::new(text)
        .syntax()
        .as_send()
        .expect("the stand-in tree is a root node")
}

fn printed(code: String) -> Printed {
    Printed::new(code, None, Vec::new(), Vec::new())
}

fn format(
    path: &BiomePath,
    source: &DocumentFileSource,
    parse: ParsedOrigin,
    settings: &SettingsWithEditor,
    workspace_db: WorkspaceDb,
) -> Result<Printed, WorkspaceError> {
    let plugin = plugin_for(settings.as_ref(), source, path.as_path())
        .ok_or_else(|| missing_plugin(source, path))?;
    let text = parse.tree::<PluginRoot>(&workspace_db).text();
    format_text(plugin, settings.as_ref(), path.as_path(), text).map(printed)
}

/// Formats the whole `text` of a file whose language is the one of `plugin`.
fn format_text(
    plugin: &LanguagePlugin,
    settings: &Settings,
    path: &Utf8Path,
    text: String,
) -> Result<String, WorkspaceError> {
    if !formatter_on(settings, path, Some(plugin)) {
        return Ok(text);
    }
    let outcome = plugin
        .plugin
        .format_with_overrides(
            &guest_path(settings, path),
            &text,
            None,
            &override_config(plugin, settings, path),
        )
        .map_err(|error| plugin.error(error))?;
    Ok(match outcome {
        FormatOutcome::Unchanged => text,
        FormatOutcome::Changed(formatted) => formatted,
    })
}

fn format_range(
    path: &BiomePath,
    source: &DocumentFileSource,
    parse: AnalyzedSource,
    settings: &SettingsWithEditor,
    range: TextRange,
    workspace_db: WorkspaceDb,
) -> Result<Printed, WorkspaceError> {
    let plugin = plugin_for(settings.as_ref(), source, path.as_path())
        .ok_or_else(|| missing_plugin(source, path))?;
    let text = parse.tree::<PluginRoot>(&workspace_db).text();
    if !plugin.plugin.plugin().supports_range_formatting()
        || range == TextRange::up_to(TextSize::of(text.as_str()))
    {
        // A plugin that can't format a range formats the whole file, as
        // `format` does.
        return format_text(plugin, settings.as_ref(), path.as_path(), text).map(printed);
    }
    let outcome = plugin
        .plugin
        .format_with_overrides(
            &guest_path(settings.as_ref(), path.as_path()),
            &text,
            Some((u32::from(range.start()), u32::from(range.end()))),
            &override_config(plugin, settings.as_ref(), path.as_path()),
        )
        .map_err(|error| plugin.error(error))?;
    Ok(printed(match outcome {
        FormatOutcome::Unchanged => text,
        FormatOutcome::Changed(formatted) => formatted,
    }))
}

fn format_on_type(
    _path: &BiomePath,
    _source: &DocumentFileSource,
    _parse: AnalyzedSource,
    _settings: &SettingsWithEditor,
    offset: TextSize,
    _workspace_db: WorkspaceDb,
) -> Result<Printed, WorkspaceError> {
    Ok(format_on_type_noop(offset))
}

/// Prints the plugin's own tree when it has one. A plugin without
/// `debug_tree` gets the host's stand-in tree.
fn debug_syntax_tree(
    path: &BiomePath,
    parse: AnalyzedSource,
    workspace_db: WorkspaceDb,
    settings: &Settings,
) -> GetSyntaxTreeResult {
    let root: PluginRoot = parse.tree(&workspace_db);
    let plugin = plugin_for_path(settings, path.as_path())
        .filter(|plugin| plugin.plugin.plugin().shape().capabilities.debug_tree);
    match plugin {
        Some(plugin) => {
            let tree = plugin
                .plugin
                .debug(
                    DebugKind::Tree,
                    &guest_path(settings, path.as_path()),
                    &root.text(),
                )
                .unwrap_or_else(|error| plugin.error(error).to_string());
            GetSyntaxTreeResult {
                cst: tree.clone(),
                ast: tree,
            }
        }
        None => GetSyntaxTreeResult {
            cst: format!("{:#?}", root.syntax()),
            ast: format!("{root:#?}"),
        },
    }
}

fn debug_formatter_ir(
    path: &BiomePath,
    source: &DocumentFileSource,
    parse: AnalyzedSource,
    settings: &SettingsWithEditor,
    workspace_db: WorkspaceDb,
) -> Result<String, WorkspaceError> {
    let plugin = plugin_for(settings.as_ref(), source, path.as_path())
        .ok_or_else(|| missing_plugin(source, path))?;
    let text = parse.tree::<PluginRoot>(&workspace_db).text();
    plugin
        .plugin
        .debug(
            DebugKind::FormatterIr,
            &guest_path(settings.as_ref(), path.as_path()),
            &text,
        )
        .map_err(|error| plugin.error(error))
}

fn text_range(range: ByteRange) -> TextRange {
    TextRange::new(TextSize::from(range.start()), TextSize::from(range.end()))
}

/// Converts a guest message to markup. Code is emphasised, as Biome's own
/// diagnostics emphasise source terms.
fn markup_of(spans: &[Span]) -> MarkupBuf {
    let mut markup = MarkupBuf::default();
    for span in spans {
        let text = span.text.as_str();
        match span.style {
            SpanStyle::Plain => markup.extend_with(markup! { {text} }),
            SpanStyle::Code | SpanStyle::Emphasis => {
                markup.extend_with(markup! { <Emphasis>{text}</Emphasis> })
            }
        }
    }
    markup
}

fn severity(severity: biome_plugin_types::Severity) -> Severity {
    match severity {
        biome_plugin_types::Severity::Hint => Severity::Hint,
        biome_plugin_types::Severity::Information => Severity::Information,
        biome_plugin_types::Severity::Warning => Severity::Warning,
        biome_plugin_types::Severity::Error => Severity::Error,
        biome_plugin_types::Severity::Fatal => Severity::Fatal,
    }
}

#[cfg(test)]
#[path = "plugin.tests.rs"]
mod tests;
