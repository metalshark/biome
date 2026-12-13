use std::time::Duration;

use biome_plugin_types::{
    Analysis, ByteRange, Diagnostic, FixMode, LintInfo, LintRequest, RuleInfo, Severity, Span,
};

use super::*;
use crate::GlobalConfig;
use crate::testing::TestGuest as Guest;

fn test_limits() -> RuntimeLimits {
    RuntimeLimits {
        call_deadline: Duration::from_millis(300),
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
fn linear_memory_and_gc_share_the_instance_budget() {
    let mut limiter = HostState::new(&test_limits(), 100).limiter;
    assert!(limiter.memory_growing(0, 75, None).unwrap());
    assert!(!limiter.memory_growing(0, 26, None).unwrap());
    assert!(limiter.memory_growing(0, 25, None).unwrap());
    limiter
        .memory_grow_failed(wasmtime::Error::msg("allocation failed"))
        .unwrap();
    assert!(limiter.memory_growing(75, 100, None).unwrap());
    assert!(!limiter.memory_growing(0, 1, None).unwrap());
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
fn loads_a_module_larger_than_its_memory_limit() {
    let runtime = LanguageRuntime::new(test_limits()).unwrap();
    let mut bytes = Guest::plain().bytes();
    // A 16 MiB custom section with an empty name occupies no guest memory.
    bytes.extend_from_slice(&[0, 0x80, 0x80, 0x80, 0x08]);
    bytes.resize(bytes.len() + 16 * 1024 * 1024, 0);
    runtime.load(&bytes).unwrap();
}

#[test]
fn reports_no_change_when_embedded_formatting_is_unavailable() {
    let runtime = LanguageRuntime::new(test_limits()).unwrap();
    let mut store = Store::new(&runtime.inner.engine, HostState::new(&test_limits(), 0));
    let format = runtime
        .inner
        .linker
        .get(&mut store, "dprint", "host_format")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(i32, i32, i32, i32, i32, i32, i32, i32), i32>(&store)
        .unwrap();
    assert_eq!(
        format.call(&mut store, (0, 0, 0, 0, 0, 0, 0, 0)).unwrap(),
        0
    );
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
fn guest_with_a_suffix_appends_it_once() {
    let mut guest = Guest::plain();
    guest.set_suffix(b"[a]");
    let configured = configure(&guest);
    assert_eq!(
        configured.format("a.test", "abc").unwrap(),
        FormatOutcome::Changed("abc[a]".to_string())
    );
    assert_eq!(
        configured.format("a.test", "abc[a]").unwrap(),
        FormatOutcome::Unchanged
    );
    assert_eq!(
        configured.format("a.test", "[a]").unwrap(),
        FormatOutcome::Unchanged
    );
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

/// An override configuration reaches the plugin for one call only.
#[test]
fn format_sends_the_override_configuration_for_one_call() {
    let configured = configure(&Guest::plain());
    let echo = |overrides: &serde_json::Map<String, serde_json::Value>| match configured
        .format_with_overrides("a.test", "?", None, overrides)
        .unwrap()
    {
        FormatOutcome::Changed(text) => text,
        FormatOutcome::Unchanged => panic!("the guest echoes its input"),
    };
    let overrides = serde_json::json!({ "lineWidth": 100 });
    let echoed = echo(overrides.as_object().unwrap());
    assert_eq!(echoed.lines().nth(1), Some(r#"{"lineWidth":100}"#));
    let echoed = echo(&serde_json::Map::new());
    assert_eq!(echoed.lines().nth(1), Some(""));
}

#[test]
fn range_formatting_checks_utf8_boundaries_before_calling_the_guest() {
    let mut guest = Guest::plain();
    guest.set_range_formatting();
    guest.add(
        "info",
        br#"{"name":"test","version":"1","configKey":"test","supportsRangeFormatting":true}"#,
    );
    let configured = configure(&guest);
    for (start, end) in [(2, 0), (0, 4), (1, 2), (0, 1)] {
        assert!(matches!(
            configured.format_range("a.test", "éx", start, end),
            Err(CallError::InvalidRange { .. })
        ));
    }
    for (start, end) in [(0, 2), (2, 2), (2, 3)] {
        assert!(matches!(
            configured.format_range("a.test", "éx", start, end),
            Err(CallError::Failure(_))
        ));
    }
}

#[test]
fn formats_and_reports_unchanged() {
    let configured = configure(&Guest::plain());
    assert_eq!(
        configured.format("a.test", "abc").unwrap(),
        FormatOutcome::Changed("abc\n".to_string())
    );
    assert_eq!(
        configured.format("a.test", "abc\n").unwrap(),
        FormatOutcome::Unchanged
    );
}

#[test]
fn format_failure_keeps_the_instance() {
    let configured = configure(&Guest::plain());
    assert_eq!(
        configured.format("a.test", "error"),
        Err(CallError::Failure("bad input".to_string()))
    );
    assert_eq!(configured.plugin().inner.pool.lock().len(), 1);
}

#[test]
fn trap_is_reported_and_instance_dropped() {
    let configured = configure(&Guest::plain());
    let result = configured.format("a.test", "trap");
    assert!(matches!(result, Err(CallError::Trap(_))), "{result:?}");
    assert!(configured.format("a.test", "ok").is_ok());
}

#[test]
fn deadline_interrupts_an_endless_loop() {
    let configured = configure(&Guest::plain());
    assert_eq!(
        configured.format("a.test", "loop"),
        Err(CallError::Deadline)
    );
    assert!(configured.format("a.test", "ok").is_ok());
}

#[test]
fn memory_limit_is_reported() {
    let configured = configure(&Guest::plain());
    assert_eq!(
        configured.format("a.test", "memory"),
        Err(CallError::MemoryLimit)
    );
}

#[test]
fn stack_overflow_is_reported() {
    let configured = configure(&Guest::plain());
    assert_eq!(
        configured.format("a.test", "stack"),
        Err(CallError::StackOverflow)
    );
}

#[test]
fn trap_after_earlier_calls_is_retried_on_a_fresh_instance() {
    let configured = configure(&Guest::plain());
    assert!(configured.format("a.test", "poison").is_ok());
    assert_eq!(
        configured.format("a.test", "abc").unwrap(),
        FormatOutcome::Changed("abc\n".to_string())
    );
}

#[test]
fn input_over_the_limit_is_rejected_before_the_call() {
    let limits = RuntimeLimits {
        max_input_bytes: 4,
        ..test_limits()
    };
    let configured = configure_with(limits, &Guest::plain());
    assert_eq!(
        configured.format("a.test", "too long"),
        Err(CallError::InputTooLarge { size: 8, max: 4 })
    );
}

#[test]
fn plain_plugin_has_no_lint() {
    let configured = configure(&Guest::plain());
    assert_eq!(
        configured.lint("a.test", "abc", &LintRequest::new(1)),
        Err(CallError::Unsupported("lint"))
    );
    assert_eq!(
        configured.debug(DebugKind::Tree, "a.test", "abc"),
        Err(CallError::Unsupported("debug_tree"))
    );
}

#[test]
fn plain_plugin_reports_parse_errors_as_failures() {
    let configured = configure(&Guest::plain());
    assert_eq!(
        configured.syntax_diagnostics("a.test", "error"),
        Err(CallError::Failure("bad input".to_string()))
    );
    assert_eq!(
        configured.syntax_diagnostics("a.test", "abc").unwrap(),
        Analysis::new()
    );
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
fn lint_returns_validated_diagnostics() {
    let configured = configure(&lint_guest());
    let outcome = configured
        .lint("a.test", "abc", &LintRequest::new(1))
        .unwrap();
    assert_eq!(outcome.analysis, sample_analysis());
    assert_eq!(
        configured.lint("a.test", "", &LintRequest::new(1)).unwrap(),
        LintOutcome::default()
    );
}

#[test]
fn lint_rejects_a_range_outside_the_text() {
    let analysis = Analysis::new().with_diagnostics(vec![
        Diagnostic::new(Severity::Error, vec![Span::plain("x")])
            .with_range(ByteRange::new(0, 50).unwrap()),
    ]);
    let configured = configure(&Guest::with_lint(&sample_lint_info(), &analysis));
    let result = configured.lint("a.test", "abc", &LintRequest::new(1));
    assert!(
        matches!(result, Err(CallError::InvalidOutput(_))),
        "{result:?}"
    );
}

#[test]
fn lint_drops_diagnostics_past_the_limit() {
    let diagnostic = Diagnostic::new(Severity::Error, vec![Span::plain("x")]);
    let analysis = Analysis::new().with_diagnostics(vec![diagnostic; 5]);
    let limits = RuntimeLimits {
        max_diagnostics: 2,
        ..test_limits()
    };
    let configured = configure_with(limits, &Guest::with_lint(&sample_lint_info(), &analysis));
    let outcome = configured
        .lint("a.test", "abc", &LintRequest::new(1))
        .unwrap();
    assert_eq!(outcome.analysis.diagnostics.len(), 2);
    assert_eq!(outcome.dropped, 3);
    let request = LintRequest::new(1).with_max_diagnostics(1);
    let outcome = configured.lint("a.test", "abc", &request).unwrap();
    assert_eq!(outcome.analysis.diagnostics.len(), 1);
    assert_eq!(outcome.dropped, 4);
    let fixed = configured.fix_all("a.test", "abc", &request).unwrap();
    assert_eq!(fixed.analysis.diagnostics.len(), 1);
}

#[test]
fn fix_all_returns_the_fixed_text() {
    let configured = configure(&lint_guest());
    let request = LintRequest::new(1).with_fix_mode(FixMode::Safe);
    let outcome = configured.fix_all("a.test", "abc", &request).unwrap();
    assert_eq!(outcome.text.as_deref(), Some("fixed\n"));
    assert_eq!(outcome.analysis, sample_analysis());
}

#[test]
fn debug_tree_returns_text() {
    let configured = configure(&lint_guest());
    assert_eq!(
        configured.debug(DebugKind::Tree, "a.test", "abc").unwrap(),
        "Root@0..1"
    );
    assert_eq!(
        configured.debug(DebugKind::FormatterIr, "a.test", "abc"),
        Err(CallError::Unsupported("debug_formatter_ir"))
    );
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
fn calls_from_several_threads_share_the_pool() {
    let configured = configure(&Guest::plain());
    std::thread::scope(|scope| {
        for index in 0..8 {
            let configured = &configured;
            scope.spawn(move || {
                let text = format!("item {index}");
                assert_eq!(
                    configured.format("a.test", &text).unwrap(),
                    FormatOutcome::Changed(format!("{text}\n"))
                );
            });
        }
    });
}

#[test]
fn releases_the_active_configuration_before_switching() {
    let runtime = LanguageRuntime::new(test_limits()).unwrap();
    let wat = Guest::plain()
        .wat()
        .replace(
            "(global.set $config_len",
            "(if (global.get $config_len) (then unreachable)) (global.set $config_len",
        )
        .replace(
            r#"(export "release_config") (param i32))"#,
            r#"(export "release_config") (param i32) (global.set $config_len (i32.const 0)))"#,
        );
    let plugin = runtime.load(&wat::parse_str(wat).unwrap()).unwrap();
    let first = plugin.configure(PluginConfig::default()).unwrap();
    let second = plugin.configure(PluginConfig::default()).unwrap();
    first.format("a.test", "abc").unwrap();
    drop(first);
    second.format("a.test", "abc").unwrap();
    let pool = plugin.inner.pool.lock();
    assert_eq!(pool.len(), 1);
    assert_eq!(pool[0].calls, 5);
}

#[test]
fn a_trap_carries_what_the_plugin_wrote_to_stderr() {
    let configured = configure(&Guest::plain());
    let error = configured.format("a.test", "wrote this").unwrap_err();
    assert!(
        matches!(&error, CallError::Trap(message) if message.contains("wrote this")),
        "{error:?}"
    );
}

#[test]
fn fd_write_is_bounded() {
    let configured = configure(&Guest::plain());
    // Both fail fast instead of looping or allocating 4 GiB.
    assert!(configured.format("a.test", "x").is_err());
    assert!(configured.format("a.test", "y").is_err());
    assert_eq!(
        configured.format("a.test", "abc").unwrap(),
        FormatOutcome::Changed("abc\n".to_string())
    );
}

#[test]
fn the_memory_limit_covers_what_the_module_needs_to_start() {
    // 200 pages are 12.5 MiB: more than the 8 MiB base, less than the 16 MiB
    // cap.
    let mut guest = Guest::plain();
    guest.set_initial_pages(200);
    let configured = configure(&guest);
    assert_eq!(
        configured.format("a.test", "abc").unwrap(),
        FormatOutcome::Changed("abc\n".to_string())
    );
    assert_eq!(configured.plugin().inner.pool.lock().len(), 1);
}

#[test]
fn a_module_that_needs_more_than_the_cap_to_start_is_refused() {
    let mut guest = Guest::plain();
    guest.set_initial_pages(300);
    let runtime = LanguageRuntime::new(test_limits()).unwrap();
    let error = runtime.load(&guest.bytes()).unwrap_err();
    assert!(error.to_string().contains("to start"), "{error}");
}

#[test]
fn requests_carry_the_host_diagnostic_limit() {
    let limits = RuntimeLimits {
        max_diagnostics: 50,
        ..test_limits()
    };
    let configured = configure_with(limits, &lint_guest());
    let sent = |request: &LintRequest| {
        let json = configured.request_json(request, "").unwrap().0;
        serde_json::from_slice::<LintRequest>(&json)
            .unwrap()
            .max_diagnostics
    };
    assert_eq!(sent(&LintRequest::default()), Some(50));
    assert_eq!(
        sent(&LintRequest::default().with_max_diagnostics(10)),
        Some(10)
    );
    assert_eq!(
        sent(&LintRequest::default().with_max_diagnostics(90)),
        Some(50)
    );
}

#[test]
fn requests_carry_the_shared_lint_version() {
    let configured = configure(&lint_guest());
    let sent = |request: &LintRequest| {
        let json = configured.request_json(request, "").unwrap().0;
        serde_json::from_slice::<LintRequest>(&json)
            .unwrap()
            .version
    };
    assert_eq!(sent(&LintRequest::default()), Some(1));
    assert_eq!(sent(&LintRequest::new(7)), Some(1));
}

#[test]
fn format_and_analysis_get_their_own_memory_per_input_byte() {
    let info = sample_lint_info()
        .with_memory_per_input_byte(10)
        .with_format_memory_per_input_byte(20);
    let configured = configure(&Guest::with_lint(&info, &sample_analysis()));
    let floor = configured.plugin().inner.memory_floor();
    assert_eq!(configured.memory_for(Work::Analysis, 1000), floor + 10_000);
    assert_eq!(configured.memory_for(Work::Format, 1000), floor + 20_000);

    let info = sample_lint_info().with_memory_per_input_byte(10);
    let configured = configure(&Guest::with_lint(&info, &sample_analysis()));
    assert_eq!(configured.memory_for(Work::Format, 1000), floor + 10_000);
}

#[test]
fn format_uses_the_format_memory_per_input_byte() {
    // `m` grows memory by 125 MiB: 1000 bytes of input need about 131 KiB
    // per byte for that to fit.
    let text = format!("m{}\n", " ".repeat(998));
    let runtime = LanguageRuntime::new(RuntimeLimits {
        memory_max: 256 * 1024 * 1024,
        ..test_limits()
    })
    .unwrap();
    let format_with = |analysis: u32, format: u32| {
        let info = sample_lint_info()
            .with_memory_per_input_byte(analysis)
            .with_format_memory_per_input_byte(format);
        let guest = Guest::with_lint(&info, &sample_analysis());
        let configured = runtime
            .load(&guest.bytes())
            .unwrap()
            .configure(PluginConfig::default())
            .unwrap();
        configured.format("a.test", &text)
    };
    assert_eq!(format_with(1, 200_000), Ok(FormatOutcome::Unchanged));
    assert_eq!(format_with(200_000, 1), Err(CallError::MemoryLimit));
}

#[test]
fn start_runs_with_the_load_deadline() {
    let runtime = LanguageRuntime::new(RuntimeLimits {
        load_deadline: Duration::from_millis(50),
        ..test_limits()
    })
    .unwrap();
    let wat = Guest::plain().wat().replacen(
        "(memory ",
        "(func $start (loop br 0)) (start $start) (memory ",
        1,
    );
    let err = runtime.load(&wat::parse_str(wat).unwrap()).unwrap_err();
    assert!(err.to_string().contains("time limit"), "{err}");
}

#[test]
fn wasi_start_has_no_environment_or_preopened_directories() {
    let runtime = LanguageRuntime::new(test_limits()).unwrap();
    let wat = Guest::plain().wat().replacen("(memory ", r#"
      (import "wasi_snapshot_preview1" "environ_sizes_get" (func $sizes (param i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_prestat_get" (func $prestat (param i32 i32) (result i32)))
      (func $start
        (i64.store (i32.const 0) (i64.const -1))
        (if (call $sizes (i32.const 0) (i32.const 4)) (then unreachable))
        (if (i64.ne (i64.load (i32.const 0)) (i64.const 0)) (then unreachable))
        (if (i32.ne (call $prestat (i32.const 3) (i32.const 0)) (i32.const 8)) (then unreachable)))
      (start $start) (memory "#, 1);
    runtime.load(&wat::parse_str(wat).unwrap()).unwrap();
}

#[test]
fn only_large_wasi_modules_receive_the_larger_heap() {
    let runtime = LanguageRuntime::new(RuntimeLimits::default()).unwrap();
    for (pages, wasi, max_mib) in [(2047, true, 256), (2048, false, 256), (2048, true, 1536)] {
        let mut guest = Guest::plain();
        guest.set_initial_pages(pages);
        let mut wat = guest.wat();
        if wasi {
            wat = wat.replacen(
                "(module",
                r#"(module (import "wasi_snapshot_preview1" "sched_yield" (func (result i32)))"#,
                1,
            );
        }
        let plugin = runtime.load(&wat::parse_str(wat).unwrap()).unwrap();
        assert_eq!(plugin.inner.limits().memory_max, max_mib * 1024 * 1024);
    }
}

#[test]
fn switching_configurations_restores_the_previous_options() {
    let runtime = LanguageRuntime::new(test_limits()).unwrap();
    let plugin = runtime.load(&Guest::plain().bytes()).unwrap();
    let first = plugin.configure(PluginConfig::default()).unwrap();
    let mut config = PluginConfig::default();
    config.global.line_width = Some(100);
    let second = plugin.configure(config).unwrap();

    for (configured, width) in [(&first, None), (&second, Some(100)), (&first, None)] {
        let FormatOutcome::Changed(echo) = configured.format("a.test", "?").unwrap() else {
            panic!("the guest echoes its configuration");
        };
        let sent: PluginConfig = serde_json::from_str(echo.lines().nth(2).unwrap()).unwrap();
        assert_eq!(sent.global.line_width, width);
    }
}

#[test]
fn analysis_checks_every_requested_range_before_dispatch() {
    let configured = configure(&lint_guest());
    for (start, end) in [(1, 2), (0, 3)] {
        let request = LintRequest::new(1).with_ranges(vec![
            ByteRange::new(0, 0).unwrap(),
            ByteRange::new(start, end).unwrap(),
        ]);
        for result in [
            configured.lint("a.test", "é", &request).map(|_| ()),
            configured.fix_all("a.test", "é", &request).map(|_| ()),
        ] {
            assert!(matches!(result, Err(CallError::InvalidRange { .. })));
        }
    }
}
