//! Languages provided by plugins at run time.
//!
//! [`DocumentFileSource`](crate::DocumentFileSource) is `Copy`, so a plugin
//! language is referred to by a [`PluginLanguageId`], a small handle into a
//! process-wide, append-only registry. Whoever loads a plugin registers the
//! language it provides; nothing in this module loads or runs plugin code.
//!
//! A language is identified by its [`LanguageKey`], not by the module that
//! provides it. Several configurations in one process, such as nested
//! projects or editor workspaces, may load different copies or versions of the
//! module for the same key, so the registry only maps keys to handles and file
//! names to keys. Registering a key again keeps its handle, takes the newest
//! name, and adds the new claims to the old ones.
//! Which module runs for a file is decided by the configuration that applies
//! to it, not here.

use std::borrow::Cow;
use std::fmt;
use std::num::NonZeroU16;
use std::sync::{Arc, PoisonError, RwLock};

/// The most languages a single process can register.
pub const MAX_PLUGIN_LANGUAGES: usize = 64;

/// The name of a plugin language: an ASCII lower-case letter followed by 1 to
/// 31 lower-case letters, digits or hyphens.
///
/// It is the language id used by editors, the wire form of a
/// [`PluginLanguageId`] and the first segment of a plugin rule name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LanguageKey(Box<str>);

impl LanguageKey {
    /// Checks `key` against the grammar.
    pub fn try_new(key: &str) -> Result<Self, LanguageKeyError> {
        let mut bytes = key.bytes();
        let valid = bytes.next().is_some_and(|first| first.is_ascii_lowercase())
            && (2..=32).contains(&key.len())
            && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if valid {
            Ok(Self(key.into()))
        } else {
            Err(LanguageKeyError(key.into()))
        }
    }

    /// Returns the key as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LanguageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A string that is not a valid [`LanguageKey`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageKeyError(Box<str>);

impl fmt::Display for LanguageKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}` is not a valid language key: use 2 to 32 lower-case letters, digits or hyphens, starting with a letter",
            self.0
        )
    }
}

impl std::error::Error for LanguageKeyError {}

/// A handle to a registered plugin language, valid for this process only.
///
/// Equality and hashing compare the index, so a handle must not be stored or
/// sent to another process. Serialisation uses the [`LanguageKey`] instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PluginLanguageId(NonZeroU16);

impl PluginLanguageId {
    fn from_index(index: usize) -> Self {
        let index = u16::try_from(index)
            .expect("the registry holds at most MAX_PLUGIN_LANGUAGES languages");
        Self(NonZeroU16::MIN.saturating_add(index))
    }

    fn index(self) -> usize {
        usize::from(self.0.get()) - 1
    }

    /// Returns the entry registered under this handle.
    #[must_use]
    pub fn entry(self) -> Option<Arc<PluginLanguageEntry>> {
        REGISTRY.get(self)
    }

    /// Returns the handle of the language registered under `key`.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        REGISTRY.find(key)
    }
}

impl fmt::Display for PluginLanguageId {
    /// Writes the language key, or `plugin#<n>` for a handle that is not in
    /// the registry.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.entry() {
            Some(entry) => f.write_str(entry.key.as_str()),
            None => write!(f, "plugin#{}", self.0),
        }
    }
}

impl serde::Serialize for PluginLanguageId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for PluginLanguageId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let key = <Cow<'de, str> as serde::Deserialize>::deserialize(deserializer)?;
        Self::from_key(&key).ok_or_else(|| {
            serde::de::Error::custom(format_args!(
                "no plugin language with the key `{key}` is loaded"
            ))
        })
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for PluginLanguageId {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("PluginLanguageId")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <String as schemars::JsonSchema>::json_schema(generator)
    }
}

/// What the registry knows about one plugin language.
///
/// Extensions are matched without a leading dot and ASCII case insensitively;
/// file names are matched exactly. [`register`] normalizes the claims with
/// [`Self::normalize_claims`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLanguageEntry {
    pub key: LanguageKey,
    /// The name shown to users, for example in diagnostics.
    pub display_name: Box<str>,
    pub extensions: Vec<Box<str>>,
    pub file_names: Vec<Box<str>>,
}

impl PluginLanguageEntry {
    /// Returns whether the language claims `extension`, given without a dot.
    #[must_use]
    pub fn claims_extension(&self, extension: &str) -> bool {
        self.extensions
            .iter()
            .any(|claimed| claimed.eq_ignore_ascii_case(extension))
    }

    /// Returns whether the language claims the exact file name `file_name`.
    #[must_use]
    pub fn claims_file_name(&self, file_name: &str) -> bool {
        self.file_names
            .iter()
            .any(|claimed| &**claimed == file_name)
    }

    /// Removes the leading dots of the extensions, and the empty extensions
    /// and file names.
    pub fn normalize_claims(&mut self) {
        for extension in &mut self.extensions {
            if extension.starts_with('.') {
                *extension = extension.trim_start_matches('.').into();
            }
        }
        self.extensions.retain(|extension| !extension.is_empty());
        self.file_names.retain(|file_name| !file_name.is_empty());
    }

    /// Adds the claims of `older` that this entry lacks.
    fn merge_claims(&mut self, older: &Self) {
        for extension in &older.extensions {
            if !self.claims_extension(extension) {
                self.extensions.push(extension.clone());
            }
        }
        for file_name in &older.file_names {
            if !self.claims_file_name(file_name) {
                self.file_names.push(file_name.clone());
            }
        }
    }
}

/// [`MAX_PLUGIN_LANGUAGES`] languages are already registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterError;

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "at most {MAX_PLUGIN_LANGUAGES} plugin languages can be loaded in one process"
        )
    }
}

impl std::error::Error for RegisterError {}

/// An append-only list of plugin languages. Handles are never reused.
#[derive(Debug)]
pub(crate) struct PluginRegistry {
    entries: RwLock<Vec<Arc<PluginLanguageEntry>>>,
}

impl PluginRegistry {
    pub(crate) const fn new() -> Self {
        Self {
            entries: RwLock::new(Vec::new()),
        }
    }

    /// Registers `entry` after [normalizing its claims](PluginLanguageEntry::normalize_claims).
    pub(crate) fn register(
        &self,
        mut entry: PluginLanguageEntry,
    ) -> Result<PluginLanguageId, RegisterError> {
        entry.normalize_claims();

        let mut entries = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        let index = match entries.iter().position(|current| current.key == entry.key) {
            Some(index) if *entries[index] == entry => index,
            Some(index) => {
                entry.merge_claims(&entries[index]);
                entries[index] = Arc::new(entry);
                index
            }
            None if entries.len() < MAX_PLUGIN_LANGUAGES => {
                entries.push(Arc::new(entry));
                entries.len() - 1
            }
            None => return Err(RegisterError),
        };
        Ok(PluginLanguageId::from_index(index))
    }

    pub(crate) fn get(&self, id: PluginLanguageId) -> Option<Arc<PluginLanguageEntry>> {
        let entries = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        entries.get(id.index()).cloned()
    }

    pub(crate) fn find(&self, key: &str) -> Option<PluginLanguageId> {
        self.first(|entry| entry.key.as_str() == key)
    }

    pub(crate) fn claimant_of_extension(&self, extension: &str) -> Option<PluginLanguageId> {
        self.first(|entry| entry.claims_extension(extension))
    }

    pub(crate) fn claimant_of_file_name(&self, file_name: &str) -> Option<PluginLanguageId> {
        self.first(|entry| entry.claims_file_name(file_name))
    }

    fn first(&self, matches: impl Fn(&PluginLanguageEntry) -> bool) -> Option<PluginLanguageId> {
        let entries = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        entries
            .iter()
            .position(|entry| matches(entry))
            .map(PluginLanguageId::from_index)
    }
}

static REGISTRY: PluginRegistry = PluginRegistry::new();

/// Registers a language in the process-wide registry. A key that is already
/// registered keeps its handle; see the module documentation.
pub fn register(entry: PluginLanguageEntry) -> Result<PluginLanguageId, RegisterError> {
    REGISTRY.register(entry)
}

/// Returns the first registered language that claims `extension`, given
/// without a dot.
#[must_use]
pub fn claimant_of_extension(extension: &str) -> Option<PluginLanguageId> {
    REGISTRY.claimant_of_extension(extension)
}

/// Returns the first registered language that claims the exact file name
/// `file_name`.
#[must_use]
pub fn claimant_of_file_name(file_name: &str) -> Option<PluginLanguageId> {
    REGISTRY.claimant_of_file_name(file_name)
}

#[cfg(test)]
#[path = "plugin.tests.rs"]
mod tests;
