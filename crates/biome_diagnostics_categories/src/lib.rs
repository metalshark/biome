#![deny(clippy::use_self)]

use std::{
    hash::{Hash, Hasher},
    str::FromStr,
};

/// Metadata for a diagnostic category
///
/// This type cannot be instantiated outside of the `biome_diagnostics_categories`
/// crate, which serves as a registry for all known diagnostic categories. The
/// registry is generated at compile time, and [`register`] adds the
/// categories whose names are only known at runtime, such as the rules of
/// language plugins.
pub struct Category {
    name: &'static str,
    link: Option<&'static str>,
    /// Whether [`register`] added the category.
    registered: bool,
}

impl Category {
    /// Return the name of this category
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Return the hyperlink associated with this category if it has one
    ///
    /// This will generally be a link to the documentation page for diagnostics
    /// with this category
    pub fn link(&self) -> Option<&'static str> {
        if self.registered && self.link.is_none() {
            return lock(&LINKS).get(self.name).copied();
        }
        self.link
    }

    /// Whether the category was added at runtime with [`register`], rather
    /// than built in.
    pub fn is_registered(&self) -> bool {
        self.registered
    }
}

impl std::fmt::Debug for Category {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Category")
            .field("name", &self.name)
            .field("link", &self.link())
            .finish()
    }
}

impl Eq for Category {}

impl PartialEq for Category {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Hash for Category {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for &'static Category {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.name().serialize(serializer)
    }
}

#[cfg(feature = "serde")]
struct CategoryVisitor;

type Registry<T> = std::sync::Mutex<std::collections::BTreeMap<&'static str, T>>;

/// The categories added with [`register`], by name.
static REGISTERED: Registry<&'static Category> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The links given to registered categories after they were added without
/// one, such as a category first received from another process.
static LINKS: Registry<&'static str> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn lock<T>(
    registry: &Registry<T>,
) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<&'static str, T>> {
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Returns the category `name`, adding it with `link` when it isn't known.
///
/// It is for diagnostics whose categories are only known at runtime, such as
/// the rules of language plugins. A category is kept for the rest of the
/// process, so `name` should come from a bounded set. A built-in category
/// keeps its link, and a registered one keeps the first link it is given.
pub fn register(name: &str, link: Option<&str>) -> &'static Category {
    if let Ok(category) = name.parse::<&'static Category>() {
        add_link(category, link);
        return category;
    }
    let mut registered = lock(&REGISTERED);
    if let Some(category) = registered.get(name).copied() {
        drop(registered);
        add_link(category, link);
        return category;
    }
    let name: &'static str = Box::leak(name.into());
    let category: &'static Category = Box::leak(Box::new(Category {
        name,
        link: link.map(|link| &*Box::leak(link.into())),
        registered: true,
    }));
    registered.insert(name, category);
    category
}

/// Gives `link` to the registered `category` if it has no link yet.
fn add_link(category: &'static Category, link: Option<&str>) {
    if let Some(link) = link
        && category.registered
        && category.link.is_none()
    {
        lock(&LINKS)
            .entry(category.name)
            .or_insert_with(|| Box::leak(link.into()));
    }
}

fn registered(name: &str) -> Option<&'static Category> {
    lock(&REGISTERED).get(name).copied()
}

/// A category from another process, such as the daemon, may have been
/// registered there only, so an unknown name is registered here.
#[cfg(feature = "serde")]
fn deserialize_parse<E: serde::de::Error>(code: &str) -> Result<&'static Category, E> {
    Ok(register(code, None))
}

#[cfg(feature = "serde")]
impl<'de> serde::de::Visitor<'de> for CategoryVisitor {
    type Value = &'static Category;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a borrowed string")
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        deserialize_parse(v)
    }

    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        deserialize_parse(v)
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        deserialize_parse(&v)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for &'static Category {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_str(CategoryVisitor)
    }
}

// Import the code generated by the build script from the content of `src/categories.rs`
include!(concat!(env!("OUT_DIR"), "/categories.rs"));

#[cfg(test)]
mod tests {
    use super::{Category, register};

    #[cfg(feature = "schema")]
    #[test]
    fn schema_accepts_runtime_category_names() {
        let schema = schemars::schema_for!(&'static Category);
        assert_eq!(schema.as_value()["anyOf"][1]["type"], "string");
    }

    #[test]
    fn registered_categories_are_found_by_name() {
        let name = "lint/testlang/style/noThing";
        assert!(name.parse::<&'static Category>().is_err());
        let category = register(name, Some("https://example.com/no-thing"));
        assert_eq!(category.name(), name);
        assert_eq!(category.link(), Some("https://example.com/no-thing"));
        assert!(std::ptr::eq(register(name, None), category));
        assert!(std::ptr::eq(
            name.parse::<&'static Category>().unwrap(),
            category
        ));
    }

    /// A category received without its link gets the link of a later
    /// registration.
    #[test]
    fn a_registered_category_gets_a_later_link() {
        let name = "lint/linklang/style/noThing";
        let category = register(name, None);
        assert_eq!(category.link(), None);
        register(name, Some("https://example.com/first"));
        register(name, Some("https://example.com/second"));
        assert_eq!(category.link(), Some("https://example.com/first"));
        assert!(category.is_registered());
    }

    #[test]
    fn a_known_category_keeps_its_link() {
        let category = register("lint/a11y/noAccessKey", Some("https://example.com"));
        assert_eq!(
            category.link(),
            Some("https://biomejs.dev/linter/rules/no-access-key")
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn an_unknown_category_deserializes() {
        let category: &'static Category =
            serde_json::from_str("\"lint/otherlang/style/noThing\"").unwrap();
        assert_eq!(category.name(), "lint/otherlang/style/noThing");
    }
}
