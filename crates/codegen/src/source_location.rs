//! Explicit locations supplied by Python AST objects.
//!
//! Parser input continues to resolve its text ranges through the source file.
//! AST input needs node identity because absent columns and a real column zero
//! can produce the same normalized text range.

use ruff_python_ast::HasNodeIndex;
use ruff_text_size::{Ranged, TextRange};
use rustpython_compiler_core::{AstLocations, PositionEncoding, SourceFile, SourceLocationRange};

/// NONE is a shared placeholder and can never identify semantic coordinates.
pub(crate) fn node_location(
    locations: &AstLocations,
    node: &impl HasNodeIndex,
) -> Option<SourceLocationRange> {
    locations.get(node.node_index().load().as_u32()?)
}

/// Identity of a parsed or synthetic AST node. A source range alone is
/// insufficient because Python AST input can assign identical coordinates
/// to different nodes.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct AstNodeKey {
    range: TextRange,
    node_index: Option<u32>,
}

impl AstNodeKey {
    pub(crate) fn new(node: &(impl Ranged + HasNodeIndex)) -> Self {
        Self {
            range: node.range(),
            node_index: node.node_index().load().as_u32(),
        }
    }
}

/// Navigation range and semantic coordinates must be saved/restored together.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompilerSourceSpan {
    pub range: TextRange,
    pub location: Option<SourceLocationRange>,
}

impl CompilerSourceSpan {
    pub(crate) fn is_artificial(self) -> bool {
        self.location.map_or_else(
            || self.range == TextRange::default(),
            |location| location.line < 0,
        )
    }

    pub(crate) const fn parsed(range: TextRange) -> Self {
        Self {
            range,
            location: None,
        }
    }
}

impl From<TextRange> for CompilerSourceSpan {
    fn from(range: TextRange) -> Self {
        Self::parsed(range)
    }
}

/// Use Python AST coordinates when supplied, otherwise Ruff's UTF-8 text range.
pub(crate) fn signed_location(
    source_file: &SourceFile,
    span: CompilerSourceSpan,
) -> SourceLocationRange {
    if let Some(location) = span.location {
        return location;
    }
    let source = source_file.to_source_code();
    let start = source.source_location(span.range.start(), PositionEncoding::Utf8);
    let end = source.source_location(span.range.end(), PositionEncoding::Utf8);
    let signed = |value| i32::try_from(value).unwrap_or(i32::MAX);
    SourceLocationRange {
        line: signed(start.line.get()),
        end_line: signed(end.line.get()),
        col: signed(start.character_offset.get()) - 1,
        end_col: signed(end.character_offset.get()) - 1,
    }
}
