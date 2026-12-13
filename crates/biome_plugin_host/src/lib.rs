//! Loads and runs WebAssembly language plugins.
//!
//! A language plugin is a WebAssembly core module for `wasm32-unknown-unknown`
//! that implements dprint's plugin protocol, schema version 4, so the same
//! file formats code in dprint and in Biome. A plugin that also exports
//! `biome_plugin_version_1` implements the lint extension, whose JSON
//! documents are defined in `biome_plugin_types`: lint rules, assist actions,
//! fixes and structured syntax diagnostics.
//!
//! The crate has two layers:
//!
//! - Always compiled: [`ModuleShape::inspect`] checks the exports and imports
//!   of a module before any code runs, and [`syntax`] provides the one-token
//!   tree that stands in for a plugin document inside Biome's workspace.
//! - The `engine` feature compiles the runtime ([`LanguageRuntime`]), which
//!   instantiates modules in a sandbox with memory, stack and time limits, and
//!   implements the host side of the protocol.
//!
//! Nothing here is specific to a language: every language detail comes from
//! the plugin through `get_plugin_info`, `get_config_file_matching` and
//! `get_lint_info`.

#![deny(clippy::use_self)]
#![forbid(unsafe_code)]

mod abi;
mod error;
mod info;
mod limits;
pub mod syntax;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(any(feature = "engine", test))]
mod validate;

#[cfg(feature = "engine")]
mod engine;

pub use abi::{Capabilities, ModuleShape, SUPPORTED_LINT_VERSION, SUPPORTED_SCHEMA};
pub use error::{CallError, LoadError};
pub use info::{
    ConfigDiagnostic, FileMatching, GlobalConfig, NewLineKind, PluginConfig, PluginInfo,
};
pub use limits::RuntimeLimits;

#[cfg(feature = "engine")]
pub use engine::{
    ConfiguredPlugin, DebugKind, FixAllOutcome, FormatOutcome, LanguageRuntime, LintOutcome,
    LoadedPlugin,
};
