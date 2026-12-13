use crate::TestArgs as Args;
use crate::run_cli;
use crate::run_cli_with_dyn_fs;
use crate::snap_test::{SnapshotPayload, assert_cli_snapshot};
use biome_console::BufferConsole;
use biome_fs::{MemoryFileSystem, TemporaryFs};
use biome_plugin_host::testing::TestGuest;
use biome_plugin_types::{Analysis, ConfigIssue, LanguageInfo, LintInfo, Severity};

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
