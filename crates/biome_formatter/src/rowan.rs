//! Support for formatting syntax trees built with `biome_rowan`.
//!
//! Every Biome formatter uses [RowanSource], so the document of one language
//! can be placed inside the document of another, such as CSS inside HTML. The
//! type aliases in this module are the formatter types for [RowanSource], and
//! [prelude] exports them instead of the generic types.

use crate::TransformSourceMap;
use crate::source::Source;
use biome_rowan::{TextLen, TextRange, TextSize, TokenText};

/// Source code parsed into a `biome_rowan` syntax tree.
///
/// Positions are byte offsets in the source text. Embedded code is identified
/// by its range in the source text.
#[derive(Copy, Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct RowanSource;

impl Source for RowanSource {
    type Position = TextSize;
    type Span = TextRange;
    type Text = TokenText;
    type EmbeddedKey = TextRange;
    type SourceMap = TransformSourceMap;

    fn advance(position: Self::Position, text: &str) -> Self::Position {
        position + text.text_len()
    }

    fn span(start: Self::Position, end: Self::Position) -> Self::Span {
        TextRange::new(start, end)
    }
}

impl crate::Printed<RowanSource> {
    /// Returns each piece of the printed code that the formatter copied
    /// verbatim from the source code, together with its range.
    pub fn verbatim(&self) -> impl Iterator<Item = (TextRange, &str)> {
        self.verbatim_ranges()
            .iter()
            .map(|range| (*range, &self.as_code()[*range]))
    }
}

pub type BestFittingVariants = crate::format_element::BestFittingVariants<RowanSource>;
pub type Document = crate::format_element::document::Document<RowanSource>;
pub type FormatElement = crate::FormatElement<RowanSource>;
pub type FormatEmbedded = crate::builders::FormatEmbedded<RowanSource>;
pub type Interned = crate::format_element::Interned<RowanSource>;
pub type LineMode = crate::format_element::LineMode<TextSize>;
pub type Printed = crate::Printed<RowanSource>;
pub type SourceMarker = crate::SourceMarker<TextSize>;
pub type Tag = crate::format_element::tag::Tag<RowanSource>;

pub mod prelude {
    pub use crate::prelude::*;

    // These imports shadow the generic types of the glob import above.
    pub use super::{
        BestFittingVariants, Document, FormatElement, FormatEmbedded, Interned, LineMode,
        RowanSource, Tag,
    };
}

// Lets `declare_format_traits!` refer to it through `$crate`.
#[doc(hidden)]
pub use biome_rowan::SyntaxResult;

/// Declares the `AsFormat`, `IntoFormat` and `FormattedIterExt` traits and the `FormattedIter`
/// iterator that the generated code of a language formatter implements and uses.
///
/// Call it once in the `lib.rs` of the formatter. The items are `pub(crate)` because their
/// implementations name crate-private format rules, which a public trait can't expose (E0446).
#[macro_export]
macro_rules! declare_format_traits {
    () => {
        /// Used to get an object that knows how to format this object.
        pub(crate) trait AsFormat<Context> {
            type Format<'a>: $crate::Format<Context>
            where
                Self: 'a;

            /// Returns an object that is able to format this object.
            fn format(&self) -> Self::Format<'_>;
        }

        /// Implement [AsFormat] for references to types that implement [AsFormat].
        impl<T, C> AsFormat<C> for &T
        where
            T: AsFormat<C>,
        {
            type Format<'a>
                = T::Format<'a>
            where
                Self: 'a;

            fn format(&self) -> Self::Format<'_> {
                AsFormat::format(&**self)
            }
        }

        /// Implement [AsFormat] for `SyntaxResult` where `T` implements [AsFormat].
        ///
        /// Useful to format mandatory AST fields without having to unwrap the value first.
        impl<T, C> AsFormat<C> for $crate::rowan::SyntaxResult<T>
        where
            T: AsFormat<C>,
        {
            type Format<'a>
                = $crate::rowan::SyntaxResult<T::Format<'a>>
            where
                Self: 'a;

            fn format(&self) -> Self::Format<'_> {
                match self {
                    Ok(value) => Ok(value.format()),
                    Err(err) => Err(*err),
                }
            }
        }

        /// Implement [AsFormat] for [Option] when `T` implements [AsFormat]
        ///
        /// Allows you to call format on optional AST fields without having to unwrap the field first.
        impl<T, C> AsFormat<C> for Option<T>
        where
            T: AsFormat<C>,
        {
            type Format<'a>
                = Option<T::Format<'a>>
            where
                Self: 'a;

            fn format(&self) -> Self::Format<'_> {
                self.as_ref().map(|value| value.format())
            }
        }

        /// Used to convert this object into an object that can be formatted.
        ///
        /// The difference to [AsFormat] is that this trait takes ownership of `self`.
        pub(crate) trait IntoFormat<Context> {
            type Format: $crate::Format<Context>;

            fn into_format(self) -> Self::Format;
        }

        impl<T, Context> IntoFormat<Context> for $crate::rowan::SyntaxResult<T>
        where
            T: IntoFormat<Context>,
        {
            type Format = $crate::rowan::SyntaxResult<T::Format>;

            fn into_format(self) -> Self::Format {
                self.map(IntoFormat::into_format)
            }
        }

        /// Implement [IntoFormat] for [Option] when `T` implements [IntoFormat]
        ///
        /// Allows you to call format on optional AST fields without having to unwrap the field first.
        impl<T, Context> IntoFormat<Context> for Option<T>
        where
            T: IntoFormat<Context>,
        {
            type Format = Option<T::Format>;

            fn into_format(self) -> Self::Format {
                self.map(IntoFormat::into_format)
            }
        }

        /// Formatting specific [Iterator] extensions
        pub(crate) trait FormattedIterExt {
            /// Converts every item to an object that knows how to format it.
            fn formatted<Context>(self) -> FormattedIter<Self, Self::Item, Context>
            where
                Self: Iterator + Sized,
                Self::Item: IntoFormat<Context>,
            {
                FormattedIter {
                    inner: self,
                    options: ::std::marker::PhantomData,
                }
            }
        }

        impl<I> FormattedIterExt for I where I: ::std::iter::Iterator {}

        pub(crate) struct FormattedIter<Iter, Item, Context>
        where
            Iter: Iterator<Item = Item>,
        {
            inner: Iter,
            options: ::std::marker::PhantomData<Context>,
        }

        impl<Iter, Item, Context> ::std::iter::Iterator for FormattedIter<Iter, Item, Context>
        where
            Iter: Iterator<Item = Item>,
            Item: IntoFormat<Context>,
        {
            type Item = Item::Format;

            fn next(&mut self) -> Option<Self::Item> {
                Some(self.inner.next()?.into_format())
            }
        }

        impl<Iter, Item, Context> ::std::iter::FusedIterator for FormattedIter<Iter, Item, Context>
        where
            Iter: ::std::iter::FusedIterator<Item = Item>,
            Item: IntoFormat<Context>,
        {
        }

        impl<Iter, Item, Context> ::std::iter::ExactSizeIterator
            for FormattedIter<Iter, Item, Context>
        where
            Iter: Iterator<Item = Item> + ::std::iter::ExactSizeIterator,
            Item: IntoFormat<Context>,
        {
        }
    };
}
