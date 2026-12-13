use crate::TestArgs as Args;
use crate::run_cli;
use crate::run_cli_with_dyn_fs;
use crate::snap_test::{SnapshotPayload, assert_cli_snapshot};
use biome_console::BufferConsole;
use biome_fs::{MemoryFileSystem, TemporaryFs};
use biome_plugin_host::testing::TestGuest;
use biome_plugin_types::{
    Action, ActionCategory, Advice, Analysis, Applicability, ByteRange, CommandAdvice, ConfigIssue,
    Diagnostic, DiffAdvice, FrameAdvice, GroupAdvice, LanguageInfo, LeafAdvice, LintInfo,
    ListAdvice, LogAdvice, LogCategory, RuleInfo, Severity, Span, TextEdit,
};

/// The test guest appends a newline to text that doesn't end in one, and
/// fails on text that starts with `e`.
fn plain_guest(extension: &str) -> Vec<u8> {
    let mut guest = TestGuest::plain();
    guest.add(
        "info",
        format!(
            r#"{{"name":"test-plugin","version":"1.0.0","configKey":"{extension}","helpUrl":"","configSchemaUrl":""}}"#
        )
        .as_bytes(),
    );
    guest.add(
        "matching",
        format!(r#"{{"fileExtensions":["{extension}"],"fileNames":[]}}"#).as_bytes(),
    );
    guest.bytes()
}

fn lint_guest(extension: &str) -> Vec<u8> {
    let lint_info = LintInfo::new(extension, "Sample").with_rules(vec![RuleInfo::new(
        "style",
        "noThing",
        Severity::Warning,
        "1.0.0",
        "Disallows things.",
    )]);
    let analysis = Analysis::new().with_diagnostics(vec![
        Diagnostic::new(Severity::Warning, vec![Span::plain("A thing.")])
            .with_category("lint/style/noThing")
            .with_range(ByteRange::new(0, 3).unwrap())
            .with_link("https://example.com/rules/no-thing"),
    ]);
    let mut guest = TestGuest::with_lint(&lint_info, &analysis);
    guest.add(
        "matching",
        format!(r#"{{"fileExtensions":["{extension}"],"fileNames":[]}}"#).as_bytes(),
    );
    guest.bytes()
}

/// Writes the module next to `biome.json` in a temporary folder. The module
/// is not one of the folder's tracked files, so snapshots leave it out.
fn setup(name: &str, guest: Vec<u8>, files: &[(&str, &str)]) -> TemporaryFs {
    let mut fs = TemporaryFs::new(name);
    let config = fs.create_file("biome.json", r#"{ "plugins": ["./plugin.wasm"] }"#);
    std::fs::write(config.with_file_name("plugin.wasm"), guest).unwrap();
    for (path, content) in files {
        fs.create_file(path, content);
    }
    fs
}

fn run(fs: &TemporaryFs, console: &mut BufferConsole, args: &[&str]) -> crate::CliRunResult {
    // Every argument after the command that isn't an option is a file.
    let args = args
        .iter()
        .enumerate()
        .map(|(index, arg)| {
            if index == 0 || arg.starts_with('-') {
                arg.to_string()
            } else {
                format!("{}/{arg}", fs.cli_path())
            }
        })
        .collect::<Vec<_>>();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cli_with_dyn_fs(
        Box::new(fs.create_os()),
        console,
        Args::from(args.as_slice()),
    )
}

fn snapshot(name: &str, fs: &TemporaryFs, console: BufferConsole, result: crate::CliRunResult) {
    assert_cli_snapshot(SnapshotPayload::new(
        module_path!(),
        name,
        fs.create_mem(),
        console,
        result,
    ));
}

fn read(fs: &TemporaryFs, file: &str) -> String {
    std::fs::read_to_string(format!("{}/{file}", fs.cli_path())).unwrap()
}

#[test]
fn format_writes_plugin_language_files() {
    let fs = setup(
        "format_writes_plugin_language_files",
        plain_guest("clifmt"),
        &[("a.clifmt", "abc")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "--write", "a.clifmt"]);

    assert!(result.is_ok(), "run_cli returned {result:?}");
    assert_eq!(read(&fs, "a.clifmt"), "abc\n");
    snapshot("format_writes_plugin_language_files", &fs, console, result);
}

#[test]
fn format_reports_a_plugin_failure() {
    let fs = setup(
        "format_reports_a_plugin_failure",
        plain_guest("clierr"),
        &[("a.clierr", "error")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "a.clierr"]);

    assert!(result.is_err(), "run_cli returned {result:?}");
    snapshot("format_reports_a_plugin_failure", &fs, console, result);
}

#[test]
fn lint_reports_plugin_rule_diagnostics() {
    let fs = setup(
        "lint_reports_plugin_rule_diagnostics",
        lint_guest("clilint"),
        &[("a.clilint", "abc\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["lint", "a.clilint"]);

    assert!(result.is_ok(), "run_cli returned {result:?}");
    snapshot("lint_reports_plugin_rule_diagnostics", &fs, console, result);
}

#[test]
fn lint_write_applies_plugin_fixes() {
    let fs = setup(
        "lint_write_applies_plugin_fixes",
        lint_guest("clifix"),
        &[("a.clifix", "abc\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["lint", "--write", "a.clifix"]);

    assert!(result.is_ok(), "run_cli returned {result:?}");
    assert_eq!(read(&fs, "a.clifix"), "fixed\n");
    snapshot("lint_write_applies_plugin_fixes", &fs, console, result);
}

#[test]
fn missing_plugin_module_is_an_error() {
    let fs = MemoryFileSystem::default();
    fs.insert(
        "biome.json".into(),
        r#"{ "plugins": ["./missing.wasm"] }"#.as_bytes(),
    );
    fs.insert("a.txt".into(), "abc".as_bytes());
    let mut console = BufferConsole::default();

    let (fs, result) = run_cli(fs, &mut console, Args::from(["format", "a.txt"].as_slice()));

    assert!(result.is_err(), "run_cli returned {result:?}");
    assert_cli_snapshot(SnapshotPayload::new(
        module_path!(),
        "missing_plugin_module_is_an_error",
        fs,
        console,
        result,
    ));
}

/// A guest that reports an unknown key at each of `severities`, at
/// `linter.rules.styl` and then `linter.rules.styl2`, ...
fn guest_with_option_issues(extension: &str, severities: &[Severity]) -> Vec<u8> {
    let lint_info = LintInfo::new(extension, "Sample");
    let mut guest = TestGuest::with_lint(&lint_info, &Analysis::new());
    guest.add(
        "matching",
        format!(r#"{{"fileExtensions":["{extension}"],"fileNames":[]}}"#).as_bytes(),
    );
    let issues: Vec<_> = severities
        .iter()
        .enumerate()
        .map(|(index, severity)| {
            let key = if index == 0 {
                "styl".to_string()
            } else {
                format!("styl{}", index + 1)
            };
            ConfigIssue::new(
                vec!["linter".into(), "rules".into(), key],
                *severity,
                "Unknown key.",
            )
            .with_hint("Did you mean style?")
            .with_known_keys(vec!["style".into(), "suspicious".into()])
        })
        .collect();
    guest.set_config_issues(&issues);
    guest.bytes()
}

#[test]
fn plugin_option_warnings_are_reported() {
    let fs = setup(
        "plugin_option_warnings_are_reported",
        guest_with_option_issues("cliwarn", &[Severity::Warning, Severity::Information]),
        &[("a.cliwarn", "abc")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "--write", "a.cliwarn"]);

    assert!(result.is_ok(), "run_cli returned {result:?}");
    assert_eq!(read(&fs, "a.cliwarn"), "abc\n");
    snapshot("plugin_option_warnings_are_reported", &fs, console, result);
}

#[test]
fn plugin_option_errors_stop_the_run() {
    let fs = setup(
        "plugin_option_errors_stop_the_run",
        guest_with_option_issues("clioerr", &[Severity::Error, Severity::Warning]),
        &[("a.clioerr", "abc")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "a.clioerr"]);

    assert!(result.is_err(), "run_cli returned {result:?}");
    snapshot("plugin_option_errors_stop_the_run", &fs, console, result);
}

/// One module claiming several extensions, as a dprint plugin does for the
/// dialects of a language, handles every file it claims.
#[test]
fn one_plugin_formats_every_extension_it_claims() {
    let mut guest = TestGuest::plain();
    guest.add(
        "matching",
        br#"{"fileExtensions":["clia","clib"],"fileNames":["CLIFILE"]}"#,
    );
    let fs = setup(
        "one_plugin_formats_every_extension_it_claims",
        guest.bytes(),
        &[("a.clia", "abc"), ("b.clib", "def"), ("CLIFILE", "ghi")],
    );
    let mut console = BufferConsole::default();
    let result = run(
        &fs,
        &mut console,
        &["format", "--write", "a.clia", "b.clib", "CLIFILE"],
    );
    assert!(result.is_ok(), "run_cli returned {result:?}");
    assert_eq!(read(&fs, "a.clia"), "abc\n");
    assert_eq!(read(&fs, "b.clib"), "def\n");
    assert_eq!(read(&fs, "CLIFILE"), "ghi\n");
    snapshot(
        "one_plugin_formats_every_extension_it_claims",
        &fs,
        console,
        result,
    );
}

/// Writes `config` as `biome.json` and each module next to it, in a
/// temporary folder.
fn setup_with_config(
    name: &str,
    config: &str,
    modules: &[(&str, Vec<u8>)],
    files: &[(&str, &str)],
) -> TemporaryFs {
    let mut fs = TemporaryFs::new(name);
    let config = fs.create_file("biome.json", config);
    for (module, bytes) in modules {
        std::fs::write(config.with_file_name(module), bytes).unwrap();
    }
    for (path, content) in files {
        fs.create_file(path, content);
    }
    fs
}

/// A plugin for the language `key` that claims `extensions` and has the
/// further language `key-query`, which takes the extension `query`.
fn guest_with_query_language(key: &str, extensions: &[&str], query: &str) -> Vec<u8> {
    let lint_info = LintInfo::new(key, "Sample").with_languages(vec![
        LanguageInfo::new(format!("{key}-query"), "Sample Query")
            .with_file_extensions(vec![query.to_string()]),
    ]);
    let mut guest = TestGuest::with_lint(&lint_info, &Analysis::new());
    guest.add(
        "matching",
        serde_json::json!({ "fileExtensions": extensions, "fileNames": [] })
            .to_string()
            .as_bytes(),
    );
    guest.bytes()
}

/// A plugin without the lint extension whose `format` appends `suffix`.
fn suffix_guest(key: &str, extensions: &[&str], additive: bool, suffix: &str) -> Vec<u8> {
    let mut guest = TestGuest::plain();
    guest.add(
        "info",
        format!(
            r#"{{"name":"{key}","version":"1.0.0","configKey":"{key}","helpUrl":"","configSchemaUrl":""}}"#
        )
        .as_bytes(),
    );
    guest.add(
        "matching",
        serde_json::json!({ "fileExtensions": extensions, "fileNames": [], "additive": additive })
            .to_string()
            .as_bytes(),
    );
    guest.set_suffix(suffix.as_bytes());
    guest.bytes()
}

#[test]
fn further_languages_have_their_own_switches() {
    let fs = setup_with_config(
        "further_languages_have_their_own_switches",
        r#"{
            "plugins": [{
                "path": "./plugin.wasm",
                "languages": { "climain-query": { "formatter": { "enabled": false } } }
            }]
        }"#,
        &[(
            "plugin.wasm",
            guest_with_query_language("climain", &["climain", "cliquery"], "cliquery"),
        )],
        &[("a.climain", "abc"), ("b.cliquery", "def")],
    );
    let mut console = BufferConsole::default();
    let result = run(
        &fs,
        &mut console,
        &["format", "--write", "a.climain", "b.cliquery"],
    );

    assert!(result.is_ok(), "run_cli returned {result:?}");
    assert_eq!(read(&fs, "a.climain"), "abc\n");
    assert_eq!(read(&fs, "b.cliquery"), "def");
    snapshot(
        "further_languages_have_their_own_switches",
        &fs,
        console,
        result,
    );
}

#[test]
fn unknown_language_switch_is_an_error() {
    let fs = setup_with_config(
        "unknown_language_switch_is_an_error",
        r#"{
            "plugins": [{
                "path": "./plugin.wasm",
                "languages": { "cliother": { "linter": { "enabled": false } } }
            }]
        }"#,
        &[(
            "plugin.wasm",
            guest_with_query_language("cliunk", &["cliunk", "cliunkq"], "cliunkq"),
        )],
        &[("a.cliunk", "abc")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "a.cliunk"]);

    assert!(result.is_err(), "run_cli returned {result:?}");
    snapshot("unknown_language_switch_is_an_error", &fs, console, result);
}

/// As in dprint, the plugins that format a file run in the order of their
/// entries, each on the output of the one before.
#[test]
fn additive_plugins_format_around_the_language_plugin() {
    let fs = setup_with_config(
        "additive_plugins_format_around_the_language_plugin",
        r#"{ "plugins": ["./before.wasm", "./main.wasm", "./after.wasm"] }"#,
        &[
            (
                "before.wasm",
                suffix_guest("clibefore", &["cliadd"], true, "[before]"),
            ),
            (
                "main.wasm",
                suffix_guest("cliaddmain", &["cliadd"], false, "[main]"),
            ),
            (
                "after.wasm",
                suffix_guest("cliafter", &["cliadd"], true, "[after]"),
            ),
        ],
        &[("a.cliadd", "a")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "--write", "a.cliadd"]);

    assert!(result.is_ok(), "run_cli returned {result:?}");
    assert_eq!(read(&fs, "a.cliadd"), "a[before][main][after]");
    snapshot(
        "additive_plugins_format_around_the_language_plugin",
        &fs,
        console,
        result,
    );
}

/// Additive plugins format a file in a built-in language after Biome does.
#[test]
fn additive_plugins_format_after_biome() {
    let fs = setup_with_config(
        "additive_plugins_format_after_biome",
        r#"{ "plugins": ["./additive.wasm"] }"#,
        &[(
            "additive.wasm",
            suffix_guest("clijsonadd", &["jsonc"], true, "// a\n"),
        )],
        &[("a.jsonc", "{ \"a\":1 }")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "--write", "a.jsonc"]);

    assert!(result.is_ok(), "run_cli returned {result:?}");
    assert_eq!(read(&fs, "a.jsonc"), "{ \"a\": 1 }\n// a\n");
    snapshot("additive_plugins_format_after_biome", &fs, console, result);
}

/// dprint formats a file that only additive plugins match with each of them.
#[test]
fn additive_plugins_format_files_no_language_claims() {
    let fs = setup_with_config(
        "additive_plugins_format_files_no_language_claims",
        r#"{ "plugins": ["./first.wasm", "./second.wasm"] }"#,
        &[
            (
                "first.wasm",
                suffix_guest("clifirst", &["clionly"], true, "[first]"),
            ),
            (
                "second.wasm",
                suffix_guest("clisecond", &["clionly"], true, "[second]"),
            ),
        ],
        &[("a.clionly", "a")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "--write", "a.clionly"]);

    assert!(result.is_ok(), "run_cli returned {result:?}");
    assert_eq!(read(&fs, "a.clionly"), "a[first][second]");
    snapshot(
        "additive_plugins_format_files_no_language_claims",
        &fs,
        console,
        result,
    );
}

/// A lint plugin for the language `extension` that reports `diagnostics`
/// for every file.
fn guest_reporting(extension: &str, diagnostics: Vec<Diagnostic>) -> Vec<u8> {
    let lint_info = LintInfo::new(extension, "Sample").with_rules(vec![
        RuleInfo::new(
            "style",
            "noThing",
            Severity::Warning,
            "1.0.0",
            "Disallows things.",
        ),
        RuleInfo::new(
            "suspicious",
            "noDebugger",
            Severity::Warning,
            "1.0.0",
            "Disallows debuggers.",
        ),
    ]);
    let mut guest =
        TestGuest::with_lint(&lint_info, &Analysis::new().with_diagnostics(diagnostics));
    guest.add(
        "matching",
        format!(r#"{{"fileExtensions":["{extension}"],"fileNames":[]}}"#).as_bytes(),
    );
    guest.bytes()
}

/// Errors that `--max-diagnostics` leaves out still fail the run.
#[test]
fn lint_fails_on_plugin_errors_past_max_diagnostics() {
    let error = Diagnostic::new(Severity::Error, vec![Span::plain("A thing.")])
        .with_category("lint/style/noThing")
        .with_range(ByteRange::new(0, 3).unwrap());
    let fs = setup(
        "lint_fails_on_plugin_errors_past_max_diagnostics",
        guest_reporting("climax", vec![error; 2]),
        &[("a.climax", "abc\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(
        &fs,
        &mut console,
        &["lint", "--max-diagnostics=0", "a.climax"],
    );

    assert!(result.is_err(), "run_cli returned {result:?}");
    snapshot(
        "lint_fails_on_plugin_errors_past_max_diagnostics",
        &fs,
        console,
        result,
    );
}

#[test]
fn lint_prints_every_kind_of_plugin_advice() {
    let range = |start, end| ByteRange::new(start, end).unwrap();
    let plain = |text: &str| vec![Span::plain(text)];
    let diagnostic = Diagnostic::new(Severity::Warning, plain("A thing."))
        .with_category("lint/style/noThing")
        .with_range(range(4, 9))
        .with_advices(vec![
            Advice::Log(LogAdvice::new(LogCategory::Warn, plain("Things are bad."))),
            Advice::List(ListAdvice::new(vec![plain("one"), plain("two")])),
            Advice::Frame(FrameAdvice::new(range(23, 28))),
            Advice::Command(CommandAdvice::new("cli --fix")),
            Advice::Diff(DiffAdvice::new(vec![
                TextEdit::new(range(4, 9), "stuff"),
                TextEdit::new(range(23, 28), "items"),
            ])),
            Advice::Group(GroupAdvice::new(
                plain("The other thing:"),
                vec![
                    LeafAdvice::Log(LogAdvice::new(LogCategory::Info, plain("It is here."))),
                    LeafAdvice::Frame(FrameAdvice::new(range(23, 28))),
                ],
            )),
        ]);
    let fs = setup(
        "lint_prints_every_kind_of_plugin_advice",
        guest_reporting("cliadvice", vec![diagnostic]),
        &[("a.cliadvice", "let thing = 1;\nlet one other = 2;\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["lint", "a.cliadvice"]);

    assert!(result.is_ok(), "run_cli returned {result:?}");
    snapshot(
        "lint_prints_every_kind_of_plugin_advice",
        &fs,
        console,
        result,
    );
}

#[test]
fn lint_shows_plugin_fix_suggestions() {
    let range = ByteRange::new(4, 9).unwrap();
    let diagnostic = Diagnostic::new(Severity::Warning, vec![Span::plain("A thing.")])
        .with_category("lint/style/noThing")
        .with_range(range)
        .with_actions(vec![Action::new(
            ActionCategory::new("quickFix"),
            Applicability::MaybeIncorrect,
            vec![Span::plain("Use "), Span::code("stuff"), Span::plain(".")],
            vec![TextEdit::new(range, "stuff")],
        )]);
    let fs = setup(
        "lint_shows_plugin_fix_suggestions",
        guest_reporting("clisuggest", vec![diagnostic]),
        &[("a.clisuggest", "let thing = 1;\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["lint", "a.clisuggest"]);

    assert!(result.is_ok(), "run_cli returned {result:?}");
    snapshot("lint_shows_plugin_fix_suggestions", &fs, console, result);
}

/// The diagnostics of a file that `format --write` changed are about the
/// written code, so a syntax error that an additive plugin adds is shown
/// there.
#[test]
fn format_write_reports_errors_in_the_written_code() {
    let fs = setup_with_config(
        "format_write_reports_errors_in_the_written_code",
        r#"{ "plugins": ["./additive.wasm"] }"#,
        &[(
            "additive.wasm",
            suffix_guest("clijsonbreak", &["json"], true, "// a\n"),
        )],
        &[("a.json", "{ \"a\":1 }")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "--write", "a.json"]);

    assert!(result.is_err(), "run_cli returned {result:?}");
    assert_eq!(read(&fs, "a.json"), "{ \"a\": 1 }\n// a\n");
    snapshot(
        "format_write_reports_errors_in_the_written_code",
        &fs,
        console,
        result,
    );
}

/// A selector of a language that no plugin provides stops the run with one
/// error, before any file is processed.
#[test]
fn unknown_language_selector_is_one_error() {
    let fs = setup(
        "unknown_language_selector_is_one_error",
        lint_guest("cliselect"),
        &[("a.cliselect", "abc\n"), ("b.cliselect", "abc\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(
        &fs,
        &mut console,
        &[
            "lint",
            "--only=lnit/suspicious/noDebugger",
            "a.cliselect",
            "b.cliselect",
        ],
    );

    assert!(result.is_err(), "run_cli returned {result:?}");
    snapshot(
        "unknown_language_selector_is_one_error",
        &fs,
        console,
        result,
    );
}

/// A rule of the plugin's language selects only that rule.
#[test]
fn only_selects_a_plugin_rule() {
    let fs = setup(
        "only_selects_a_plugin_rule",
        lint_guest("clionly"),
        &[("a.clionly", "abc\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(
        &fs,
        &mut console,
        &["lint", "--only=clionly/style/noThing", "a.clionly"],
    );

    assert!(result.is_ok(), "run_cli returned {result:?}");
    snapshot("only_selects_a_plugin_rule", &fs, console, result);
}

/// With Biome's formatter off, an additive plugin whose formatter is on
/// still formats a file of a built-in language, from its code as it is.
#[test]
fn additive_plugins_format_when_biome_formatter_is_off() {
    let fs = setup_with_config(
        "additive_plugins_format_when_biome_formatter_is_off",
        r#"{
  "formatter": { "enabled": false },
  "plugins": [{ "path": "./additive.wasm", "formatter": { "enabled": true } }]
}"#,
        &[(
            "additive.wasm",
            suffix_guest("clioffadd", &["jsonc"], true, "// a\n"),
        )],
        &[("a.jsonc", "{ \"a\":1 }\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "--write", "a.jsonc"]);

    assert!(result.is_ok(), "run_cli returned {result:?}");
    assert_eq!(read(&fs, "a.jsonc"), "{ \"a\":1 }\n// a\n");
    snapshot(
        "additive_plugins_format_when_biome_formatter_is_off",
        &fs,
        console,
        result,
    );
}

/// SARIF names a plugin rule by its category and link, without the
/// description of a Biome rule of the same name.
#[test]
fn sarif_reports_plugin_rules_by_their_category() {
    let diagnostic = Diagnostic::new(Severity::Warning, vec![Span::plain("A debugger.")])
        .with_category("lint/suspicious/noDebugger")
        .with_range(ByteRange::new(0, 3).unwrap())
        .with_link("https://example.com/rules/no-debugger");
    let fs = setup(
        "sarif_reports_plugin_rules_by_their_category",
        guest_reporting("clisarif", vec![diagnostic]),
        &[("a.clisarif", "abc\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(
        &fs,
        &mut console,
        &["lint", "--reporter=sarif", "a.clisarif"],
    );

    assert!(result.is_ok(), "run_cli returned {result:?}");
    let output: String = console
        .out_buffer
        .iter()
        .map(|message| format!("{:?}", message.content))
        .collect();
    assert!(
        output.contains("lint/clisarif/suspicious/noDebugger"),
        "{output}"
    );
    assert!(
        output.contains("https://example.com/rules/no-debugger"),
        "{output}"
    );
    assert!(!output.contains("Disallow the use of"), "{output}");
    snapshot(
        "sarif_reports_plugin_rules_by_their_category",
        &fs,
        console,
        result,
    );
}

/// A rule of a language that only a nested configuration loads selects that
/// rule in the files of the nested configuration.
#[test]
fn only_selects_a_rule_of_a_nested_configuration() {
    let mut fs = setup_with_config(
        "only_selects_a_rule_of_a_nested_configuration",
        "{}",
        &[],
        &[("pkg/a.clinested", "abc\n"), ("b.json", "{}\n")],
    );
    let config = fs.create_file(
        "pkg/biome.json",
        r#"{ "root": false, "plugins": ["./plugin.wasm"] }"#,
    );
    std::fs::write(
        config.with_file_name("plugin.wasm"),
        lint_guest("clinested"),
    )
    .unwrap();
    let mut console = BufferConsole::default();
    let result = run(
        &fs,
        &mut console,
        &[
            "lint",
            "--only=clinested/style/noThing",
            "pkg/a.clinested",
            "b.json",
        ],
    );

    assert!(result.is_ok(), "run_cli returned {result:?}");
    snapshot(
        "only_selects_a_rule_of_a_nested_configuration",
        &fs,
        console,
        result,
    );
}

/// A rule of a language that only a nested configuration loads is unknown
/// when the paths don't reach the nested configuration, which then applies
/// to no file.
#[test]
fn only_rejects_a_rule_of_a_nested_configuration_outside_the_paths() {
    let mut fs = setup_with_config(
        "only_rejects_a_rule_of_a_nested_configuration_outside_the_paths",
        "{}",
        &[],
        &[("pkg/a.clioutside", "abc\n"), ("b.json", "{}\n")],
    );
    let config = fs.create_file(
        "pkg/biome.json",
        r#"{ "root": false, "plugins": ["./plugin.wasm"] }"#,
    );
    std::fs::write(
        config.with_file_name("plugin.wasm"),
        lint_guest("clioutside"),
    )
    .unwrap();
    let mut console = BufferConsole::default();
    let result = run(
        &fs,
        &mut console,
        &["lint", "--only=clioutside/style/noThing", "b.json"],
    );

    assert!(result.is_err(), "run_cli returned {result:?}");
    snapshot(
        "only_rejects_a_rule_of_a_nested_configuration_outside_the_paths",
        &fs,
        console,
        result,
    );
}

/// Sets up a project whose nested configuration in `pkg` loads the lint
/// guest of `language`, with the root configuration `config`.
fn setup_nested(name: &str, config: &str, language: &str) -> TemporaryFs {
    let file = format!("pkg/a.{language}");
    let mut fs = setup_with_config(
        name,
        config,
        &[],
        &[(file.as_str(), "abc\n"), ("b.json", "{}\n")],
    );
    let nested = fs.create_file(
        "pkg/biome.json",
        r#"{ "root": false, "plugins": ["./plugin.wasm"] }"#,
    );
    std::fs::write(nested.with_file_name("plugin.wasm"), lint_guest(language)).unwrap();
    fs
}

/// A path that contains the folder of a nested configuration reaches it.
#[test]
fn only_selects_a_rule_of_a_nested_configuration_inside_a_path() {
    let fs = setup_nested(
        "only_selects_a_rule_of_a_nested_configuration_inside_a_path",
        "{}",
        "cliinside",
    );
    let mut console = BufferConsole::default();
    let result = run(
        &fs,
        &mut console,
        &["lint", "--only=cliinside/style/noThing", "."],
    );

    assert!(result.is_ok(), "run_cli returned {result:?}");
    snapshot(
        "only_selects_a_rule_of_a_nested_configuration_inside_a_path",
        &fs,
        console,
        result,
    );
}

#[test]
fn format_write_checks_new_syntax_errors_in_clean_javascript() {
    let fs = setup_with_config(
        "format_write_checks_new_syntax_errors_in_clean_javascript",
        r#"{ "plugins": ["./additive.wasm"] }"#,
        &[(
            "additive.wasm",
            suffix_guest("clijsbreak", &["js"], true, "const =\n"),
        )],
        &[("a.js", "const x = 1;\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "--write", "a.js"]);
    assert!(read(&fs, "a.js").contains("const ="));
    assert!(result.is_err(), "run_cli returned {result:?}");
    snapshot(
        "format_write_checks_new_syntax_errors_in_clean_javascript",
        &fs,
        console,
        result,
    );
}

#[test]
fn format_write_checks_new_syntax_errors_in_component_scripts() {
    let fs = setup_with_config(
        "format_write_checks_new_syntax_errors_in_component_scripts",
        r#"{ "plugins": ["./component.wasm"] }"#,
        &[(
            "component.wasm",
            suffix_guest("clivuebreak", &["vue"], false, "<script>const =</script>\n"),
        )],
        &[("a.vue", "<template>Hello</template>\n")],
    );
    let mut console = BufferConsole::default();
    let result = run(&fs, &mut console, &["format", "--write", "a.vue"]);
    assert!(read(&fs, "a.vue").contains("const ="));
    assert!(result.is_err(), "run_cli returned {result:?}");
    snapshot(
        "format_write_checks_new_syntax_errors_in_component_scripts",
        &fs,
        console,
        result,
    );
}
