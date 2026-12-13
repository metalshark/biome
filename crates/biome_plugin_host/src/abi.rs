//! The names that dprint's plugin protocol (schema 4) and the Biome lint
//! extension give to exports and imports, and the check of a module against
//! them before any of its code runs.

use wasmparser::{Parser, Payload, TypeRef};

use crate::LoadError;

/// The dprint plugin schema that the host implements.
pub const SUPPORTED_SCHEMA: u32 = 4;

/// The newest lint extension version that the host implements.
pub const SUPPORTED_LINT_VERSION: u32 = 1;

const SCHEMA_MARKER_PREFIX: &str = "dprint_plugin_version_";
const LINT_MARKER_PREFIX: &str = "biome_plugin_version_";

/// Exports that every schema 4 plugin has.
const REQUIRED_EXPORTS: &[&str] = &[
    "memory",
    "get_shared_bytes_ptr",
    "clear_shared_bytes",
    "register_config",
    "get_config_diagnostics",
    "get_config_file_matching",
    "get_resolved_config",
    "get_license_text",
    "get_plugin_info",
    "set_file_path",
    "set_override_config",
    "format",
    "get_formatted_text",
    "get_error_text",
];

/// Functions of the `dprint` import module that dprint's host defines.
const DPRINT_IMPORTS: &[&str] = &[
    "host_has_cancelled",
    "host_write_buffer",
    "host_format",
    "host_get_formatted_text",
    "host_get_error_text",
];

/// Optional features of a plugin, derived from its exports.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Capabilities {
    /// `format_range` is exported. Range formatting also needs
    /// `supportsRangeFormatting` in the plugin information.
    pub format_range: bool,
    /// The lint extension's `lint` and `get_lint_diagnostics` are exported.
    pub lint: bool,
    /// `fix_all` and `get_fixed_text` are exported.
    pub fix_all: bool,
    /// `get_syntax_diagnostics` is exported.
    pub syntax_diagnostics: bool,
    /// `get_config_issues` is exported.
    pub config_issues: bool,
    /// `debug_tree` and `get_debug_text` are exported.
    pub debug_tree: bool,
    /// `debug_formatter_ir` and `get_debug_text` are exported.
    pub debug_formatter_ir: bool,
}

/// What a module exports and imports, checked against the protocol.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleShape {
    /// The lint extension version that host and plugin share, or `None` when
    /// the plugin exports no lint extension marker the host supports.
    pub lint_version: Option<u32>,
    /// Lint extension versions that the plugin exports but the host does not
    /// support.
    pub unsupported_lint_versions: Vec<u32>,
    pub capabilities: Capabilities,
    /// The module exports `_initialize`, which runs once after instantiation.
    pub has_initialize: bool,
    /// The memory the module declares it needs to start, in bytes. A Rust
    /// module's stack is part of it.
    pub min_memory_bytes: u64,
}

impl ModuleShape {
    /// Checks a module without compiling or running it.
    pub fn inspect(bytes: &[u8], max_size: usize) -> Result<Self, LoadError> {
        if bytes.len() > max_size {
            return Err(LoadError::TooLarge {
                size: bytes.len(),
                max: max_size,
            });
        }

        let malformed =
            |error: wasmparser::BinaryReaderError| LoadError::Malformed(error.to_string());
        let mut exports = Vec::new();
        let mut memories = 0_usize;
        let mut min_memory_bytes = 0_u64;

        for payload in Parser::new(0).parse_all(bytes) {
            match payload.map_err(malformed)? {
                Payload::ImportSection(reader) => {
                    for import in reader.into_imports() {
                        let import = import.map_err(malformed)?;
                        if let TypeRef::Memory(memory) = import.ty {
                            memories += 1;
                            min_memory_bytes = memory_bytes(&memory);
                        }
                        check_import(import.module, import.name, &import.ty)?;
                    }
                }
                Payload::MemorySection(reader) => {
                    for memory in reader {
                        memories += 1;
                        min_memory_bytes = memory_bytes(&memory.map_err(malformed)?);
                    }
                }
                Payload::StartSection { .. } => return Err(LoadError::StartSection),
                Payload::ExportSection(reader) => {
                    for export in reader {
                        exports.push(export.map_err(malformed)?.name.to_string());
                    }
                }
                _ => {}
            }
        }

        if memories > 1 {
            return Err(LoadError::MultipleMemories);
        }

        let mut shape = Self::from_exports(&exports)?;
        shape.min_memory_bytes = min_memory_bytes;
        Ok(shape)
    }

    fn from_exports(exports: &[String]) -> Result<Self, LoadError> {
        let has = |name: &str| exports.iter().any(|export| export == name);

        // dprint reads the first schema marker in export order, so this does too.
        let schema_version = exports
            .iter()
            .find_map(|name| parse_marker(name, SCHEMA_MARKER_PREFIX))
            .ok_or(LoadError::NoSchemaMarker)??;
        if schema_version != SUPPORTED_SCHEMA {
            return Err(LoadError::UnsupportedSchema {
                version: schema_version,
            });
        }

        for name in REQUIRED_EXPORTS {
            if !has(name) {
                return Err(LoadError::MissingExport { name });
            }
        }

        let has_initialize = has("_initialize");
        if has("_start") && !has_initialize {
            return Err(LoadError::CommandModule);
        }

        let mut lint_versions = exports
            .iter()
            .filter_map(|name| parse_marker(name, LINT_MARKER_PREFIX))
            .collect::<Result<Vec<_>, _>>()?;
        lint_versions.sort_unstable();
        lint_versions.dedup();
        let lint_version = lint_versions
            .iter()
            .rev()
            .find(|version| **version <= SUPPORTED_LINT_VERSION)
            .copied();
        let unsupported_lint_versions = lint_versions
            .iter()
            .filter(|version| **version > SUPPORTED_LINT_VERSION)
            .copied()
            .collect();

        let supports = |action: &'static str, required: &[&'static str]| {
            if !has(action) {
                return Ok(false);
            }
            for &missing in required {
                if !has(missing) {
                    return Err(LoadError::CapabilityClash { action, missing });
                }
            }
            Ok(true)
        };

        // Extension exports without a marker are ignored, so a plain dprint
        // plugin that happens to export a function named `lint` is unaffected.
        let capabilities = if lint_version.is_some() {
            Capabilities {
                format_range: has("format_range"),
                lint: supports(
                    "lint",
                    &["get_lint_diagnostics", "set_lint_request", "get_lint_info"],
                )?,
                fix_all: supports(
                    "fix_all",
                    &["get_fixed_text", "set_lint_request", "get_lint_diagnostics"],
                )?,

                syntax_diagnostics: has("get_syntax_diagnostics"),
                config_issues: has("get_config_issues"),
                debug_tree: supports("debug_tree", &["get_debug_text", "set_lint_request"])?,
                debug_formatter_ir: supports(
                    "debug_formatter_ir",
                    &["get_debug_text", "set_lint_request"],
                )?,
            }
        } else {
            Capabilities {
                format_range: has("format_range"),
                ..Capabilities::default()
            }
        };

        Ok(Self {
            lint_version,
            unsupported_lint_versions,
            capabilities,
            has_initialize,
            min_memory_bytes: 0,
        })
    }
}

/// The initial size of a memory in bytes.
fn memory_bytes(memory: &wasmparser::MemoryType) -> u64 {
    let page_size = 1_u64 << memory.page_size_log2.unwrap_or(16);
    memory.initial.saturating_mul(page_size)
}

/// Parses the version of the marker export `name`, or returns `None` when
/// `name` does not start with `prefix`. The version is a positive decimal
/// number without a sign.
fn parse_marker(name: &str, prefix: &str) -> Option<Result<u32, LoadError>> {
    let number = name.strip_prefix(prefix)?;
    let version = Some(number)
        .filter(|number| number.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|number| number.parse::<u32>().ok())
        .filter(|version| *version > 0);
    Some(version.ok_or_else(|| LoadError::InvalidMarker {
        name: name.to_string(),
    }))
}

/// Accepts only function imports: the `dprint` host functions and
/// `env.fd_write`.
fn check_import(module: &str, name: &str, ty: &TypeRef) -> Result<(), LoadError> {
    let allowed = matches!(ty, TypeRef::Func(_))
        && match module {
            "dprint" => DPRINT_IMPORTS.contains(&name),
            "env" => name == "fd_write",
            _ => false,
        };
    if allowed {
        Ok(())
    } else {
        Err(LoadError::UnsupportedImport {
            module: module.to_string(),
            name: name.to_string(),
        })
    }
}

#[cfg(test)]
#[path = "abi.tests.rs"]
mod tests;
