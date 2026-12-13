//! The stand-in syntax tree of a plugin document.
//!
//! Biome's workspace caches a syntax tree per document and computes offsets
//! from it. A plugin keeps its own tree inside the WebAssembly module, so the
//! host stores a tree of one root node holding one token with the whole text.
//! The tree keeps the text, its length and its line index available to the
//! workspace without the host knowing the language.

use biome_rowan::{
    AstNode, Language, ParsedChildren, RawSyntaxKind, RawSyntaxNode, SyntaxFactory, SyntaxKind,
    SyntaxKindSet, SyntaxNode, TreeBuilder,
};

/// The language of every plugin document tree.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PluginLanguage;

impl Language for PluginLanguage {
    type Kind = PluginSyntaxKind;
    type Root = PluginRoot;
}

/// The kinds of the stand-in tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u16)]
pub enum PluginSyntaxKind {
    /// The root node.
    Root = 0,
    /// The one token, holding the whole text.
    Text = 1,
    /// Required by the tree builder; never present in a finished tree.
    Tombstone = 2,
    /// Required by the tree builder; never present in a finished tree.
    Eof = 3,
    /// Required by the tree builder; never present in a finished tree.
    Bogus = 4,
}

impl SyntaxKind for PluginSyntaxKind {
    const TOMBSTONE: Self = Self::Tombstone;
    const EOF: Self = Self::Eof;

    fn is_bogus(&self) -> bool {
        *self == Self::Bogus
    }

    fn to_bogus(&self) -> Self {
        Self::Bogus
    }

    fn to_raw(&self) -> RawSyntaxKind {
        RawSyntaxKind(*self as u16)
    }

    fn from_raw(raw: RawSyntaxKind) -> Self {
        match raw.0 {
            0 => Self::Root,
            1 => Self::Text,
            2 => Self::Tombstone,
            3 => Self::Eof,
            _ => Self::Bogus,
        }
    }

    fn is_root(&self) -> bool {
        *self == Self::Root
    }

    fn is_list(&self) -> bool {
        false
    }

    fn is_trivia(self) -> bool {
        false
    }

    fn to_string(&self) -> Option<&'static str> {
        None
    }
}

/// The root node of a plugin document tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginRoot {
    syntax: SyntaxNode<PluginLanguage>,
}

impl AstNode for PluginRoot {
    type Language = PluginLanguage;

    const KIND_SET: SyntaxKindSet<PluginLanguage> =
        SyntaxKindSet::from_raw(RawSyntaxKind(PluginSyntaxKind::Root as u16));

    fn can_cast(kind: PluginSyntaxKind) -> bool {
        kind == PluginSyntaxKind::Root
    }

    fn cast(syntax: SyntaxNode<PluginLanguage>) -> Option<Self> {
        Self::can_cast(syntax.kind()).then_some(Self { syntax })
    }

    fn syntax(&self) -> &SyntaxNode<PluginLanguage> {
        &self.syntax
    }

    fn into_syntax(self) -> SyntaxNode<PluginLanguage> {
        self.syntax
    }
}

impl PluginRoot {
    /// Builds the tree of a document whose text is `text`.
    pub fn new(text: &str) -> Self {
        let mut builder = TreeBuilder::<PluginLanguage, PluginSyntaxFactory>::new();
        builder.start_node(PluginSyntaxKind::Root);
        if !text.is_empty() {
            builder.token(PluginSyntaxKind::Text, text);
        }
        builder.finish_node();
        Self {
            syntax: builder.finish(),
        }
    }

    /// Returns the text of the document.
    pub fn text(&self) -> String {
        self.syntax.text_with_trivia().to_string()
    }
}

/// Builds the nodes of the stand-in tree.
#[derive(Debug)]
pub struct PluginSyntaxFactory;

impl SyntaxFactory for PluginSyntaxFactory {
    type Kind = PluginSyntaxKind;

    fn make_syntax(
        kind: Self::Kind,
        children: ParsedChildren<Self::Kind>,
    ) -> RawSyntaxNode<Self::Kind> {
        RawSyntaxNode::new(kind, children.into_iter().map(Some))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_round_trips_text() {
        let text = "a = 1\r\n# comment\n";
        let root = PluginRoot::new(text);
        assert_eq!(root.text(), text);
        assert_eq!(
            u32::from(root.syntax().text_range_with_trivia().len()),
            text.len() as u32
        );
    }

    #[test]
    fn empty_document() {
        assert_eq!(PluginRoot::new("").text(), "");
    }
}
