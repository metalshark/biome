//! Inspect WebAssembly plugin interfaces without executing guest code.

#![deny(clippy::use_self)]
#![forbid(unsafe_code)]

mod abi;
mod error;

pub use abi::{Capabilities, ModuleShape, SUPPORTED_LINT_VERSION, SUPPORTED_SCHEMA};
pub use error::{CallError, LoadError};
