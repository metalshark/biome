mod bullet_list;
mod comments;
pub mod context;
mod cst;
mod generated;
mod gfm;
mod markdown;
mod mdx;
mod prelude;
mod quote;
mod shared;
mod trivia;
mod verbatim;
pub(crate) mod words;

use crate::comments::FormatMarkdownLeadingComments;
pub(crate) use crate::context::MarkdownFormatContext;
use crate::prelude::{format_bogus_node, format_suppressed_node};
pub(crate) use crate::trivia::*;
use crate::{context::MdFormatOptions, cst::FormatMdSyntaxToken};
use biome_formatter::{
    FormatContext, FormatLanguage, FormatResult, Formatted, TransformSourceMap, rowan::prelude::*,
    write,
};
use biome_markdown_syntax::{MarkdownLanguage, MarkdownSyntaxNode};
use biome_rowan::{AstNode, TextRange};

pub(crate) type MarkdownFormatter<'buf> = Formatter<'buf, MarkdownFormatContext>;

#[derive(Debug, Clone, Default)]
pub struct MdFormatLanguage {
    options: MdFormatOptions,
    embedded_node_ranges: Vec<TextRange>,
}

impl MdFormatLanguage {
    pub fn new(options: MdFormatOptions) -> Self {
        Self {
            options,
            embedded_node_ranges: Vec::new(),
        }
    }

    pub fn with_embedded_node_ranges(mut self, embedded_node_ranges: Vec<TextRange>) -> Self {
        self.embedded_node_ranges = embedded_node_ranges;
        self
    }
}

impl FormatLanguage for MdFormatLanguage {
    type SyntaxLanguage = MarkdownLanguage;
    type Context = MarkdownFormatContext;
    type FormatRule = FormatMdSyntaxToken;

    fn create_context(
        self,
        root: &MarkdownSyntaxNode,
        source_map: Option<TransformSourceMap>,
        _delegate_fmt_embedded_nodes: bool,
    ) -> MarkdownFormatContext {
        MarkdownFormatContext::new(self.options, root, source_map)
            .with_embedded_node_ranges(self.embedded_node_ranges)
    }

    fn options(&self) -> &<Self::Context as FormatContext>::Options {
        &self.options
    }
}

biome_formatter::declare_format_traits!();

/// Rule for formatting bogus nodes.
pub(crate) trait FormatBogusNodeRule<N>
where
    N: AstNode<Language = MarkdownLanguage>,
{
    fn fmt(&self, node: &N, f: &mut MarkdownFormatter) -> FormatResult<()> {
        format_bogus_node(node.syntax()).fmt(f)
    }
}

/// Format a [MarkdownSyntaxNode]
pub(crate) trait FormatNodeRule<N>
where
    N: AstNode<Language = MarkdownLanguage>,
{
    fn fmt(&self, node: &N, f: &mut MarkdownFormatter) -> FormatResult<()> {
        if self.is_suppressed(node, f) || self.is_global_suppressed(node, f) {
            return write!(f, [format_suppressed_node(node.syntax())]);
        }

        self.fmt_leading_comments(node, f)?;
        self.fmt_fields(node, f)?;
        self.fmt_dangling_comments(node, f)?;
        self.fmt_trailing_comments(node, f)
    }

    /// Returns `true` if the node has a suppression comment and should use the same formatting as in the source document.
    fn is_suppressed(&self, node: &N, f: &MarkdownFormatter) -> bool {
        f.context().comments().is_suppressed(node.syntax())
    }

    /// Returns `true` if the node has a global suppression comment and should use the same formatting as in the source document.
    fn is_global_suppressed(&self, node: &N, f: &MarkdownFormatter) -> bool {
        f.context().comments().is_global_suppressed(node.syntax())
    }

    fn fmt_fields(&self, node: &N, f: &mut MarkdownFormatter) -> FormatResult<()>;

    fn fmt_leading_comments(&self, node: &N, f: &mut MarkdownFormatter) -> FormatResult<()> {
        let comments = f.context().comments().clone();
        FormatMarkdownLeadingComments(comments.leading_comments(node.syntax())).fmt(f)
    }

    fn fmt_dangling_comments(&self, node: &N, f: &mut MarkdownFormatter) -> FormatResult<()> {
        format_dangling_comments(node.syntax())
            .with_soft_block_indent()
            .fmt(f)
    }

    fn fmt_trailing_comments(&self, node: &N, f: &mut MarkdownFormatter) -> FormatResult<()> {
        format_trailing_comments(node.syntax()).fmt(f)
    }
}

/// Main entry point for formatting a Markdown file
///
/// `embedded_node_ranges` contains the content ranges of the embedded snippets
/// whose formatting is delegated to the formatter of their language. The nodes
/// holding these snippets are emitted as embedded tags, which the caller fills
/// with [Formatted::format_embedded]. With no ranges, embedded content is
/// printed as it's written.
pub fn format_node(
    options: MdFormatOptions,
    root: &MarkdownSyntaxNode,
    embedded_node_ranges: Vec<TextRange>,
) -> FormatResult<Formatted<MarkdownFormatContext>> {
    let delegate_fmt_embedded_nodes = !embedded_node_ranges.is_empty();
    biome_formatter::format_node(
        root,
        MdFormatLanguage::new(options).with_embedded_node_ranges(embedded_node_ranges),
        delegate_fmt_embedded_nodes,
    )
}
