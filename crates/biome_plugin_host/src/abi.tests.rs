use super::*;

const MAX: usize = 1024 * 1024;

/// Returns a module that exports every required name, plus `extra`, which is
/// spliced into the module body.
fn module(extra: &str) -> Vec<u8> {
    module_with_marker("dprint_plugin_version_4", extra)
}

fn module_with_marker(marker: &str, extra: &str) -> Vec<u8> {
    let mut wat = String::from("(module\n");
    wat.push_str(extra);
    wat.push_str("\n(memory (export \"memory\") 1)\n");
    wat.push_str(&format!("(func (export \"{marker}\"))\n"));
    for name in REQUIRED_EXPORTS.iter().filter(|name| **name != "memory") {
        wat.push_str(&format!("(func (export \"{name}\"))\n"));
    }
    wat.push(')');
    wat::parse_str(wat).unwrap()
}

fn inspect(bytes: &[u8]) -> Result<ModuleShape, LoadError> {
    ModuleShape::inspect(bytes, MAX)
}

#[test]
fn plain_dprint_plugin() {
    let shape = inspect(&module("")).unwrap();
    assert_eq!(shape.lint_version, None);
    assert_eq!(shape.capabilities, Capabilities::default());
    assert!(!shape.has_initialize);
    assert_eq!(shape.min_memory_bytes, 65_536);
}

#[test]
fn rejects_a_module_over_the_size_limit() {
    let bytes = module("");
    assert_eq!(
        ModuleShape::inspect(&bytes, 8),
        Err(LoadError::TooLarge {
            size: bytes.len(),
            max: 8
        })
    );
}

#[test]
fn rejects_bytes_that_are_not_wasm() {
    assert!(matches!(inspect(b"not wasm"), Err(LoadError::Malformed(_))));
}

#[test]
fn rejects_a_module_without_a_schema_marker() {
    let bytes = wat::parse_str("(module (memory (export \"memory\") 1))").unwrap();
    assert_eq!(inspect(&bytes), Err(LoadError::NoSchemaMarker));
}

#[test]
fn rejects_other_schemas() {
    assert_eq!(
        inspect(&module_with_marker("dprint_plugin_version_3", "")),
        Err(LoadError::UnsupportedSchema { version: 3 })
    );
    assert_eq!(
        inspect(&module_with_marker("dprint_plugin_version_5", "")),
        Err(LoadError::UnsupportedSchema { version: 5 })
    );
}

#[test]
fn rejects_an_invalid_marker() {
    assert_eq!(
        inspect(&module_with_marker("dprint_plugin_version_x", "")),
        Err(LoadError::InvalidMarker {
            name: "dprint_plugin_version_x".to_string()
        })
    );
    for marker in ["0", "", "+1", "99999999999"] {
        assert!(
            matches!(
                inspect(&module(&format!(
                    "(func (export \"biome_plugin_version_{marker}\"))"
                ))),
                Err(LoadError::InvalidMarker { .. })
            ),
            "{marker}"
        );
    }
}

#[test]
fn rejects_a_missing_required_export() {
    let bytes = wat::parse_str(
        "(module (memory (export \"memory\") 1) (func (export \"dprint_plugin_version_4\")))",
    )
    .unwrap();
    assert_eq!(
        inspect(&bytes),
        Err(LoadError::MissingExport {
            name: "get_shared_bytes_ptr"
        })
    );
}

#[test]
fn rejects_a_start_function() {
    assert_eq!(
        inspect(&module("(func $start) (start $start)")),
        Err(LoadError::StartSection)
    );
}

#[test]
fn rejects_a_command_module() {
    assert_eq!(
        inspect(&module("(func (export \"_start\"))")),
        Err(LoadError::CommandModule)
    );
    let shape = inspect(&module(
        "(func (export \"_start\")) (func (export \"_initialize\"))",
    ))
    .unwrap();
    assert!(shape.has_initialize);
}

#[test]
fn accepts_dprint_and_fd_write_imports() {
    assert!(
        inspect(&module(
            r#"(import "dprint" "host_format" (func (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
               (import "env" "fd_write" (func (param i32 i32 i32 i32) (result i32)))"#,
        ))
        .is_ok()
    );
}

#[test]
fn rejects_other_imports() {
    assert_eq!(
        inspect(&module(
            r#"(import "wasi_snapshot_preview1" "proc_exit" (func (param i32)))"#
        )),
        Err(LoadError::UnsupportedImport {
            module: "wasi_snapshot_preview1".to_string(),
            name: "proc_exit".to_string()
        })
    );
    assert!(matches!(
        inspect(&module(r#"(import "dprint" "host_format" (global i32))"#)),
        Err(LoadError::UnsupportedImport { .. })
    ));
    for import in [r#""dprint" "host_unknown""#, r#""env" "fd_read""#] {
        assert!(
            matches!(
                inspect(&module(&format!("(import {import} (func))"))),
                Err(LoadError::UnsupportedImport { .. })
            ),
            "{import}"
        );
    }
}

#[test]
fn lint_extension_capabilities() {
    let shape = inspect(&module(
        r#"(func (export "biome_plugin_version_1"))
           (func (export "get_lint_info"))
           (func (export "set_lint_request"))
           (func (export "lint"))
           (func (export "get_lint_diagnostics"))
           (func (export "fix_all"))
           (func (export "get_fixed_text"))
           (func (export "get_syntax_diagnostics"))
           (func (export "debug_tree"))
           (func (export "get_debug_text"))"#,
    ))
    .unwrap();
    assert_eq!(shape.lint_version, Some(1));
    assert!(shape.capabilities.lint);
    assert!(shape.capabilities.fix_all);
    assert!(shape.capabilities.syntax_diagnostics);
    assert!(shape.capabilities.debug_tree);
    assert!(!shape.capabilities.debug_formatter_ir);
    assert!(!shape.capabilities.config_issues);
}

#[test]
fn extension_exports_without_a_marker_are_ignored() {
    let shape = inspect(&module(
        "(func (export \"lint\")) (func (export \"fix_all\"))",
    ))
    .unwrap();
    assert_eq!(shape.capabilities, Capabilities::default());
}

#[test]
fn newer_lint_versions_are_listed_but_not_used() {
    let shape = inspect(&module(
        r#"(func (export "biome_plugin_version_1"))
           (func (export "biome_plugin_version_7"))"#,
    ))
    .unwrap();
    assert_eq!(shape.lint_version, Some(1));
    assert_eq!(shape.unsupported_lint_versions, [7]);

    let shape = inspect(&module("(func (export \"biome_plugin_version_2\"))")).unwrap();
    assert_eq!(shape.lint_version, None);
    assert_eq!(shape.unsupported_lint_versions, [2]);
}

#[test]
fn an_action_without_its_getter_is_rejected() {
    assert_eq!(
        inspect(&module(
            r#"(func (export "biome_plugin_version_1")) (func (export "fix_all"))"#
        )),
        Err(LoadError::CapabilityClash {
            action: "fix_all",
            missing: "get_fixed_text"
        })
    );
    assert_eq!(
        inspect(&module(
            r#"(func (export "biome_plugin_version_1"))
               (func (export "lint"))
               (func (export "get_lint_diagnostics"))
               (func (export "get_lint_info"))"#
        )),
        Err(LoadError::CapabilityClash {
            action: "lint",
            missing: "set_lint_request"
        })
    );
    assert_eq!(
        inspect(&module(
            r#"(func (export "biome_plugin_version_1"))
               (func (export "lint"))
               (func (export "get_lint_diagnostics"))"#
        )),
        Err(LoadError::CapabilityClash {
            action: "lint",
            missing: "set_lint_request"
        })
    );
    assert_eq!(
        inspect(&module(
            r#"(func (export "biome_plugin_version_1"))
               (func (export "lint"))
               (func (export "get_lint_diagnostics"))
               (func (export "set_lint_request"))"#
        )),
        Err(LoadError::CapabilityClash {
            action: "lint",
            missing: "get_lint_info"
        })
    );
}

#[test]
fn independent_operations_require_their_input_and_output_exports() {
    for (action, getter, extra, missing) in [
        ("debug_tree", "get_debug_text", "", "set_lint_request"),
        (
            "debug_formatter_ir",
            "get_debug_text",
            "",
            "set_lint_request",
        ),
        ("fix_all", "get_fixed_text", "", "set_lint_request"),
        (
            "fix_all",
            "get_fixed_text",
            r#"(func (export "set_lint_request"))"#,
            "get_lint_diagnostics",
        ),
    ] {
        let exports = format!(
            r#"(func (export "biome_plugin_version_1")) (func (export "{action}")) (func (export "{getter}")) {extra}"#
        );
        assert_eq!(
            inspect(&module(&exports)),
            Err(LoadError::CapabilityClash { action, missing })
        );
    }
}
