use biome_fs::MemoryFileSystem;

use super::*;

/// SHA-256 of the bytes `\0asm`.
const SHA: &str = "cd5d4935a48c0672cb06407bb443bc0087aff947c6b864bac886982c73b3027f";

fn fs() -> MemoryFileSystem {
    let fs = MemoryFileSystem::default();
    fs.insert("/project/plugin.wasm".into(), b"\0asm".to_vec());
    fs
}

#[test]
fn recognises_wasm_paths() {
    assert!(is_language_plugin_path("./a/plugin.wasm"));
    assert!(is_language_plugin_path("PLUGIN.WASM"));
    assert!(!is_language_plugin_path("plugin.grit"));
    assert!(!is_language_plugin_path("wasm"));
}

#[test]
fn reads_bytes_and_hashes_them() {
    let file =
        read_language_plugin(&fs(), "./plugin.wasm", Utf8Path::new("/project"), None).unwrap();
    assert_eq!(file.path, "/project/plugin.wasm");
    assert_eq!(file.bytes, b"\0asm");
    assert_eq!(file.sha256, SHA);
}

#[test]
fn accepts_a_matching_checksum_in_either_case() {
    let upper = SHA.to_ascii_uppercase();
    assert!(
        read_language_plugin(
            &fs(),
            "./plugin.wasm",
            Utf8Path::new("/project"),
            Some(&upper)
        )
        .is_ok()
    );
}

#[test]
fn rejects_a_mismatched_or_malformed_checksum() {
    let other = "0".repeat(64);
    assert!(
        read_language_plugin(
            &fs(),
            "./plugin.wasm",
            Utf8Path::new("/project"),
            Some(&other)
        )
        .is_err()
    );
    assert!(
        read_language_plugin(
            &fs(),
            "./plugin.wasm",
            Utf8Path::new("/project"),
            Some("abc")
        )
        .is_err()
    );
}

#[test]
fn reports_a_missing_module() {
    assert!(
        read_language_plugin(&fs(), "./missing.wasm", Utf8Path::new("/project"), None).is_err()
    );
}

#[test]
fn reads_a_relative_path_with_an_empty_base() {
    let fs = MemoryFileSystem::default();
    fs.insert("plugin.wasm".into(), b"\0asm".to_vec());
    let file = read_language_plugin(&fs, "plugin.wasm", Utf8Path::new(""), None).unwrap();
    assert_eq!(file.bytes, b"\0asm");
}

fn package_fs() -> MemoryFileSystem {
    let fs = MemoryFileSystem::default();
    fs.insert(
        "/project/node_modules/some-lang/package.json".into(),
        r#"{ "name": "some-lang" }"#,
    );
    fs.insert(
        "/project/node_modules/some-lang/dist/plugin.wasm".into(),
        b"\0asm".to_vec(),
    );
    fs
}

#[test]
fn reads_a_module_inside_a_package() {
    let file = read_language_plugin(
        &package_fs(),
        "some-lang/dist/plugin.wasm",
        Utf8Path::new("/project"),
        None,
    )
    .unwrap();
    assert_eq!(
        file.path,
        "/project/node_modules/some-lang/dist/plugin.wasm"
    );
    assert_eq!(file.sha256, SHA);
}

#[test]
fn config_relative_resolution_keeps_a_package_module_a_language_plugin() {
    use crate::{PluginConfiguration, PluginResolvePath, PluginWithOptions, Plugins};

    let mut plugins = Plugins(vec![PluginConfiguration::PathWithOptions(
        PluginWithOptions {
            path: "some-lang/dist/plugin.wasm".into(),
            resolution_kind: Some(PluginResolvePath::Config),
            ..Default::default()
        },
    )]);
    plugins
        .normalize_object_relative_paths(&package_fs(), Utf8Path::new("/project"))
        .unwrap();
    assert_eq!(
        plugins.0[0].path(),
        "/project/node_modules/some-lang/dist/plugin.wasm"
    );
    assert!(plugins.0[0].is_language_plugin());
}

#[test]
fn reads_the_entire_module_above_16_mib() {
    let fs = MemoryFileSystem::default();
    let size = 16 * 1024 * 1024 + 1;
    fs.insert("/project/plugin.wasm".into(), vec![0; size]);
    let file = read_language_plugin(&fs, "./plugin.wasm", Utf8Path::new("/project"), None).unwrap();
    assert_eq!(file.bytes.len(), size);
}

#[cfg(unix)]
#[test]
fn reports_an_unreadable_module_as_a_file_system_error() {
    use std::os::unix::fs::PermissionsExt;

    let mut temporary = biome_fs::TemporaryFs::new("language_plugin_unreadable_module");
    let path = temporary.create_file("plugin.wasm", "\0asm");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    // A user who can read any file, such as root, can't observe the failure.
    if std::fs::read(&path).is_ok() {
        return;
    }
    let error = read_language_plugin(
        &temporary.create_os(),
        "./plugin.wasm",
        &temporary.working_directory,
        None,
    )
    .unwrap_err();
    let printed =
        biome_diagnostics::print_diagnostic_to_string(&biome_diagnostics::Error::from(error));
    assert!(
        printed.contains("Biome couldn't read the plugin file"),
        "{printed}"
    );
    assert!(printed.contains("Cannot read file."), "{printed}");
}
