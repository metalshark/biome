use super::*;

fn key(key: &str) -> LanguageKey {
    LanguageKey::try_new(key).unwrap()
}

fn boxed(values: &[&str]) -> Vec<Box<str>> {
    values.iter().map(|&value| value.into()).collect()
}

fn entry(name: &str) -> PluginLanguageEntry {
    PluginLanguageEntry {
        key: key(name),
        display_name: "Sample".into(),
        extensions: boxed(&[".smp", "SMX", ""]),
        file_names: boxed(&["Samplefile", ""]),
    }
}

#[test]
fn language_key_grammar() {
    for valid in ["ab", "sample", "my-lang2", "a1"] {
        assert!(LanguageKey::try_new(valid).is_ok(), "{valid}");
    }
    let too_long = "a".repeat(33);
    for invalid in ["", "a", "1ab", "-ab", "Ab", "a_b", "a b", too_long.as_str()] {
        assert!(LanguageKey::try_new(invalid).is_err(), "{invalid}");
    }
    assert!(LanguageKey::try_new(&"a".repeat(32)).is_ok());
}

#[test]
fn registers_and_looks_up() {
    let registry = PluginRegistry::new();
    let id = registry.register(entry("sample")).unwrap();
    let found = registry.get(id).unwrap();
    assert_eq!(found.key.as_str(), "sample");
    assert_eq!(&*found.display_name, "Sample");
    assert_eq!(found.extensions, boxed(&["smp", "SMX"]));
    assert_eq!(found.file_names, boxed(&["Samplefile"]));
    assert_eq!(registry.find("sample"), Some(id));
    assert_eq!(registry.find("other"), None);
}

#[test]
fn matches_extensions_without_dot_and_ignoring_case() {
    let registry = PluginRegistry::new();
    let id = registry.register(entry("sample")).unwrap();
    assert_eq!(registry.claimant_of_extension("smp"), Some(id));
    assert_eq!(registry.claimant_of_extension("SMP"), Some(id));
    assert_eq!(registry.claimant_of_extension("smx"), Some(id));
    assert_eq!(registry.claimant_of_extension("txt"), None);
    assert_eq!(registry.claimant_of_extension(""), None);
}

#[test]
fn matches_file_names_exactly() {
    let registry = PluginRegistry::new();
    let id = registry.register(entry("sample")).unwrap();
    assert_eq!(registry.claimant_of_file_name("Samplefile"), Some(id));
    assert_eq!(registry.claimant_of_file_name("samplefile"), None);
    assert_eq!(registry.claimant_of_file_name(""), None);
}

#[test]
fn unchanged_registration_reuses_the_entry() {
    let registry = PluginRegistry::new();
    let id = registry.register(entry("sample")).unwrap();
    let first = registry.get(id).unwrap();
    assert_eq!(registry.register(entry("sample")).unwrap(), id);
    assert!(Arc::ptr_eq(&first, &registry.get(id).unwrap()));
}

#[test]
fn registering_a_key_again_keeps_the_handle_and_adds_claims() {
    let registry = PluginRegistry::new();
    let first = registry.register(entry("sample")).unwrap();
    let second = registry
        .register(PluginLanguageEntry {
            key: key("sample"),
            display_name: "Renamed".into(),
            extensions: boxed(&["new", "SMP"]),
            file_names: Vec::new(),
        })
        .unwrap();
    assert_eq!(first, second);
    let current = registry.get(first).unwrap();
    assert_eq!(&*current.display_name, "Renamed");
    assert_eq!(current.extensions, boxed(&["new", "SMP", "SMX"]));
    assert_eq!(registry.claimant_of_extension("smp"), Some(first));
    assert_eq!(registry.claimant_of_extension("new"), Some(first));
    assert_eq!(registry.claimant_of_file_name("Samplefile"), Some(first));
}

#[test]
fn the_first_registered_claimant_wins() {
    let registry = PluginRegistry::new();
    let first = registry.register(entry("first")).unwrap();
    let second = registry.register(entry("second")).unwrap();
    assert_ne!(first, second);
    assert_eq!(registry.claimant_of_extension("smp"), Some(first));
    assert_eq!(registry.claimant_of_file_name("Samplefile"), Some(first));
}

#[test]
fn registry_is_capped() {
    let registry = PluginRegistry::new();
    for index in 0..MAX_PLUGIN_LANGUAGES {
        registry.register(entry(&format!("lang{index}"))).unwrap();
    }
    assert_eq!(registry.register(entry("extra")), Err(RegisterError));
}

#[test]
fn unknown_handle_displays_its_number() {
    let id = PluginLanguageId::from_index(MAX_PLUGIN_LANGUAGES + 5);
    assert!(id.entry().is_none());
    assert_eq!(
        id.to_string(),
        format!("plugin#{}", MAX_PLUGIN_LANGUAGES + 6)
    );
}

#[test]
fn wire_form_is_the_key() {
    let id = register(PluginLanguageEntry {
        key: key("wire-test"),
        display_name: "Wire".into(),
        extensions: boxed(&["wiretest"]),
        file_names: Vec::new(),
    })
    .unwrap();
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(json, "\"wire-test\"");
    assert_eq!(serde_json::from_str::<PluginLanguageId>(&json).unwrap(), id);
    assert!(serde_json::from_str::<PluginLanguageId>("\"missing\"").is_err());
}

#[test]
fn detection_prefers_built_in_languages() {
    let id = register(PluginLanguageEntry {
        key: key("detect-test"),
        display_name: "Detect".into(),
        extensions: boxed(&["detecttest", "json"]),
        file_names: boxed(&["Detectfile", ".gitignore", "data.json", "vite.config.ts"]),
    })
    .unwrap();
    let path = camino::Utf8Path::new;
    assert_eq!(
        crate::DocumentFileSource::from_path(path(".gitignore"), false),
        crate::DocumentFileSource::Ignore
    );
    #[cfg(feature = "lang_json")]
    assert!(crate::DocumentFileSource::from_path(path("data.json"), false).is_json_like());
    #[cfg(feature = "lang_js")]
    assert!(matches!(
        crate::DocumentFileSource::from_path(path("vite.config.ts"), false),
        crate::DocumentFileSource::Js(_)
    ));
    assert_eq!(
        crate::DocumentFileSource::from_path(path("a.detecttest"), false),
        crate::DocumentFileSource::Plugin(id)
    );
    assert_eq!(
        crate::DocumentFileSource::from_path(path("dir/Detectfile"), false),
        crate::DocumentFileSource::Plugin(id)
    );
    assert_eq!(
        crate::DocumentFileSource::from_extension("detecttest", false),
        crate::DocumentFileSource::Plugin(id)
    );
    #[cfg(feature = "lang_json")]
    assert!(crate::DocumentFileSource::from_extension("json", false).is_json_like());
    assert_eq!(
        crate::DocumentFileSource::from_language_id("detect-test", None),
        crate::DocumentFileSource::Plugin(id)
    );
    #[cfg(feature = "lang_json")]
    assert!(crate::DocumentFileSource::from_path(path("a.json"), false).is_json_like());
}
