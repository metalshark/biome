//! Inspect plugin modules and validate the data exchanged with a guest.

#![deny(clippy::use_self)]
#![forbid(unsafe_code)]

mod abi;
mod error;
mod info;
pub mod syntax;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(test)]
mod validate;

pub use abi::{Capabilities, ModuleShape, SUPPORTED_LINT_VERSION, SUPPORTED_SCHEMA};
pub use error::{CallError, LoadError};
pub use info::{
    ConfigDiagnostic, FileMatching, GlobalConfig, NewLineKind, PluginConfig, PluginInfo,
};
