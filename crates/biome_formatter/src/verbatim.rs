//! Builders that print a syntax node as it's written in the source, for bogus nodes, suppressed
//! nodes, and nodes that fail to format.

use crate::format_element::tag::VerbatimKind;
use crate::formatter::Formatter;
use crate::prelude::text;
use crate::rowan::{FormatElement, Tag};
use crate::trivia::{format_leading_comments_from_slice, format_trailing_comments_from_slice};
use crate::{
    Buffer, CstFormatContext, Format, FormatError, FormatResult, FormatWithRule, LINE_TERMINATORS,
    normalize_newlines, write,
};
use biome_rowan::{AstNode, Direction, Language, SyntaxElement, SyntaxNode, TextRange};

/// "Formats" a node according to its original formatting in the source text. Being able to format
/// a node "as is" is useful if a node contains syntax errors. Formatting a node with syntax errors
/// has the risk that Biome misinterprets the structure of the code and formatting it could
/// "mess up" the developers, yet incomplete, work or accidentally introduce new syntax errors.
///
/// You may be inclined to call `node.text` directly. However, using `text` doesn't track the nodes
/// nor its children source mapping information, resulting in incorrect source maps for this subtree.
///
/// These nodes and tokens get tracked as [VerbatimKind::Verbatim], useful to understand
/// if these nodes still need to have their own implementation.
pub fn format_verbatim_node<L: Language>(node: &SyntaxNode<L>) -> FormatVerbatimNode<'_, L> {
    FormatVerbatimNode {
        node,
        kind: VerbatimKind::Verbatim {
            length: node.text_range_with_trivia().len(),
        },
    }
}

/// Formats bogus nodes. The difference between this method and [format_verbatim_node] is that
/// this method doesn't track nodes/tokens as [VerbatimKind::Verbatim]. They are just printed as
/// they are.
pub fn format_bogus_node<L: Language>(node: &SyntaxNode<L>) -> FormatVerbatimNode<'_, L> {
    FormatVerbatimNode {
        node,
        kind: VerbatimKind::Bogus,
    }
}

/// Formats a node that has a formatter suppression comment applied to it.
pub fn format_suppressed_node<L: Language>(node: &SyntaxNode<L>) -> FormatVerbatimNode<'_, L> {
    FormatVerbatimNode {
        node,
        kind: VerbatimKind::Suppressed,
    }
}

/// Prints a node as it is written in the source document. Created by [format_verbatim_node],
/// [format_bogus_node], and [format_suppressed_node].
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct FormatVerbatimNode<'node, L: Language> {
    node: &'node SyntaxNode<L>,
    kind: VerbatimKind,
}

impl<L, Context> Format<Context> for FormatVerbatimNode<'_, L>
where
    L: Language,
    Context: CstFormatContext<Language = L>,
{
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        fn source_range<Context>(f: &Formatter<Context>, range: TextRange) -> TextRange
        where
            Context: CstFormatContext,
        {
            f.context()
                .source_map()
                .map_or_else(|| range, |source_map| source_map.source_range(range))
        }

        let preserve_outer_trivia = self.node.parent().is_none();

        for element in self.node.descendants_with_tokens(Direction::Next) {
            match element {
                SyntaxElement::Token(token) => f.state_mut().track_token(&token),
                SyntaxElement::Node(node) => {
                    let comments = f.context().comments();
                    comments.mark_suppression_checked(&node);

                    for comment in comments.leading_dangling_trailing_comments(&node) {
                        comment.mark_formatted();
                    }
                }
            }
        }

        // The trimmed range of a node is its range without any of its leading or trailing trivia.
        // Except for nodes that used to be parenthesized, the range than covers the source from the
        // `(` to the `)` (the trimmed range of the parenthesized expression, not the inner expression)
        let verbatim_source_range = if preserve_outer_trivia {
            source_range(f, self.node.text_range_with_trivia())
        } else {
            f.context().source_map().map_or_else(
                || self.node.text_trimmed_range(),
                |source_map| source_map.trimmed_source_range(self.node),
            )
        };

        let verbatim_text_start = if preserve_outer_trivia {
            self.node.text_range_with_trivia().start()
        } else {
            self.node.text_trimmed_range().start()
        };

        f.write_element(FormatElement::Tag(Tag::StartVerbatim(self.kind)))?;

        // Format all leading comments that are outside of the node's source range.
        let comments = f.context().comments().clone();

        let leading_comments = comments.leading_comments(self.node);

        let outside_trimmed_range = leading_comments.partition_point(|comment| {
            comment.piece().text_range().end() <= verbatim_source_range.start()
        });

        let (outside_trimmed_range, in_trimmed_range) =
            leading_comments.split_at(outside_trimmed_range);

        write!(
            f,
            [format_leading_comments_from_slice(outside_trimmed_range)]
        )?;

        for comment in in_trimmed_range {
            comment.mark_formatted();
        }

        // Find the first skipped token trivia, if any, and include it in the verbatim range because
        // the comments only format **up to** but not including skipped token trivia.
        let start_source = self
            .node
            .first_leading_trivia()
            .into_iter()
            .flat_map(|trivia| trivia.pieces())
            .filter(|trivia| trivia.is_skipped())
            .map(|trivia| source_range(f, trivia.text_range()).start())
            .take_while(|start| *start < verbatim_source_range.start())
            .next()
            .unwrap_or_else(|| verbatim_source_range.start());

        let original_source = f.context().source_map().map_or_else(
            || {
                if preserve_outer_trivia {
                    self.node.text_with_trivia().to_string()
                } else {
                    self.node.text_trimmed().to_string()
                }
            },
            |source_map| {
                source_map
                    .source()
                    .text_slice(verbatim_source_range.cover_offset(start_source))
                    .to_string()
            },
        );

        text(
            &normalize_newlines(&original_source, LINE_TERMINATORS),
            Some(verbatim_text_start),
        )
        .fmt(f)?;

        for comment in f.context().comments().dangling_comments(self.node) {
            comment.mark_formatted();
        }

        // Format all trailing comments that are outside of the trimmed range.
        let trailing_comments = comments.trailing_comments(self.node);

        let outside_trimmed_range_start = trailing_comments.partition_point(|comment| {
            source_range(f, comment.piece().text_range()).end() <= verbatim_source_range.end()
        });

        let (in_trimmed_range, outside_trimmed_range) =
            trailing_comments.split_at(outside_trimmed_range_start);

        for comment in in_trimmed_range {
            comment.mark_formatted();
        }

        write!(
            f,
            [format_trailing_comments_from_slice(outside_trimmed_range)]
        )?;

        f.write_element(FormatElement::Tag(Tag::EndVerbatim))
    }
}

/// Formats an object using its [`Format`] implementation but falls back to printing the object as
/// it is in the source document if formatting it returns an [`FormatError::SyntaxError`].
pub const fn format_or_verbatim<F>(inner: F) -> FormatNodeOrVerbatim<F> {
    FormatNodeOrVerbatim { inner }
}

/// Formats a node or falls back to verbatim printing if formatting this node fails.
#[derive(Copy, Clone)]
pub struct FormatNodeOrVerbatim<F> {
    inner: F,
}

impl<F, Item, Context> Format<Context> for FormatNodeOrVerbatim<F>
where
    F: FormatWithRule<Context, Item = Item>,
    Item: AstNode<Language = Context::Language>,
    Context: CstFormatContext,
{
    fn fmt(&self, f: &mut Formatter<Context>) -> FormatResult<()> {
        let snapshot = Formatter::state_snapshot(f);

        match self.inner.fmt(f) {
            Ok(result) => Ok(result),

            Err(FormatError::SyntaxError) => {
                f.restore_state_snapshot(snapshot);

                // Lists that yield errors are formatted as they were suppressed nodes.
                // Doing so, the formatter formats the nodes/tokens as is.
                format_suppressed_node(self.inner.item().syntax()).fmt(f)
            }
            Err(err) => Err(err),
        }
    }
}
