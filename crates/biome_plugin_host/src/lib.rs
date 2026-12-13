//! Loads and configures dprint modules in a bounded WebAssembly runtime.

#![deny(clippy::use_self)]
#![forbid(unsafe_code)]

mod abi;
mod error;
mod info;
mod limits;
pub mod syntax;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(test)]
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
pub use engine::{ConfiguredPlugin, LanguageRuntime, LoadedPlugin};
