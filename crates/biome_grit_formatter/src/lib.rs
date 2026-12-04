#![deny(clippy::use_self)]

mod comments;
pub mod context;
mod cst;
mod generated;
mod grit;
mod prelude;
pub(crate) mod separated;
mod trivia;
mod verbatim;

pub(crate) use crate::context::GritFormatContext;
pub(crate) use crate::trivia::*;
use biome_formatter::rowan::Printed;
use biome_formatter::{
    CstFormatContext, Format, FormatLanguage, FormatResult, Formatted,
    comments::Comments,
    trivia::{format_dangling_comments, format_leading_comments, format_trailing_comments},
    write,
};
use biome_grit_syntax::{GritLanguage, GritSyntaxNode};
use comments::GritCommentStyle;

use crate::prelude::*;
use crate::verbatim::format_suppressed_node;
use biome_rowan::{AstNode, TextRange};
use context::GritFormatOptions;
use cst::FormatGritSyntaxNode;

pub(crate) type GritFormatter<'buf> = Formatter<'buf, GritFormatContext>;

/// Formats a GritQL file based on its features.
///
/// It returns a [Formatted] result, which the user can use to override a file.
pub fn format_node(
    options: GritFormatOptions,
    root: &GritSyntaxNode,
) -> FormatResult<Formatted<GritFormatContext>> {
    biome_formatter::format_node(root, GritFormatLanguage::new(options), false)
}

/// Formats a range within a file, supported by Biome
///
/// This runs a simple heuristic to determine the initial indentation
/// level of the node based on the provided [GritFormatOptions], which
/// must match the current indentation of the file. Additionally,
/// because the reformatting happens only locally the resulting code
/// will be indented with the same level as the original selection,
/// even if it's a mismatch from the rest of the block the selection is in
///
/// It returns a [Printed] result with a range corresponding to the
/// range of the input that was effectively overwritten by the formatter
pub fn format_range(
    options: GritFormatOptions,
    root: &GritSyntaxNode,
    range: TextRange,
) -> FormatResult<Printed> {
    biome_formatter::format_range(root, range, GritFormatLanguage::new(options))
}

/// Formats a single node within a file, supported by Biome.
///
/// This runs a simple heuristic to determine the initial indentation
/// level of the node based on the provided [GritFormatOptions], which
/// must match the current indentation of the file. Additionally,
/// because the reformatting happens only locally the resulting code
/// will be indented with the same level as the original selection,
/// even if it's a mismatch from the rest of the block the selection is in
///
/// Returns the [Printed] code.
pub fn format_sub_tree(options: GritFormatOptions, root: &GritSyntaxNode) -> FormatResult<Printed> {
    biome_formatter::format_sub_tree(root, GritFormatLanguage::new(options))
}

pub(crate) trait FormatNodeRule<N>
where
    N: AstNode<Language = GritLanguage>,
{
    // this is the method that actually start the formatting
    fn fmt(&self, node: &N, f: &mut GritFormatter) -> FormatResult<()> {
        if self.is_suppressed(node, f) || self.is_global_suppressed(node, f) {
            return write!(f, [format_suppressed_node(node.syntax())]);
        }

        self.fmt_leading_comments(node, f)?;
        self.fmt_fields(node, f)?;
        self.fmt_dangling_comments(node, f)?;
        self.fmt_trailing_comments(node, f)
    }

    fn fmt_fields(&self, node: &N, f: &mut GritFormatter) -> FormatResult<()>;

    /// Returns `true` if the node has a suppression comment and should use the same formatting as in the source document.
    fn is_suppressed(&self, node: &N, f: &GritFormatter) -> bool {
        f.context().comments().is_suppressed(node.syntax())
    }

    /// Returns `true` if the node has a global suppression comment and should use the same formatting as in the source document.
    fn is_global_suppressed(&self, node: &N, f: &GritFormatter) -> bool {
        f.context().comments().is_global_suppressed(node.syntax())
    }

    /// Formats the [leading comments](biome_formatter::comments#leading-comments) of the node.
    ///
    /// You may want to override this method if you want to manually handle the formatting of comments
    /// inside of the `fmt_fields` method or customize the formatting of the leading comments.
    fn fmt_leading_comments(&self, node: &N, f: &mut GritFormatter) -> FormatResult<()> {
        format_leading_comments(node.syntax()).fmt(f)
    }

    /// Formats the [dangling comments](biome_formatter::comments#dangling-comments) of the node.
    ///
    /// You should override this method if the node handled by this rule can have dangling comments because the
    /// default implementation formats the dangling comments at the end of the node, which isn't ideal but ensures that
    /// no comments are dropped.
    ///
    /// A node can have dangling comments if all its children are tokens or if all node childrens are optional.
    fn fmt_dangling_comments(&self, node: &N, f: &mut GritFormatter) -> FormatResult<()> {
        format_dangling_comments(node.syntax())
            .with_soft_block_indent()
            .fmt(f)
    }

    /// Formats the [trailing comments](biome_formatter::comments#trailing-comments) of the node.
    ///
    /// You may want to override this method if you want to manually handle the formatting of comments
    /// inside of the `fmt_fields` method or customize the formatting of the trailing comments.
    fn fmt_trailing_comments(&self, node: &N, f: &mut GritFormatter) -> FormatResult<()> {
        format_trailing_comments(node.syntax()).fmt(f)
    }
}

#[derive(Debug, Clone, Default)]
pub struct GritFormatLanguage {
    options: GritFormatOptions,
}

impl GritFormatLanguage {
    pub fn new(options: GritFormatOptions) -> Self {
        Self { options }
    }
}

impl FormatLanguage for GritFormatLanguage {
    type SyntaxLanguage = GritLanguage;

    type Context = GritFormatContext;

    type FormatRule = FormatGritSyntaxNode;

    fn transform(
        &self,
        _root: &biome_rowan::SyntaxNode<Self::SyntaxLanguage>,
    ) -> Option<(
        biome_rowan::SyntaxNode<Self::SyntaxLanguage>,
        biome_formatter::TransformSourceMap,
    )> {
        None
    }

    fn is_range_formatting_node(
        &self,
        _node: &biome_rowan::SyntaxNode<Self::SyntaxLanguage>,
    ) -> bool {
        true
    }

    fn options(&self) -> &<Self::Context as biome_formatter::FormatContext>::Options {
        &self.options
    }

    fn create_context(
        self,
        root: &biome_rowan::SyntaxNode<Self::SyntaxLanguage>,
        source_map: Option<biome_formatter::TransformSourceMap>,
        _delegate_fmt_embedded_nodes: bool,
    ) -> Self::Context {
        let comments: Comments<GritLanguage> =
            Comments::from_node(root, &GritCommentStyle, source_map.as_ref());

        GritFormatContext::new(self.options, comments).with_source_map(source_map)
    }
}

biome_formatter::declare_format_traits!();

/// Rule for formatting an bogus nodes.
pub(crate) trait FormatBogusNodeRule<N>
where
    N: AstNode<Language = GritLanguage>,
{
    fn fmt(&self, node: &N, f: &mut GritFormatter) -> FormatResult<()> {
        format_bogus_node(node.syntax()).fmt(f)
    }
}
