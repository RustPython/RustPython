use crate::bytecode::ConstantData;
use alloc::boxed::Box;
use rustpython_wtf8::Wtf8;

/// A Python source range with signed line and column coordinates.
///
/// Unlike a parser text range, this preserves absent coordinates (negative
/// values), as well as line zero used by synthetic RESUME instructions.
/// Columns are zero-based; positive line numbers are one-based.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceLocationRange {
    pub line: i32,
    pub end_line: i32,
    pub col: i32,
    pub end_col: i32,
}

/// Location metadata shared by AST conversion and code generation.
///
/// Numeric IDs occupy Ruff's top-level node identity range. Keeping the store
/// independent of Ruff allows AST-only VM builds without the codegen crate.
#[derive(Default, Debug)]
pub struct AstLocations {
    locations: alloc::collections::BTreeMap<u32, SourceLocationRange>,
    next_index: u32,
    // Only Python-supplied NaN constants need identity in addition to value.
    non_reflexive_constants: alloc::collections::BTreeMap<u32, u32>,
    // Ruff's UTF-8 strings cannot carry Python's lone surrogates.
    wtf8_constants: alloc::collections::BTreeMap<u32, ConstantData>,
    // Constant.kind can contain arbitrary Python Unicode, not just Ruff prefixes.
    constant_kinds: alloc::collections::BTreeMap<u32, AstConstantKind>,
}

/// The validated Constant.kind field from a Python-provided AST.
#[derive(Debug)]
pub enum AstConstantKind {
    Text(Box<Wtf8>),
    Bytes(Box<[u8]>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AstLocationError {
    ConflictingLocation,
    ExhaustedNodeIdentities,
    CoordinateOverflow,
}

impl AstLocations {
    // Ruff reserves the upper two bits for sub-AST levels and sentinel IDs.
    pub const MAX_ID: u32 = (1 << 30) - 1;

    pub fn allocate(
        &mut self,
        location: Option<SourceLocationRange>,
    ) -> Result<u32, AstLocationError> {
        if self.next_index > Self::MAX_ID {
            return Err(AstLocationError::ExhaustedNodeIdentities);
        }
        let id = self.next_index;
        self.next_index = self
            .next_index
            .checked_add(1)
            .ok_or(AstLocationError::ExhaustedNodeIdentities)?;
        if let Some(location) = location {
            self.insert(id, location)?;
        }
        Ok(id)
    }

    /// Record the same origin for occurrences of one Python NaN constant.
    pub fn set_non_reflexive_constant_origin(&mut self, node: u32, origin: u32) {
        self.non_reflexive_constants.insert(node, origin);
    }

    #[must_use]
    pub fn non_reflexive_constant_origin(&self, node: u32) -> Option<u32> {
        self.non_reflexive_constants.get(&node).copied()
    }

    pub fn set_wtf8_constant(&mut self, node: u32, value: ConstantData) {
        self.wtf8_constants.insert(node, value);
    }

    #[must_use]
    pub fn wtf8_constant(&self, node: u32) -> Option<&ConstantData> {
        self.wtf8_constants.get(&node)
    }

    pub fn set_constant_kind(&mut self, node: u32, kind: AstConstantKind) {
        self.constant_kinds.insert(node, kind);
    }

    #[must_use]
    pub fn constant_kind(&self, node: u32) -> Option<&AstConstantKind> {
        self.constant_kinds.get(&node)
    }

    /// An inherited identity may be shared only with identical coordinates.
    pub fn insert(
        &mut self,
        id: u32,
        location: SourceLocationRange,
    ) -> Result<(), AstLocationError> {
        if id > Self::MAX_ID {
            return Err(AstLocationError::ExhaustedNodeIdentities);
        }
        if let Some(previous) = self.locations.get(&id) {
            return if *previous == location {
                Ok(())
            } else {
                Err(AstLocationError::ConflictingLocation)
            };
        }
        self.locations.insert(id, location);
        self.next_index = self.next_index.max(id + 1);
        Ok(())
    }

    #[must_use]
    pub fn get(&self, id: u32) -> Option<SourceLocationRange> {
        self.locations.get(&id).copied()
    }
}
