//! Per-conversion metadata for Python AST input and output.

use crate::{AsObject, PyObjectRef, PyResult, VirtualMachine};
use alloc::collections::{BTreeMap, BTreeSet};
use core::{cell::RefCell, ops::Deref};
use ruff_python_ast::{AtomicNodeIndex, NodeIndex};
use ruff_text_size::TextRange;
use rustpython_compiler_core::{AstConstantKind, AstLocations, SourceFile, SourceLocationRange};

pub(super) struct AstSourceContext {
    // Only AST-to-AST compilation needs original input objects on output.
    roundtrip_constants: Option<RefCell<BTreeMap<u32, RoundtripConstant>>>,
    source_file: SourceFile,
    // Parser output normalizes Ruff string parts even if preprocessing
    // attached exact coordinates to generated nodes.
    parser_output: bool,
    locations: RefCell<Option<AstLocations>>,
    formatted_values: RefCell<BTreeSet<u32>>,
    interpolation_strings: Option<RefCell<BTreeMap<u32, PyObjectRef>>>,
    constant_origins: Option<RefCell<BTreeMap<usize, (u32, PyObjectRef)>>>,
}

#[derive(Clone)]
pub(super) struct RoundtripConstant {
    pub(super) value: PyObjectRef,
    pub(super) kind: Option<PyObjectRef>,
}

#[derive(Clone, Copy)]
pub(super) struct AstNodeRange {
    pub range: TextRange,
    pub index: NodeIndex,
}

impl AstNodeRange {
    pub(super) fn node_index(self) -> AtomicNodeIndex {
        let index = AtomicNodeIndex::NONE;
        index.set(self.index);
        index
    }
}

impl AstSourceContext {
    pub(super) fn new(source_file: SourceFile) -> Self {
        Self {
            roundtrip_constants: None,
            source_file,
            parser_output: false,
            locations: RefCell::new(None),
            formatted_values: RefCell::new(BTreeSet::new()),
            interpolation_strings: None,
            constant_origins: None,
        }
    }

    #[cfg(feature = "codegen")]
    pub(super) fn for_compiler_input(source_file: SourceFile) -> Self {
        Self {
            constant_origins: Some(RefCell::default()),
            ..Self::new(source_file)
        }
    }

    pub(super) fn mark_non_reflexive_constant(&self, range: AstNodeRange, object: PyObjectRef) {
        let Some(origins) = &self.constant_origins else {
            return;
        };
        let Some(node) = range.index.as_u32() else {
            return;
        };
        // Keep the object alive across AST getters, which may create new values.
        // Only the first node's ordinal, not its object's address, reaches codegen.
        let origin = origins
            .borrow_mut()
            .entry(object.get_id())
            .or_insert_with(|| (node, object.clone()))
            .0;
        self.locations
            .borrow_mut()
            .get_or_insert_default()
            .set_non_reflexive_constant_origin(node, origin);
    }

    pub(super) fn needs_wtf8_constants(&self) -> bool {
        self.constant_origins.is_some() || self.roundtrip_constants.is_some()
    }

    pub(super) fn record_wtf8_constant(
        &self,
        range: AstNodeRange,
        value: rustpython_compiler_core::bytecode::ConstantData,
    ) {
        if let Some(node) = range.index.as_u32() {
            self.locations
                .borrow_mut()
                .get_or_insert_default()
                .set_wtf8_constant(node, value);
        }
    }

    pub(super) fn record_constant_kind(&self, range: AstNodeRange, kind: AstConstantKind) {
        if let Some(node) = range.index.as_u32() {
            self.locations
                .borrow_mut()
                .get_or_insert_default()
                .set_constant_kind(node, kind);
        }
    }

    pub(super) fn for_parser_output(source_file: SourceFile) -> Self {
        Self {
            parser_output: true,
            ..Self::new(source_file)
        }
    }

    pub(super) fn retain_interpolation_string(
        &self,
        index: NodeIndex,
        value: &PyObjectRef,
    ) -> bool {
        let (Some(strings), Some(id)) = (&self.interpolation_strings, index.as_u32()) else {
            return false;
        };
        strings.borrow_mut().insert(id, value.clone());
        true
    }

    pub(super) fn interpolation_string(&self, index: NodeIndex) -> Option<PyObjectRef> {
        self.interpolation_strings
            .as_ref()?
            .borrow()
            .get(&index.as_u32()?)
            .cloned()
    }

    /// Coordinates have already been read and validated by the caller. The
    /// metadata borrow cannot span Python getters or recursive node conversion.
    pub(super) fn register(
        &self,
        vm: &VirtualMachine,
        range: TextRange,
        location: Option<SourceLocationRange>,
    ) -> PyResult<AstNodeRange> {
        let id = self
            .locations
            .borrow_mut()
            .get_or_insert_default()
            .allocate(location)
            .map_err(|_| vm.new_memory_error("too many AST location identities"))?;
        Ok(AstNodeRange {
            range,
            index: NodeIndex::from(id),
        })
    }

    // Ruff has no standalone FormattedValue expression. Remember which
    // singleton f-strings stand in for one during Python AST conversion.
    pub(super) fn mark_formatted_value(&self, range: AstNodeRange) {
        if let Some(id) = range.index.as_u32() {
            self.formatted_values.borrow_mut().insert(id);
        }
    }

    pub(super) fn is_formatted_value(&self, index: NodeIndex) -> bool {
        index
            .as_u32()
            .is_some_and(|id| self.formatted_values.borrow().contains(&id))
    }

    pub(super) fn location(&self, index: NodeIndex) -> Option<SourceLocationRange> {
        let id = index.as_u32()?;
        self.locations.borrow().as_ref()?.get(id)
    }

    pub(super) fn generated_wtf8_string(
        &self,
        index: NodeIndex,
    ) -> Option<rustpython_common::wtf8::Wtf8Buf> {
        let locations = self.locations.borrow();
        match locations.as_ref()?.wtf8_constant(index.as_u32()?)? {
            rustpython_compiler_core::bytecode::ConstantData::Str { value } => Some(value.clone()),
            _ => None,
        }
    }

    #[cfg(feature = "codegen")]
    pub(super) fn preprocess_locations(
        &self,
        f: impl FnOnce(&mut AstLocations) -> Result<(), rustpython_compiler_core::AstLocationError>,
    ) -> Result<(), rustpython_compiler_core::AstLocationError> {
        f(self.locations.borrow_mut().get_or_insert_default())
    }

    pub(super) fn has_ast_object_locations(&self) -> bool {
        !self.parser_output && self.locations.borrow().is_some()
    }

    #[cfg(feature = "codegen")]
    pub(super) fn for_ast_roundtrip(source_file: SourceFile) -> Self {
        Self {
            roundtrip_constants: Some(RefCell::default()),
            interpolation_strings: Some(RefCell::default()),
            ..Self::new(source_file)
        }
    }

    pub(super) fn record_roundtrip_constant(
        &self,
        range: AstNodeRange,
        value: &PyObjectRef,
        kind: Option<PyObjectRef>,
    ) {
        if let Some(values) = &self.roundtrip_constants
            && let Some(index) = range.index.as_u32()
        {
            // Node IDs, unlike locations, uniquely identify the input Constant.
            values.borrow_mut().insert(
                index,
                RoundtripConstant {
                    value: value.clone(),
                    kind,
                },
            );
        }
    }

    pub(super) fn roundtrip_constant(&self, index: NodeIndex) -> Option<RoundtripConstant> {
        let index = index.as_u32()?;
        self.roundtrip_constants
            .as_ref()?
            .borrow()
            .get(&index)
            .cloned()
    }

    pub(super) fn take_locations(&self) -> Option<AstLocations> {
        self.locations.borrow_mut().take()
    }
}

impl Deref for AstSourceContext {
    type Target = SourceFile;

    fn deref(&self) -> &Self::Target {
        &self.source_file
    }
}

impl Deref for AstNodeRange {
    type Target = TextRange;

    fn deref(&self) -> &Self::Target {
        &self.range
    }
}
