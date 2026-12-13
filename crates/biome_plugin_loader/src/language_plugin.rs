//! Reading language plugin modules.
//!
//! A language plugin is a WebAssembly module that adds a language to Biome.
//! This module only resolves its path, reads its bytes and checks them against
//! the configured checksum; compiling and running it is the service's job.

use std::fmt::Write;

use biome_console::markup;
use biome_diagnostics::{Error, IoError, Severity, category};
use biome_fs::{FileSystemDiagnostic, FsErrorKind, OpenOptions};
use biome_resolver::FsWithResolverProxy;
use camino::{Utf8Path, Utf8PathBuf};
use sha2::{Digest, Sha256};

use crate::PluginDiagnostic;

/// Returns whether `path` names a language plugin module.
pub fn is_language_plugin_path(path: &str) -> bool {
    Utf8Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("wasm"))
}

/// The bytes of a language plugin module.
#[derive(Debug)]
pub struct LanguagePluginFile {
    /// The resolved path of the module.
    pub path: Utf8PathBuf,
    /// The contents of the module.
    pub bytes: Vec<u8>,
    /// The SHA-256 of `bytes`, in lower-case hexadecimal.
    pub sha256: String,
}

/// Resolves `plugin_path` from `base_path`, reads the module and checks it
/// against `checksum`, a SHA-256 in hexadecimal of either case.
pub fn read_language_plugin(
    fs: &dyn FsWithResolverProxy,
    plugin_path: &str,
    base_path: &Utf8Path,
    checksum: Option<&str>,
) -> Result<LanguagePluginFile, PluginDiagnostic> {
    let expected = checksum.map(normalize_checksum).transpose()?;
    let path = crate::resolve_plugin_path(fs, base_path, plugin_path)?;
    match fs.path_kind(&path) {
        Ok(kind) if kind.is_file() => {}
        _ => return Err(PluginDiagnostic::plugin_file_not_found(&path)),
    }

    let mut bytes = Vec::new();
    fs.open_with_options(&path, OpenOptions::default().read(true))
        .and_then(|mut file| file.read_bytes(&mut bytes))
        .map_err(|error| {
            let source = FileSystemDiagnostic {
                severity: Severity::Error,
                path: path.to_string(),
                error_kind: FsErrorKind::CantReadFile,
                source: Some(Error::from(
                    IoError::from(error).with_category(category!("fs/io")),
                )),
            };
            PluginDiagnostic::cant_read_plugin_file(path.clone(), source)
        })?;

    let mut sha256 = String::with_capacity(64);
    for byte in Sha256::digest(&bytes) {
        write!(sha256, "{byte:02x}").unwrap();
    }
    if let Some(expected) = expected
        && !expected.eq_ignore_ascii_case(&sha256)
    {
        return Err(PluginDiagnostic::invalid_manifest(
            markup! {
                "The checksum of the language plugin "<Emphasis>{path.as_str()}</Emphasis>
                " doesn't match. Expected "{expected}", found "{sha256.as_str()}". Download the plugin again from the release you pinned, or update \"checksum\" if you changed the plugin on purpose."
            },
            None,
        ));
    }

    Ok(LanguagePluginFile {
        path,
        bytes,
        sha256,
    })
}

fn normalize_checksum(checksum: &str) -> Result<&str, PluginDiagnostic> {
    if checksum.len() == 64 && checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(checksum)
    } else {
        Err(PluginDiagnostic::invalid_manifest(
            markup! {
                "The checksum "<Emphasis>{checksum}</Emphasis>" is not a SHA-256: use 64 hexadecimal characters."
            },
            None,
        ))
    }
}

#[cfg(test)]
#[path = "language_plugin.tests.rs"]
mod tests;
