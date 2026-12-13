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
use std::io;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use biome_analyze::{ActionCategory, OtherActionCategory, RefactorKind, SourceActionKind};
use biome_configuration::analyzer::AnalyzerSelector;
use biome_configuration::bool::Bool;
use biome_console::{MarkupBuf, markup};
use biome_diagnostics::advice::CodeSuggestionAdvice;
use biome_diagnostics::{
    Advices, Applicability, Category, CodeSuggestion, Diagnostic, DiagnosticTags, Location,
    LogCategory, MessageAndDescription, PrintDescription, Severity, Visit, category,
};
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
use biome_plugin_types::{
    Action, Advice, AnalysisCategory, ByteRange, FixMode, GlobalKey, LanguageInfo, LintRequest,
    Span, SpanStyle, Tag, TextEdit,
};
use biome_resolver::FsWithResolverProxy;
use biome_rowan::{AstNode, NodeCache, SendNode, TextRange, TextSize};
use biome_string_case::StrLikeExtension;
use camino::{Utf8Path, Utf8PathBuf};
use serde_json::{Map, Value};

use super::{
    AnalyzerCapabilities, Capabilities, CodeActionsParams, DebugCapabilities, DocumentFileSource,
    EditorCapabilities, EnabledForPath, ExtensionHandler, FixAllParams, FixFileMode,
    FixedFileResult, FormatterCapabilities, LintParams, LintResults, ParseResult, ParsedOrigin,
    ParserCapabilities, ProcessLint, SearchCapabilities, format_on_type_noop,
};
use crate::WorkspaceError;
use crate::db::WorkspaceDb;
use crate::diagnostics::LanguagePluginError;
use crate::settings::{
    FormatSettings, OverrideSettingPattern, Settings, SettingsWithEditor, check_feature_activity,
};
use crate::workspace::{CodeAction, GetSyntaxTreeResult, PullActionsResult};

/// The language plugins loaded for one set of settings.
#[derive(Clone, Debug, Default)]
pub struct LanguagePlugins {
    /// The languages that claim files, then the languages of additive plugins
    /// for the files no other language claims.
    languages: Arc<[LanguagePlugin]>,
    /// The additive plugins, in the order of their entries, each with every
    /// file it matches.
    additive: Arc<[LanguagePlugin]>,
    pub(crate) inline_formatter: bool,
}

#[cfg(any(feature = "lang_js", feature = "lang_html"))]
pub(crate) fn is_component_path(path: &Utf8Path) -> bool {
    #[cfg(feature = "lang_html")]
    return biome_languages::HtmlFileSource::try_from(path)
        .is_ok_and(|source| source.supports_components());
    #[cfg(not(feature = "lang_html"))]
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("astro"))
}

#[cfg_attr(not(feature = "lang_js"), expect(unused_variables))]
fn is_script_only_component(path: &Utf8Path, source: DocumentFileSource) -> bool {
    #[cfg(feature = "lang_js")]
    return source.is_javascript_like() && is_component_path(path);
    #[cfg(not(feature = "lang_js"))]
    false
}

impl LanguagePlugins {
    /// Whether one of these plugins, additive ones included, is of the
    /// language `key`.
    pub(crate) fn provides(&self, key: &str) -> bool {
        self.languages
            .iter()
            .chain(self.additive.iter())
            .any(|plugin| plugin.language.key.as_str() == key)
    }

    #[cfg(feature = "lang_html")]
    pub(crate) fn formats_component(&self, settings: &Settings, path: &Utf8Path) -> bool {
        !self.languages.is_empty()
            && is_component_path(path)
            && self.formatter_for(settings, path).is_some()
    }

    fn formatter_for(&self, settings: &Settings, path: &Utf8Path) -> Option<&LanguagePlugin> {
        let name = path.file_name()?;
        let extension = path.extension();
        let mut fallback = None;
        for plugin in self.languages.iter().take_while(|plugin| !plugin.additive) {
            if plugin.language.claims_file_name(name) {
                if formatter_on(settings, path, Some(plugin)) {
                    return Some(plugin);
                }
            } else if fallback.is_none()
                && extension.is_some_and(|ext| plugin.language.claims_extension(ext))
                && formatter_on(settings, path, Some(plugin))
            {
                fallback = Some(plugin);
            }
        }
        fallback
    }

    /// Global detection includes claims from other projects. Prefer local
    /// exact names, then extensions, then additive fallbacks.
    fn resolve(&self, path: &Utf8Path) -> Option<&LanguagePlugin> {
        let name = path.file_name()?;
        self.languages
            .iter()
            .take_while(|plugin| !plugin.additive)
            .find(|plugin| plugin.language.claims_file_name(name))
            .or_else(|| self.languages.iter().find(|plugin| plugin.claims(path)))
    }
}

/// A loaded language plugin with its configuration and switches.
#[derive(Clone, Debug)]
struct LanguagePlugin {
    plugin: ConfiguredPlugin,
    origin: Utf8PathBuf,
    /// The position of the plugin's entry among the language plugin entries.
    order: usize,
    /// Whether the plugin formats the files it matches after their language,
    /// instead of claiming them.
    additive: bool,
    /// The language and every file the plugin matches. The registry may hold
    /// fewer claims, see [`load_language_plugins`].
    language: PluginLanguageEntry,
    /// The switches of the plugin's entry, or of its language in the entry,
    /// unset when the configuration leaves them out.
    formatter: Option<bool>,
    linter: Option<bool>,
    assist: Option<bool>,
}

impl LanguagePlugin {
    fn claims(&self, path: &Utf8Path) -> bool {
        path.file_name()
            .is_some_and(|name| self.language.claims_file_name(name))
            || path
                .extension()
                .is_some_and(|extension| self.language.claims_extension(extension))
    }

    /// The kinds of analysis to request for `path`, given the categories the
    /// caller asked for and the switches in the settings. Empty when nothing
    /// should run.
    fn analysis_categories(
        &self,
        settings: &Settings,
        path: &Utf8Path,
        categories: biome_analyze::RuleCategories,
        only: &[AnalyzerSelector],
    ) -> Vec<AnalysisCategory> {
        let mut requested = Vec::new();
        // Other selectors never select the rules of this plugin.
        if !self.plugin.plugin().shape().capabilities.lint
            || (!only.is_empty() && self.rule_filters(only).next().is_none())
        {
            return requested;
        }
        if linter_on(settings, path, Some(self))
            && categories.contains(biome_analyze::RuleCategory::Lint)
        {
            requested.push(AnalysisCategory::Lint);
        }
        if assist_on(settings, path, Some(self))
            && categories.contains(biome_analyze::RuleCategory::Action)
        {
            requested.push(AnalysisCategory::Assist);
        }
        requested
    }

    /// Returns the rules of this plugin's language among `selectors`, as
    /// `<group>/<rule>`.
    fn rule_filters(&self, selectors: &[AnalyzerSelector]) -> impl Iterator<Item = &'static str> {
        selectors.iter().filter_map(move |selector| match selector {
            AnalyzerSelector::LanguageRule(rule)
                if rule.language() == self.language.key.as_str() =>
            {
                Some(rule.rule())
            }
            _ => None,
        })
    }

    /// Returns a request for the analyses in `categories`, limited to the
    /// rules that `only` and `skip` select in this plugin's language.
    fn lint_request(
        &self,
        categories: Vec<AnalysisCategory>,
        only: &[AnalyzerSelector],
        skip: &[AnalyzerSelector],
        suppression_reason: Option<String>,
    ) -> LintRequest {
        let mut request = LintRequest::default()
            .with_categories(categories)
            .with_only(self.rule_filters(only).map(str::to_owned).collect())
            .with_skip(self.rule_filters(skip).map(str::to_owned).collect());
        request.suppression_reason = suppression_reason;
        request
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

/// Fails when one of `selectors` names a plugin language for which
/// `is_loaded` is false, such as a mistyped language or built-in prefix: it
/// would select nothing. A language of a nested configuration counts, so that
/// a selector may name the rules of a single package.
pub fn check_selectors<'a>(
    selectors: impl IntoIterator<Item = &'a AnalyzerSelector>,
    is_loaded: impl Fn(&str) -> bool,
) -> Result<(), WorkspaceError> {
    match selectors.into_iter().find_map(|selector| match selector {
        AnalyzerSelector::LanguageRule(rule) if !is_loaded(rule.language()) => {
            Some(rule.to_string())
        }
        _ => None,
    }) {
        Some(selector) => Err(WorkspaceError::unknown_plugin_language(selector)),
        None => Ok(()),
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
    let mut additive: Vec<LanguagePlugin> = Vec::new();
    for (order, entry) in settings
        .plugins
        .iter()
        .filter(|entry| entry.is_language_plugin())
        .enumerate()
    {
        match load_one(
            fs,
            base_path,
            entry,
            &settings.formatter,
            order,
            loaded.iter().chain(&additive),
            &mut diagnostics,
        ) {
            Ok(languages) => {
                if languages.first().is_some_and(|plugin| plugin.additive) {
                    additive.extend(languages);
                } else {
                    loaded.extend(languages);
                }
            }
            Err(diagnostic) => diagnostics.push(diagnostic),
        }
    }

    // Keep disabled claims so a path override can enable a formatter.
    // Prefer an enabled fallback when multiple plugins claim the same file.
    let mut fallbacks = Vec::new();
    for plugin in additive
        .iter()
        .filter(|p| p.formatter != Some(false))
        .chain(additive.iter().filter(|p| p.formatter == Some(false)))
    {
        let unclaimed = |claimed: &dyn Fn(&PluginLanguageEntry) -> bool| {
            !loaded
                .iter()
                .chain(&fallbacks)
                .any(|other| claimed(&other.language))
        };
        let language = PluginLanguageEntry {
            extensions: plugin
                .language
                .extensions
                .iter()
                .filter(|extension| unclaimed(&|other| other.claims_extension(extension)))
                .cloned()
                .collect(),
            file_names: plugin
                .language
                .file_names
                .iter()
                .filter(|name| unclaimed(&|other| other.claims_file_name(name)))
                .cloned()
                .collect(),
            key: plugin.language.key.clone(),
            display_name: plugin.language.display_name.clone(),
        };
        if language.extensions.is_empty() && language.file_names.is_empty() {
            continue;
        }
        if let Err(error) = biome_languages::plugin::register(language.clone()) {
            diagnostics.push(load_failure(&plugin.origin, &error.to_string()));
            continue;
        }
        fallbacks.push(LanguagePlugin {
            language,
            ..plugin.clone()
        });
    }
    // Languages that claim files come before additive fallbacks, so that
    // `resolve` prefers them when the process-wide detection is stale.
    loaded.extend(fallbacks);
    (
        LanguagePlugins {
            languages: loaded.into(),
            additive: additive.into(),
            inline_formatter: false,
        },
        diagnostics,
    )
}

/// Loads one language plugin, the `order`th language plugin entry, and
/// registers its languages, returning them with the main language first. The
/// problems the plugin finds in its options go to `reported`; one of error
/// severity also fails the load.
fn load_one<'a>(
    fs: &dyn FsWithResolverProxy,
    base_path: &Utf8Path,
    entry: &biome_plugin_loader::PluginConfiguration,
    format: &FormatSettings,
    order: usize,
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
    // An additive plugin claims no files, so its further languages, which
    // only divide claims, don't apply.
    let further = if matching.additive { &[][..] } else { further };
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
        // An additive plugin's language claims only the files no other
        // language plugin claims, known once every entry is loaded.
        let registered = if matching.additive {
            PluginLanguageEntry {
                extensions: Vec::new(),
                file_names: Vec::new(),
                key: language.key.clone(),
                display_name: language.display_name.clone(),
            }
        } else {
            language.clone()
        };
        biome_languages::plugin::register(registered).map_err(|error| fail(error.to_string()))?;
        let key = language.key.as_str();
        loaded.push(LanguagePlugin {
            origin: path.clone(),
            order,
            additive: matching.additive,
            formatter: switch(key, |switches| switches.formatter),
            linter: switch(key, |switches| switches.linter),
            assist: switch(key, |switches| switches.assist),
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
    let mut format = if settings.language_plugins.inline_formatter {
        settings.formatter.clone()
    } else {
        FormatSettings::default()
    };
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
                linter: Some(linter_enabled),
                assist: Some(assist_enabled),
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
                lint: Some(lint),
                code_actions: Some(code_actions),
                rename: None,
                fix_all: Some(fix_all),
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

/// Additive plugins only format, as in dprint, so they never lint or assist.
fn linter_on(settings: &Settings, path: &Utf8Path, plugin: Option<&LanguagePlugin>) -> bool {
    !plugin.is_some_and(|plugin| plugin.additive)
        && tool_on(
            settings,
            path,
            plugin.and_then(|plugin| plugin.linter),
            settings.linter.enabled,
            |pattern| pattern.linter.enabled,
        )
}

fn assist_on(settings: &Settings, path: &Utf8Path, plugin: Option<&LanguagePlugin>) -> bool {
    !plugin.is_some_and(|plugin| plugin.additive)
        && tool_on(
            settings,
            path,
            plugin.and_then(|plugin| plugin.assist),
            settings.assist.enabled,
            |pattern| pattern.assist.enabled,
        )
}

fn formatter_enabled(path: &Utf8Path, settings: &SettingsWithEditor) -> bool {
    let settings = settings.effective_settings();
    plugin_for_path(settings, path).is_some_and(|plugin| formatter_on(settings, path, Some(plugin)))
}

fn linter_enabled(path: &Utf8Path, settings: &SettingsWithEditor) -> bool {
    let settings = settings.effective_settings();
    plugin_for_path(settings, path).is_some_and(|plugin| {
        plugin.plugin.plugin().lint_info().is_some() && linter_on(settings, path, Some(plugin))
    })
}

fn assist_enabled(path: &Utf8Path, settings: &SettingsWithEditor) -> bool {
    let settings = settings.effective_settings();
    plugin_for_path(settings, path).is_some_and(|plugin| {
        plugin.plugin.plugin().lint_info().is_some() && assist_on(settings, path, Some(plugin))
    })
}

/// Builds the stand-in tree. A plugin with the lint extension also reports
/// its syntax errors here, so they block formatting as Biome's own parse
/// errors do. Lesser syntax diagnostics are reported by `lint`.
fn parse(
    path: &BiomePath,
    file_source: DocumentFileSource,
    text: &str,
    settings: &SettingsWithEditor,
    _cache: &mut NodeCache,
) -> ParseResult {
    let mut diagnostics = Vec::new();
    if let Some(plugin) = plugin_for(settings.as_ref(), &file_source, path.as_path())
        && !plugin.additive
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
    format_text(plugin, settings.effective_settings(), path.as_path(), text).map(printed)
}

/// Formats the whole `text` of a file whose language is the one of `plugin`.
/// As in dprint, the plugins that format a file run in the order of their
/// entries, each on the output of the one before.
fn format_text(
    plugin: &LanguagePlugin,
    settings: &Settings,
    path: &Utf8Path,
    text: String,
) -> Result<String, WorkspaceError> {
    let additive = &settings.language_plugins.additive;
    let (before, after) =
        additive.split_at(additive.partition_point(|item| item.order < plugin.order));
    let plugins = before
        .iter()
        .chain([plugin])
        .chain(after.iter().filter(|item| item.order != plugin.order));
    Ok(format_with(plugins, settings, path, &text)?.unwrap_or(text))
}

/// Formats `text` with each of `plugins` in turn. Returns `None` when none
/// of them changes it.
fn format_with<'a>(
    plugins: impl IntoIterator<Item = &'a LanguagePlugin>,
    settings: &Settings,
    path: &Utf8Path,
    text: &str,
) -> Result<Option<String>, WorkspaceError> {
    let mut plugins = plugins
        .into_iter()
        .filter(|plugin| {
            (!plugin.additive || plugin.claims(path)) && formatter_on(settings, path, Some(plugin))
        })
        .peekable();
    if plugins.peek().is_none() {
        return Ok(None);
    }
    let guest_path = guest_path(settings, path);
    let mut formatted = None;
    for plugin in plugins {
        let current = formatted.as_deref().unwrap_or(text);
        let outcome = plugin
            .plugin
            .format_with_overrides(
                &guest_path,
                current,
                None,
                &override_config(plugin, settings, path),
            )
            .map_err(|error| plugin.error(error))?;
        if let FormatOutcome::Changed(text) = outcome {
            formatted = Some(text);
        }
    }
    Ok(formatted)
}

fn overriding_formatter<'a>(
    settings: &'a Settings,
    path: &Utf8Path,
    source: DocumentFileSource,
) -> Option<&'a LanguagePlugin> {
    let languages = &settings.language_plugins.languages;
    if languages.is_empty()
        || matches!(source, DocumentFileSource::Plugin(_))
        || is_script_only_component(path, source)
    {
        return None;
    }
    settings.language_plugins.formatter_for(settings, path)
}

/// An enabled plugin can format a file even when its native formatter is off.
pub(crate) fn plugin_formats(
    settings: &Settings,
    path: &Utf8Path,
    file_source: DocumentFileSource,
) -> bool {
    overriding_formatter(settings, path, file_source).is_some()
        || additive_formats(settings, path, file_source)
}

fn additive_formats(settings: &Settings, path: &Utf8Path, file_source: DocumentFileSource) -> bool {
    !settings.language_plugins.additive.is_empty()
        && !is_script_only_component(path, file_source)
        && settings
            .language_plugins
            .additive
            .iter()
            .any(|plugin| plugin.claims(path) && formatter_on(settings, path, Some(plugin)))
}

pub(crate) fn plugins_handle_formatting(
    capabilities: &Capabilities,
    settings: &SettingsWithEditor,
    path: &Utf8Path,
    source: DocumentFileSource,
) -> bool {
    overriding_formatter(settings.effective_settings(), path, source).is_some()
        || only_additive_plugins_format(capabilities, settings, path, source)
}

pub(crate) fn only_additive_plugins_format(
    capabilities: &Capabilities,
    settings: &SettingsWithEditor,
    path: &Utf8Path,
    file_source: DocumentFileSource,
) -> bool {
    additive_formats(settings.effective_settings(), path, file_source)
        && capabilities
            .enabled_for_path
            .formatter
            .is_some_and(|enabled| !enabled(path, settings))
}

/// Keep the native parse for diagnostics, but give the formatter the original
/// source. An unchanged plugin result must also skip the native formatter.
pub(crate) fn format_instead_of_builtin(
    capabilities: &Capabilities,
    settings: &SettingsWithEditor,
    path: &Utf8Path,
    source: DocumentFileSource,
    text: impl FnOnce() -> String,
    range: Option<TextRange>,
) -> Result<Option<Printed>, WorkspaceError> {
    if matches!(source, DocumentFileSource::Plugin(_)) {
        return Ok(None);
    }
    let effective = settings.effective_settings();
    if let Some(plugin) = overriding_formatter(effective, path, source) {
        return match range {
            Some(range) => format_range_text(plugin, effective, path, text(), range),
            None => format_text(plugin, effective, path, text()).map(printed),
        }
        .map(Some);
    }
    if range.is_none() && only_additive_plugins_format(capabilities, settings, path, source) {
        let code = text();
        let formatted = format_after_builtin(effective, path, source, &code)?;
        return Ok(Some(printed(formatted.unwrap_or(code))));
    }
    Ok(None)
}

/// Formats `code`, the output of Biome's formatter for the file at `path`,
/// with the additive plugins that match the file. Returns `None` when the
/// code stays as it is.
pub(crate) fn format_after_builtin(
    settings: &Settings,
    path: &Utf8Path,
    file_source: DocumentFileSource,
    code: &str,
) -> Result<Option<String>, WorkspaceError> {
    if settings.language_plugins.additive.is_empty()
        // A file of a plugin language gets them from its plugin.
        || matches!(file_source, DocumentFileSource::Plugin(_))
        // The formatter output is only the script part of the file, a
        // fragment the plugins would misread.
        || is_script_only_component(path, file_source)
    {
        return Ok(None);
    }
    format_with(
        settings.language_plugins.additive.iter(),
        settings,
        path,
        code,
    )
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
    format_range_text(
        plugin,
        settings.effective_settings(),
        path.as_path(),
        text,
        range,
    )
}

fn format_range_text(
    plugin: &LanguagePlugin,
    settings: &Settings,
    path: &Utf8Path,
    text: String,
    range: TextRange,
) -> Result<Printed, WorkspaceError> {
    if !plugin.plugin.plugin().supports_range_formatting()
        || range == TextRange::up_to(TextSize::of(text.as_str()))
    {
        // A plugin that can't format a range formats the whole file, as
        // `format` does.
        return format_text(plugin, settings, path, text).map(printed);
    }
    // Additive plugins format whole files only, so they don't run on a range.
    let outcome = plugin
        .plugin
        .format_with_overrides(
            &guest_path(settings, path),
            &text,
            Some((u32::from(range.start()), u32::from(range.end()))),
            &override_config(plugin, settings, path),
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

fn lint(params: LintParams) -> LintResults {
    let mut process_lint = ProcessLint::new(&params);
    let mut failures = Vec::new();
    let settings = params.settings.as_ref();

    if let Some(plugin) = plugin_for(settings, &params.language, params.path.as_path()) {
        let categories = plugin.analysis_categories(
            params.settings.effective_settings(),
            params.path.as_path(),
            params.categories,
            params.only,
        );
        let capabilities = plugin.plugin.plugin().shape().capabilities;
        let syntax_only = categories.is_empty()
            && !plugin.additive
            && (capabilities.lint || capabilities.syntax_diagnostics)
            && params.categories.is_syntax();
        if syntax_only || !categories.is_empty() {
            let text = params
                .parsed_source
                .tree::<PluginRoot>(&params.workspace_db)
                .text();
            let path = guest_path(settings, params.path.as_path());
            let result = if syntax_only {
                plugin
                    .plugin
                    .syntax_diagnostics_with_counts(&path, &text, params.pull_code_actions)
            } else {
                let mut kinds = categories.clone();
                if kinds.contains(&AnalysisCategory::Lint) {
                    kinds.push(AnalysisCategory::Syntax);
                }
                let request = plugin
                    .lint_request(
                        kinds,
                        params.only,
                        params.skip,
                        params.suppression_reason.clone(),
                    )
                    .with_actions(params.pull_code_actions);
                plugin.plugin.lint(&path, &text, &request)
            };
            match result {
                Ok(outcome) => {
                    let parse_errors = params.parsed_source.diagnostics(&params.workspace_db);
                    for mut diagnostic in outcome.analysis.diagnostics {
                        let category = diagnostic.category.take();
                        if syntax_only {
                            if severity(diagnostic.severity) >= Severity::Error {
                                continue;
                            }
                        } else if !requested(&categories, category.as_deref(), diagnostic.severity)
                        {
                            continue;
                        }
                        if category.is_none() && reported_by_parse(&diagnostic, parse_errors) {
                            continue;
                        }
                        // The guest may send actions that weren't asked for.
                        if !params.pull_code_actions {
                            diagnostic.actions.clear();
                        }
                        process_lint.process_diagnostic(
                            category.as_deref(),
                            severity(diagnostic.severity),
                            tags(&diagnostic.tags).is_internal(),
                            |severity| {
                                biome_diagnostics::serde::Diagnostic::new(GuestDiagnostic::new(
                                    plugin,
                                    diagnostic,
                                    category.as_deref(),
                                    severity,
                                    &text,
                                ))
                            },
                        );
                    }
                    process_lint.skip(u32::try_from(outcome.dropped).unwrap_or(u32::MAX));
                }
                // The parser already reports failures of the syntax export.
                Err(_) if syntax_only => {}
                Err(error) => failures.push(biome_diagnostics::Error::from(plugin.error(error))),
            }
        }
    }

    process_lint.into_result(
        params.parsed_source.serde_diagnostics(&params.workspace_db),
        failures,
    )
}

/// Whether `parse` already reported `diagnostic`, an uncategorised diagnostic
/// of a lint answer: it reports the errors without a category that the guest
/// gives for a syntax request, with the same range and message.
fn reported_by_parse(
    diagnostic: &biome_plugin_types::Diagnostic,
    parse_errors: &[ParseDiagnostic],
) -> bool {
    if severity(diagnostic.severity) < Severity::Error {
        return false;
    }
    let span = diagnostic
        .range
        .map_or_else(|| TextRange::empty(TextSize::from(0)), text_range);
    let message: String = diagnostic
        .message
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    parse_errors
        .iter()
        .any(|error| error.span() == Some(span) && PrintDescription(error).to_string() == message)
}

/// Whether a diagnostic of `category` and `severity` is a result of the
/// analyses in `categories`. A guest may answer with more than was asked for,
/// and only the requested kinds are reported.
fn requested(
    categories: &[AnalysisCategory],
    category: Option<&str>,
    severity: biome_plugin_types::Severity,
) -> bool {
    match category {
        Some(category) if category.starts_with("assist/") => {
            categories.contains(&AnalysisCategory::Assist)
        }
        // Syntax errors are reported by `parse`.
        Some("parse") if severity >= biome_plugin_types::Severity::Error => false,
        // Suppression problems and uncategorised diagnostics count as lint
        // results.
        _ => categories.contains(&AnalysisCategory::Lint),
    }
}

/// Returns the actions of the guest's diagnostics around `params.range`, for
/// editors. A failed analysis leaves the file without actions, because
/// `lint` reports the failure.
fn code_actions(params: CodeActionsParams) -> PullActionsResult {
    let mut actions = Vec::new();
    let settings = params.settings.as_ref();
    let path = params.path.as_path();
    let Some(plugin) = plugin_for(settings, &params.language, path) else {
        return PullActionsResult { actions };
    };
    let categories = plugin.analysis_categories(
        params.settings.effective_settings(),
        path,
        params.categories,
        params.only,
    );
    if categories.is_empty() {
        return PullActionsResult { actions };
    }
    let text = params
        .parsed_source
        .tree::<PluginRoot>(&params.workspace_db)
        .text();
    let ranges = params
        .range
        .and_then(|range| ByteRange::new(range.start().into(), range.end().into()));
    let request = plugin
        .lint_request(
            categories.clone(),
            params.only,
            params.skip,
            params.suppression_reason.clone(),
        )
        .with_actions(true)
        .with_ranges(ranges.into_iter().collect());
    let Ok(outcome) = plugin
        .plugin
        .lint(&guest_path(settings, path), &text, &request)
    else {
        return PullActionsResult { actions };
    };
    for diagnostic in outcome.analysis.diagnostics {
        let near = |range: TextRange| {
            params
                .range
                .is_none_or(|cursor| cursor.intersect(range).is_some())
        };
        if !requested(
            &categories,
            diagnostic.category.as_deref(),
            diagnostic.severity,
        ) || !diagnostic.range.map(text_range).is_none_or(near)
        {
            continue;
        }
        // The guest computes the edits with the diagnostics, so the actions
        // are complete even when the editor resolves them later.
        actions.extend(diagnostic.actions.iter().map(|action| {
            let suggestion = code_suggestion(action, &text);
            CodeAction {
                category: action_category(&action.category.kind),
                rule_name: None,
                applicability: Some(suggestion.applicability),
                suggestion: Some(suggestion),
                offset: None,
            }
        }));
    }
    PullActionsResult { actions }
}

/// Maps the kind of a guest action, such as `quickFix` or
/// `source.fixAll.myRule`, to Biome's category of code actions, which appends
/// `.biome` to the kind it reports to editors.
fn action_category(kind: &str) -> ActionCategory {
    let (base, tag) = kind.split_once('.').unwrap_or((kind, ""));
    match base {
        "quickFix" if tag.starts_with("suppressRule.topLevel") => {
            ActionCategory::Other(OtherActionCategory::ToplevelSuppression)
        }
        "quickFix" if tag.starts_with("suppressRule") => {
            ActionCategory::Other(OtherActionCategory::InlineSuppression)
        }
        "quickFix" => ActionCategory::QuickFix(tag.to_string().into()),
        "source" if tag.is_empty() => ActionCategory::Source(SourceActionKind::None),
        "source" if tag == "fixAll" || tag.starts_with("fixAll.") => {
            ActionCategory::Source(SourceActionKind::FixAll)
        }
        "source" => ActionCategory::Source(SourceActionKind::Other(tag.to_string().into())),
        "refactor" if tag.is_empty() => ActionCategory::Refactor(RefactorKind::None),
        "refactor" => ActionCategory::Refactor(RefactorKind::Other(tag.to_string().into())),
        _ => ActionCategory::Other(OtherActionCategory::Generic(kind.to_string().into())),
    }
}

/// Converts a guest action on `text` to a code suggestion, whose edit spans
/// the whole text as Biome's own suggestions do.
fn code_suggestion(action: &Action, text: &str) -> CodeSuggestion {
    let span = match (action.edits.first(), action.edits.last()) {
        (Some(first), Some(last)) => TextRange::new(
            TextSize::from(first.range.start()),
            TextSize::from(last.range.end()),
        ),
        _ => TextRange::empty(TextSize::from(0)),
    };
    CodeSuggestion {
        span,
        applicability: match action.applicability {
            biome_plugin_types::Applicability::Always => Applicability::Always,
            biome_plugin_types::Applicability::MaybeIncorrect => Applicability::MaybeIncorrect,
        },
        msg: markup_of(&action.message),
        suggestion: diff_of_edits(text, &action.edits),
        labels: Vec::new(),
    }
}

fn fix_all(params: FixAllParams) -> Result<Option<FixedFileResult>, WorkspaceError> {
    let source = params.document_file_source;
    let settings = params.settings.as_ref();
    let plugin = plugin_for(settings, &source, params.biome_path.as_path())
        .ok_or_else(|| missing_plugin(&source, params.biome_path))?;
    let text = params
        .parsed_source
        .tree::<PluginRoot>(&params.workspace_db)
        .text();
    let mut categories = plugin.analysis_categories(
        params.settings.effective_settings(),
        params.biome_path.as_path(),
        params.rule_categories,
        params.only,
    );
    let count_syntax = params.collect_final_diagnostics && params.rule_categories.is_syntax();
    let can_fix = plugin.plugin.plugin().shape().capabilities.fix_all;
    if categories.is_empty() || (!can_fix && !params.collect_final_diagnostics) {
        return Ok(Some(FixedFileResult {
            root: send_root(&text),
            skipped_suggested_fixes: 0,
            actions: Vec::new(),
            errors: if count_syntax {
                params.parsed_source.diagnostics(&params.workspace_db).len()
            } else {
                0
            },
        }));
    }
    if count_syntax {
        categories.push(AnalysisCategory::Syntax);
    }
    let mode = match params.fix_file_mode {
        FixFileMode::SafeFixes => FixMode::Safe,
        FixFileMode::SafeAndUnsafeFixes => FixMode::SafeAndUnsafe,
        FixFileMode::ApplySuppressions => FixMode::Suppressions,
    };
    // In safe mode, the remaining diagnostics carry their actions, so that the
    // unsafe fixes left unapplied can be counted.
    let request = plugin
        .lint_request(
            categories,
            params.only,
            params.skip,
            params.suppression_reason.clone(),
        )
        .with_fix_mode(mode)
        .with_actions(mode == FixMode::Safe);
    let path = guest_path(settings, params.biome_path.as_path());
    let outcome = if can_fix {
        plugin.plugin.fix_all(&path, &text, &request)
    } else {
        plugin
            .plugin
            .lint(&path, &text, &request)
            .map(|result| biome_plugin_host::FixAllOutcome {
                text: None,
                analysis: result.analysis,
            })
    }
    .map_err(|error| plugin.error(error))?;
    let mut errors = 0;
    let mut skipped_suggested_fixes = 0;
    for diagnostic in &outcome.analysis.diagnostics {
        if severity(diagnostic.severity) >= Severity::Error
            && (diagnostic.category.as_deref() == Some("parse")
                || (diagnostic.category.is_none()
                    && count_syntax
                    && !request.categories.contains(&AnalysisCategory::Lint)))
        {
            errors += usize::from(count_syntax);
            continue;
        }
        if !requested(
            &request.categories,
            diagnostic.category.as_deref(),
            diagnostic.severity,
        ) {
            continue;
        }
        errors += usize::from(severity(diagnostic.severity) >= Severity::Error);
        if mode == FixMode::Safe {
            skipped_suggested_fixes += diagnostic
                .actions
                .iter()
                .filter(|action| {
                    action.applicability == biome_plugin_types::Applicability::MaybeIncorrect
                        && matches!(
                            action_category(&action.category.kind),
                            ActionCategory::QuickFix(_)
                        )
                })
                .count();
        }
    }
    let (root, actions) = match outcome.text {
        Some(fixed) => {
            // The plugin doesn't say which fixes it applied, so the result
            // has one action covering the changed text.
            let action = crate::workspace::FixAction {
                rule_name: None,
                range: changed_range(&text, &fixed),
            };
            (send_root(&fixed), vec![action])
        }
        None => (send_root(&text), Vec::new()),
    };
    Ok(Some(FixedFileResult {
        root,
        skipped_suggested_fixes: u32::try_from(skipped_suggested_fixes).unwrap_or(u32::MAX),
        actions,
        errors,
    }))
}

/// Returns the range of `old` that differs from `new`, trimmed of their
/// common prefix and suffix on character boundaries.
fn changed_range(old: &str, new: &str) -> TextRange {
    let prefix = old
        .char_indices()
        .zip(new.chars())
        .find(|((_, old), new)| old != new)
        .map_or(old.len().min(new.len()), |((index, _), _)| index);
    let suffix = old[prefix..]
        .chars()
        .rev()
        .zip(new[prefix..].chars().rev())
        .take_while(|(old, new)| old == new)
        .map(|(old, _)| old.len_utf8())
        .sum::<usize>();
    let end = old.len() - suffix;
    TextRange::new(
        TextSize::from(prefix as u32),
        TextSize::from(end.max(prefix) as u32),
    )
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

fn log_category(category: biome_plugin_types::LogCategory) -> LogCategory {
    match category {
        biome_plugin_types::LogCategory::None => LogCategory::None,
        biome_plugin_types::LogCategory::Info => LogCategory::Info,
        biome_plugin_types::LogCategory::Warn => LogCategory::Warn,
        biome_plugin_types::LogCategory::Error => LogCategory::Error,
    }
}

/// Maps the tags of a guest diagnostic. `Fixable` is left out, because a
/// diagnostic is fixable when it carries a code suggestion.
fn tags(tags: &[Tag]) -> DiagnosticTags {
    tags.iter()
        .map(|tag| match tag {
            Tag::Fixable => DiagnosticTags::empty(),
            Tag::Internal => DiagnosticTags::INTERNAL,
            Tag::UnnecessaryCode => DiagnosticTags::UNNECESSARY_CODE,
            Tag::DeprecatedCode => DiagnosticTags::DEPRECATED_CODE,
            Tag::Verbose => DiagnosticTags::VERBOSE,
        })
        .fold(DiagnosticTags::empty(), DiagnosticTags::union)
}

/// A diagnostic reported by a plugin, in Biome's diagnostic model.
///
/// Declared rules use language-qualified categories. Undeclared rules fall
/// back to `plugin`. The workspace and CLI supply the path and source text.
#[derive(Debug, Diagnostic)]
struct GuestDiagnostic {
    #[category]
    category: &'static Category,
    #[severity]
    severity: Severity,
    #[message]
    #[description]
    message: MessageAndDescription,
    #[location(span)]
    range: Option<TextRange>,
    #[tags]
    tags: DiagnosticTags,
    #[advice]
    advices: GuestAdvices,
}

impl GuestDiagnostic {
    /// Converts `diagnostic`, reported by `plugin` for `text` in `category`,
    /// with its final `severity`.
    fn new(
        plugin: &LanguagePlugin,
        diagnostic: biome_plugin_types::Diagnostic,
        category: Option<&str>,
        severity: Severity,
        text: &str,
    ) -> Self {
        let mut advices = Vec::with_capacity(diagnostic.advices.len() + 2);
        let rule = category.and_then(|category| {
            category
                .split_once('/')
                .filter(|(kind, _)| matches!(*kind, "lint" | "assist"))
        });
        let diagnostic_category = match rule {
            Some((kind, rule)) => {
                let name = plugin.name();
                advices.push(GuestAdvice::Log(
                    LogCategory::Info,
                    markup! { "Plugin: "{name} }.to_owned(),
                ));
                // A rule's category is `<kind>/<language>/<group>/<rule>`, so
                // that it is told apart from the rules of other languages.
                // Categories are kept for the life of the process, so only
                // the rules that the plugin declares get one.
                let declared = plugin.plugin.plugin().lint_info().is_some_and(|info| {
                    let declared_kind = match kind {
                        "lint" => biome_plugin_types::RuleKind::Lint,
                        _ => biome_plugin_types::RuleKind::Assist,
                    };
                    info.rules.iter().any(|declared| {
                        declared.kind == declared_kind
                            && rule.split_once('/').is_some_and(|(group, name)| {
                                declared.group == group && declared.name == name
                            })
                    })
                });
                if declared {
                    biome_diagnostics::register_category(
                        &format!("{kind}/{}/{rule}", plugin.language.key.as_str()),
                        diagnostic.link.as_deref(),
                    )
                } else {
                    category!("plugin")
                }
            }
            // A suppression category is one of Biome's.
            None => category
                .and_then(|category| category.parse().ok())
                .unwrap_or(category!("plugin")),
        };
        advices.extend(
            diagnostic
                .advices
                .into_iter()
                .map(|advice| GuestAdvice::new(advice, text)),
        );
        // As for Biome's rules, only the fixes of the rule are suggested,
        // not its suppressions.
        let suggestions: Vec<_> = diagnostic
            .actions
            .iter()
            .filter(|action| {
                matches!(
                    action_category(&action.category.kind),
                    ActionCategory::QuickFix(_)
                )
            })
            .map(|action| {
                let suggestion = code_suggestion(action, text);
                GuestAdvice::Suggestion(CodeSuggestionAdvice {
                    applicability: suggestion.applicability,
                    msg: suggestion.msg,
                    suggestion: suggestion.suggestion,
                })
            })
            .collect();
        let mut tags = tags(&diagnostic.tags);
        if !suggestions.is_empty() {
            tags |= DiagnosticTags::FIXABLE;
        }
        if let Some(link) = diagnostic.link {
            advices.push(GuestAdvice::Log(
                LogCategory::Info,
                markup! { "Learn more: "{link}}.to_owned(),
            ));
        }
        advices.extend(suggestions);
        Self {
            category: diagnostic_category,
            severity,
            message: markup_of(&diagnostic.message).into(),
            range: diagnostic.range.map(text_range),
            tags,
            advices: GuestAdvices(advices),
        }
    }
}

/// An advice of a guest diagnostic, with its text resolved.
#[derive(Debug)]
enum GuestAdvice {
    Log(LogCategory, MarkupBuf),
    List(Vec<MarkupBuf>),
    Frame(TextRange),
    Command(String),
    Diff(biome_text_edit::TextEdit),
    Group(MarkupBuf, GuestAdvices),
    Suggestion(CodeSuggestionAdvice<MarkupBuf>),
}

impl GuestAdvice {
    fn new(advice: Advice, text: &str) -> Self {
        match advice {
            Advice::Log(log) => Self::Log(log_category(log.category), markup_of(&log.message)),
            Advice::List(list) => {
                Self::List(list.items.iter().map(|item| markup_of(item)).collect())
            }
            Advice::Frame(frame) => Self::Frame(text_range(frame.range)),
            Advice::Command(command) => Self::Command(command.command),
            Advice::Diff(diff) => Self::Diff(diff_of_edits(text, &diff.edits)),
            Advice::Group(group) => Self::Group(
                markup_of(&group.title),
                GuestAdvices(
                    group
                        .advices
                        .into_iter()
                        .map(|advice| Self::new(advice.into(), text))
                        .collect(),
                ),
            ),
        }
    }
}

#[derive(Debug)]
struct GuestAdvices(Vec<GuestAdvice>);

impl Advices for GuestAdvices {
    fn record(&self, visitor: &mut dyn Visit) -> io::Result<()> {
        for advice in &self.0 {
            match advice {
                GuestAdvice::Log(category, message) => visitor.record_log(*category, message)?,
                GuestAdvice::List(items) => {
                    let items: Vec<_> = items
                        .iter()
                        .map(|item| item as &dyn biome_console::fmt::Display)
                        .collect();
                    visitor.record_list(&items)?;
                }
                GuestAdvice::Frame(range) => {
                    visitor.record_frame(Location::builder().span(range).build())?;
                }
                GuestAdvice::Command(command) => visitor.record_command(command)?,
                GuestAdvice::Diff(diff) => visitor.record_diff(diff)?,
                GuestAdvice::Group(title, advices) => visitor.record_group(title, advices)?,
                GuestAdvice::Suggestion(suggestion) => suggestion.record(visitor)?,
            }
        }
        Ok(())
    }
}

/// The diff that `edits`, sorted and not overlapping as the host checks,
/// make to `text`.
fn diff_of_edits(text: &str, edits: &[TextEdit]) -> biome_text_edit::TextEdit {
    let mut builder = biome_text_edit::TextEdit::builder();
    let mut cursor = 0;
    for edit in edits {
        let start = edit.range.start() as usize;
        let end = edit.range.end() as usize;
        if cursor < start {
            builder.equal(&text[cursor..start]);
        }
        builder.with_unicode_words_diff(&text[start..end], &edit.replacement);
        cursor = end;
    }
    if cursor < text.len() {
        builder.equal(&text[cursor..]);
    }
    builder.finish()
}

#[cfg(test)]
#[path = "plugin.tests.rs"]
mod tests;
