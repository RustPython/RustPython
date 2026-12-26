use super::*;
use crate::builtins::{PyComplex, PyFrozenSet, PyIntRef, PyTuple};
use ast::str_prefix::StringLiteralPrefix;
use rustpython_bigint::BigInt;
use rustpython_codegen::compile::ruff_int_to_bigint;
use rustpython_common::wtf8::Wtf8Buf;
use rustpython_compiler_core::{AstConstantKind, bytecode::ConstantData};

#[derive(Debug)]
pub(super) struct Constant {
    pub(super) node_index: ast::AtomicNodeIndex,
    pub(super) range: TextRange,
    pub(super) value: ConstantLiteral,
    invalid_type: Option<String>,
}

impl Constant {
    pub(super) fn new_str(
        value: impl Into<Wtf8Buf>,
        prefix: StringLiteralPrefix,
        range: TextRange,
    ) -> Self {
        let value = value.into();
        Self {
            node_index: ast::AtomicNodeIndex::NONE,
            range,
            value: ConstantLiteral::Str { value, prefix },
            invalid_type: None,
        }
    }

    pub(super) fn new_int(value: ast::Int, range: TextRange) -> Self {
        Self {
            node_index: ast::AtomicNodeIndex::NONE,
            range,
            value: ConstantLiteral::Int(ruff_int_to_bigint(&value).unwrap()),
            invalid_type: None,
        }
    }

    pub(super) const fn new_float(value: f64, range: TextRange) -> Self {
        Self {
            node_index: ast::AtomicNodeIndex::NONE,
            range,
            value: ConstantLiteral::Float(value),
            invalid_type: None,
        }
    }

    pub(super) const fn new_complex(real: f64, imag: f64, range: TextRange) -> Self {
        Self {
            node_index: ast::AtomicNodeIndex::NONE,
            range,
            value: ConstantLiteral::Complex { real, imag },
            invalid_type: None,
        }
    }

    pub(super) const fn new_bytes(value: Box<[u8]>, range: TextRange) -> Self {
        Self {
            node_index: ast::AtomicNodeIndex::NONE,
            range,
            value: ConstantLiteral::Bytes(value),
            invalid_type: None,
        }
    }

    pub(super) const fn new_bool(value: bool, range: TextRange) -> Self {
        Self {
            node_index: ast::AtomicNodeIndex::NONE,
            range,
            value: ConstantLiteral::Bool(value),
            invalid_type: None,
        }
    }

    pub(super) const fn new_none(range: TextRange) -> Self {
        Self {
            node_index: ast::AtomicNodeIndex::NONE,
            range,
            value: ConstantLiteral::None,
            invalid_type: None,
        }
    }

    pub(super) const fn new_ellipsis(range: TextRange) -> Self {
        Self {
            node_index: ast::AtomicNodeIndex::NONE,
            range,
            value: ConstantLiteral::Ellipsis,
            invalid_type: None,
        }
    }

    pub(crate) fn into_expr(self) -> ast::Expr {
        let Self {
            node_index,
            range,
            value,
            invalid_type,
        } = self;
        let kind = constant_literal_kind(&value);
        ast::Expr::Constant(ast::ExprConstant {
            node_index,
            range,
            value: constant_data_to_ast_constant_value(constant_literal_to_constant_data(value)),
            kind,
            invalid_type: invalid_type.map(String::into_boxed_str),
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ConstantLiteral {
    None,
    Bool(bool),
    Str {
        value: Wtf8Buf,
        prefix: StringLiteralPrefix,
    },
    Bytes(Box<[u8]>),
    Int(BigInt),
    Tuple(Vec<Self>),
    FrozenSet(Vec<Self>),
    Float(f64),
    Complex {
        real: f64,
        imag: f64,
    },
    Ellipsis,
}

impl Constant {
    pub(super) fn record_wtf8_value(&self, source_file: &AstSourceContext, range: AstNodeRange) {
        if source_file.needs_wtf8_constants() && self.value.contains_surrogate() {
            source_file
                .record_wtf8_constant(range, constant_literal_to_constant_data(self.value.clone()));
        }
    }
}

impl ConstantLiteral {
    fn contains_surrogate(&self) -> bool {
        match self {
            Self::Str { value, .. } => value.as_str().is_err(),
            Self::Tuple(values) | Self::FrozenSet(values) => {
                values.iter().any(Self::contains_surrogate)
            }
            _ => false,
        }
    }
}

pub(super) fn invalid_constant_type(expr: &ast::Expr) -> Option<Box<str>> {
    match expr {
        ast::Expr::Constant(expr) => expr.invalid_type.clone(),
        _ => None,
    }
}

pub(super) fn runtime_string_from_pyobject(
    vm: &VirtualMachine,
    object: &PyObject,
) -> (Option<Box<str>>, Option<Vec<u8>>) {
    runtime_string_from_object(vm, object)
}

pub(super) fn runtime_string_object(
    vm: &VirtualMachine,
    value: Option<Box<str>>,
    bytes: Option<Vec<u8>>,
) -> Option<PyObjectRef> {
    runtime_string_to_object(vm, value, bytes)
}

pub(super) fn expr_constant_to_object(
    vm: &VirtualMachine,
    source_file: &AstSourceContext,
    expr: ast::ExprConstant,
) -> PyObjectRef {
    let ast::ExprConstant {
        node_index,
        range,
        value,
        kind,
        invalid_type: _,
    } = expr;
    // CPython's ast2obj_constant takes another reference to the original
    // object. A newly folded Constant has a non-Constant input node ID and
    // therefore takes the ordinary value conversion path.
    let (constant, kind) = match source_file.roundtrip_constant(node_index.load()) {
        Some(input) => (input.value, input.kind.unwrap_or_else(|| vm.ctx.none())),
        None => (
            constant_data_to_object(vm, ast_constant_value_to_constant_data(value)),
            kind.map_or_else(|| vm.ctx.none(), |kind| vm.ctx.new_str(kind).into()),
        ),
    };
    let node = NodeAst
        .into_ref_with_type(vm, pyast::NodeExprConstant::static_type().to_owned())
        .unwrap();
    let dict = node.as_object().dict().unwrap();
    dict.set_item("value", constant, vm).unwrap();
    dict.set_item("kind", kind, vm).unwrap();
    node_add_location_for_node(&dict, range, vm, source_file, node_index.load());
    node.into()
}

pub(super) fn runtime_interpolation_object(
    vm: &VirtualMachine,
    str: Option<ast::ConstantValue>,
    format_spec: Option<Box<ast::Expr>>,
) -> Option<(PyObjectRef, Option<Box<ast::Expr>>)> {
    let str = str?;
    Some((
        constant_data_to_object(vm, ast_constant_value_to_constant_data(str)),
        format_spec,
    ))
}

pub(super) fn runtime_stmt_type_comment_object(
    vm: &VirtualMachine,
    value: Option<Box<str>>,
    bytes: Option<Vec<u8>>,
) -> Option<PyObjectRef> {
    runtime_string_object(vm, value, bytes)
}

fn constant_literal_to_constant_data(value: ConstantLiteral) -> ConstantData {
    match value {
        ConstantLiteral::None => ConstantData::None,
        ConstantLiteral::Bool(value) => ConstantData::Boolean { value },
        ConstantLiteral::Str { value, .. } => ConstantData::Str { value },
        ConstantLiteral::Bytes(value) => ConstantData::Bytes {
            value: value.into_vec(),
        },
        ConstantLiteral::Int(value) => ConstantData::Integer { value },
        ConstantLiteral::Tuple(value) => ConstantData::Tuple {
            elements: value
                .into_iter()
                .map(constant_literal_to_constant_data)
                .collect(),
        },
        ConstantLiteral::FrozenSet(value) => ConstantData::Frozenset {
            elements: value
                .into_iter()
                .map(constant_literal_to_constant_data)
                .collect(),
        },
        ConstantLiteral::Float(value) => ConstantData::Float { value },
        ConstantLiteral::Complex { real, imag } => ConstantData::Complex {
            value: num_complex::Complex::new(real, imag),
        },
        ConstantLiteral::Ellipsis => ConstantData::Ellipsis,
    }
}

fn constant_literal_kind(value: &ConstantLiteral) -> Option<Box<str>> {
    match value {
        ConstantLiteral::Str {
            prefix: StringLiteralPrefix::Unicode,
            ..
        } => Some("u".into()),
        _ => None,
    }
}

pub(super) fn constant_data_to_ast_constant_value(value: ConstantData) -> ast::ConstantValue {
    match value {
        ConstantData::None => ast::ConstantValue::None,
        ConstantData::Boolean { value } => ast::ConstantValue::Boolean(value),
        ConstantData::Str { value } => ast::ConstantValue::Str(value.to_string().into_boxed_str()),
        ConstantData::Bytes { value } => ast::ConstantValue::Bytes(value.into_boxed_slice()),
        ConstantData::Integer { value } => ast::ConstantValue::Integer(value.to_string().into()),
        ConstantData::Tuple { elements } => ast::ConstantValue::Tuple(
            elements
                .into_iter()
                .map(constant_data_to_ast_constant_value)
                .collect(),
        ),
        ConstantData::Frozenset { elements } => ast::ConstantValue::Frozenset(
            elements
                .into_iter()
                .map(constant_data_to_ast_constant_value)
                .collect(),
        ),
        ConstantData::Float { value } => ast::ConstantValue::Float(value),
        ConstantData::Complex { value } => ast::ConstantValue::Complex {
            real: value.re,
            imag: value.im,
        },
        ConstantData::Ellipsis => ast::ConstantValue::Ellipsis,
        ConstantData::Code { .. } | ConstantData::Slice { .. } => {
            unreachable!("ast.Constant values cannot contain code objects or slices")
        }
    }
}

pub(super) fn ast_constant_value_to_constant_data(value: ast::ConstantValue) -> ConstantData {
    match value {
        ast::ConstantValue::None => ConstantData::None,
        ast::ConstantValue::Boolean(value) => ConstantData::Boolean { value },
        ast::ConstantValue::Str(value) => ConstantData::Str {
            value: value.to_string().into(),
        },
        ast::ConstantValue::Bytes(value) => ConstantData::Bytes {
            value: value.into_vec(),
        },
        ast::ConstantValue::Integer(value) => ConstantData::Integer {
            value: value
                .parse()
                .expect("RustPython ast.Constant integer values are decimal integers"),
        },
        ast::ConstantValue::Tuple(elements) => ConstantData::Tuple {
            elements: elements
                .into_iter()
                .map(ast_constant_value_to_constant_data)
                .collect(),
        },
        ast::ConstantValue::Frozenset(elements) => ConstantData::Frozenset {
            elements: elements
                .into_iter()
                .map(ast_constant_value_to_constant_data)
                .collect(),
        },
        ast::ConstantValue::Float(value) => ConstantData::Float { value },
        ast::ConstantValue::Complex { real, imag } => ConstantData::Complex {
            value: num_complex::Complex::new(real, imag),
        },
        ast::ConstantValue::Ellipsis => ConstantData::Ellipsis,
    }
}

pub(super) fn constant_object_to_constant_data(
    vm: &VirtualMachine,
    value_object: PyObjectRef,
) -> PyResult<ConstantData> {
    let value = ConstantLiteral::from_object(vm, value_object)?;
    Ok(constant_literal_to_constant_data(value))
}

fn runtime_string_from_object(
    vm: &VirtualMachine,
    object: &PyObject,
) -> (Option<Box<str>>, Option<Vec<u8>>) {
    if object.class().is(vm.ctx.types.str_type) {
        (
            Some(
                object
                    .try_to_value::<String>(vm)
                    .expect("AST string field was validated as str")
                    .into_boxed_str(),
            ),
            None,
        )
    } else {
        (
            None,
            Some(
                object
                    .try_to_value::<Vec<u8>>(vm)
                    .expect("AST string field was validated as bytes"),
            ),
        )
    }
}

fn runtime_string_to_object(
    vm: &VirtualMachine,
    value: Option<Box<str>>,
    bytes: Option<Vec<u8>>,
) -> Option<PyObjectRef> {
    if let Some(bytes) = bytes {
        Some(vm.ctx.new_bytes(bytes).into())
    } else {
        value.map(|value| vm.ctx.new_str(value).into())
    }
}

fn first_invalid_constant_type(vm: &VirtualMachine, value_object: &PyObject) -> PyResult<String> {
    let cls = value_object.class();
    let class_name = cls.name().to_owned();
    if cls.is(vm.ctx.types.tuple_type) {
        vm.with_recursion(" during compilation", || {
            let tuple = value_object
                .to_owned()
                .downcast::<PyTuple>()
                .map_err(|obj| {
                    vm.new_type_error(format!(
                        "Expected type {}, not {}",
                        PyTuple::static_type().name(),
                        obj.class().name()
                    ))
                })?;
            for item in tuple.as_slice() {
                if let Some(invalid_type) = first_invalid_constant_type_opt(vm, item)? {
                    return Ok(invalid_type);
                }
            }
            Ok(class_name)
        })
    } else if cls.is(vm.ctx.types.frozenset_type) {
        vm.with_recursion(" during compilation", || {
            let set = value_object.to_owned().downcast::<PyFrozenSet>().unwrap();
            for item in set.elements() {
                if let Some(invalid_type) = first_invalid_constant_type_opt(vm, &item)? {
                    return Ok(invalid_type);
                }
            }
            Ok(class_name)
        })
    } else {
        Ok(class_name)
    }
}

fn first_invalid_constant_type_opt(
    vm: &VirtualMachine,
    value_object: &PyObject,
) -> PyResult<Option<String>> {
    let cls = value_object.class();
    if cls.is(vm.ctx.types.none_type)
        || cls.is(vm.ctx.types.bool_type)
        || cls.is(vm.ctx.types.str_type)
        || cls.is(vm.ctx.types.bytes_type)
        || cls.is(vm.ctx.types.int_type)
        || cls.is(vm.ctx.types.float_type)
        || cls.is(vm.ctx.types.complex_type)
        || cls.is(vm.ctx.types.ellipsis_type)
    {
        return Ok(None);
    }
    if cls.is(vm.ctx.types.tuple_type) || cls.is(vm.ctx.types.frozenset_type) {
        return first_invalid_constant_type(vm, value_object).map(Some);
    }
    Ok(Some(cls.name().to_owned()))
}

fn constant_data_to_object(vm: &VirtualMachine, constant: ConstantData) -> PyObjectRef {
    match constant {
        ConstantData::None => vm.ctx.none(),
        ConstantData::Boolean { value } => vm.ctx.new_bool(value).to_pyobject(vm),
        ConstantData::Str { value } => vm.ctx.new_str(value.to_string()).to_pyobject(vm),
        ConstantData::Bytes { value } => vm.ctx.new_bytes(value).to_pyobject(vm),
        ConstantData::Integer { value } => vm.ctx.new_int(value).into(),
        ConstantData::Tuple { elements } => {
            let value = elements
                .into_iter()
                .map(|c| constant_data_to_object(vm, c))
                .collect();
            vm.ctx.new_tuple(value).to_pyobject(vm)
        }
        ConstantData::Frozenset { elements } => PyFrozenSet::from_iter(
            vm,
            elements.into_iter().map(|c| constant_data_to_object(vm, c)),
        )
        .unwrap()
        .into_pyobject(vm),
        ConstantData::Float { value } => vm.ctx.new_float(value).into(),
        ConstantData::Complex { value } => vm.ctx.new_complex(value).into(),
        ConstantData::Ellipsis => vm.ctx.ellipsis.clone().into(),
        ConstantData::Code { .. } | ConstantData::Slice { .. } => {
            unreachable!("ast.Constant values cannot contain code objects or slices")
        }
    }
}

// constructor
pub(super) fn constant_from_object_with_range(
    vm: &VirtualMachine,
    source_file: &AstSourceContext,
    object: &PyObject,
    range: AstNodeRange,
) -> PyResult<Constant> {
    let value_object = get_node_field(vm, object, "value", "Constant")?;
    let (value, invalid_type) = match ConstantLiteral::from_object(vm, value_object.clone()) {
        Ok(value) => (value, None),
        Err(_) => (
            ConstantLiteral::None,
            Some(first_invalid_constant_type(vm, &value_object)?),
        ),
    };
    // Keep the original object for AST-to-AST round trips. CPython's
    // annotation unparser writes this field before repr(value), except for
    // Ellipsis. Its Unicode writer uses str() for an exact bytes field.
    let kind = get_ast_string_field_opt(vm, object, "kind")?;
    if invalid_type.is_none() {
        if let Some(kind) = &kind
            && !matches!(&value, ConstantLiteral::Ellipsis)
        {
            let kind = if let Some(text) = kind.downcast_ref::<crate::builtins::PyStr>() {
                AstConstantKind::Text(text.as_wtf8().into())
            } else {
                let bytes = kind
                    .downcast_ref::<crate::builtins::PyBytes>()
                    .expect("AST kind field was validated as str or bytes");
                AstConstantKind::Bytes(bytes.as_bytes().into())
            };
            source_file.record_constant_kind(range, kind);
        }
        source_file.record_roundtrip_constant(range, &value_object, kind);
    }

    if match &value {
        ConstantLiteral::Float(value) => value.is_nan(),
        ConstantLiteral::Complex { real, imag } => real.is_nan() || imag.is_nan(),
        _ => false,
    } {
        source_file.mark_non_reflexive_constant(range, value_object);
    }

    Ok(Constant {
        node_index: range.node_index(),
        range: range.range,
        value,
        invalid_type,
    })
}

impl Node for Constant {
    fn ast_to_object(self, vm: &VirtualMachine, source_file: &AstSourceContext) -> PyObjectRef {
        let Self {
            node_index,
            range,
            value,
            invalid_type: _,
        } = self;
        let node = NodeAst
            .into_ref_with_type(vm, pyast::NodeExprConstant::static_type().to_owned())
            .unwrap();
        let (value, kind) = match source_file.roundtrip_constant(node_index.load()) {
            Some(input) => (input.value, input.kind.unwrap_or_else(|| vm.ctx.none())),
            None => {
                let kind = constant_literal_kind(&value)
                    .map_or_else(|| vm.ctx.none(), |kind| vm.ctx.new_str(kind).into());
                (value.into_object(vm), kind)
            }
        };
        let dict = node.as_object().dict().unwrap();
        dict.set_item("value", value, vm).unwrap();
        dict.set_item("kind", kind, vm).unwrap();
        node_add_location_for_node(&dict, range, vm, source_file, node_index.load());
        node.into()
    }

    fn ast_from_object(
        vm: &VirtualMachine,
        source_file: &AstSourceContext,
        object: PyObjectRef,
    ) -> PyResult<Self> {
        let range = range_from_object(vm, source_file, &object, "Constant")?;
        constant_from_object_with_range(vm, source_file, &object, range)
    }
}

impl ConstantLiteral {
    fn into_object(self, vm: &VirtualMachine) -> PyObjectRef {
        match self {
            Self::None => vm.ctx.none(),
            Self::Bool(value) => vm.ctx.new_bool(value).to_pyobject(vm),
            Self::Str { value, .. } => vm.ctx.new_str(value).to_pyobject(vm),
            Self::Bytes(value) => vm.ctx.new_bytes(value.into()).to_pyobject(vm),
            Self::Int(value) => vm.ctx.new_int(value).into(),
            Self::Tuple(value) => {
                let value = value.into_iter().map(|c| c.into_object(vm)).collect();
                vm.ctx.new_tuple(value).to_pyobject(vm)
            }
            Self::FrozenSet(value) => {
                PyFrozenSet::from_iter(vm, value.into_iter().map(|c| c.into_object(vm)))
                    .unwrap()
                    .into_pyobject(vm)
            }
            Self::Float(value) => vm.ctx.new_float(value).into(),
            Self::Complex { real, imag } => vm
                .ctx
                .new_complex(num_complex::Complex::new(real, imag))
                .into(),
            Self::Ellipsis => vm.ctx.ellipsis.clone().into(),
        }
    }

    fn from_object(vm: &VirtualMachine, value_object: PyObjectRef) -> PyResult<Self> {
        let cls = value_object.class();
        let value = if cls.is(vm.ctx.types.none_type) {
            Self::None
        } else if cls.is(vm.ctx.types.bool_type) {
            Self::Bool(if value_object.is(&vm.ctx.true_value) {
                true
            } else if value_object.is(&vm.ctx.false_value) {
                false
            } else {
                value_object.try_to_value(vm)?
            })
        } else if cls.is(vm.ctx.types.str_type) {
            Self::Str {
                value: value_object
                    .downcast_ref::<crate::builtins::PyStr>()
                    .expect("AST value field was checked to be a str")
                    .as_wtf8()
                    .to_owned(),
                prefix: StringLiteralPrefix::Empty,
            }
        } else if cls.is(vm.ctx.types.bytes_type) {
            Self::Bytes(value_object.try_to_value::<Vec<u8>>(vm)?.into())
        } else if cls.is(vm.ctx.types.int_type) {
            // An AST constant stores an integer value, not an unsigned source token.
            let value: PyIntRef = value_object.try_into_value(vm)?;
            Self::Int(value.as_bigint().clone())
        } else if cls.is(vm.ctx.types.tuple_type) {
            let tuple = value_object.downcast::<PyTuple>().map_err(|obj| {
                vm.new_type_error(format!(
                    "Expected type {}, not {}",
                    PyTuple::static_type().name(),
                    obj.class().name()
                ))
            })?;
            let tuple = tuple
                .into_iter()
                .map(|object| {
                    let object = object.clone();
                    vm.with_recursion(" during compilation", || Self::from_object(vm, object))
                })
                .collect::<PyResult<_>>()?;
            Self::Tuple(tuple)
        } else if cls.is(vm.ctx.types.frozenset_type) {
            let set = value_object.downcast::<PyFrozenSet>().unwrap();
            let elements = set
                .elements()
                .into_iter()
                .map(|object| {
                    vm.with_recursion(" during compilation", || Self::from_object(vm, object))
                })
                .collect::<PyResult<_>>()?;
            Self::FrozenSet(elements)
        } else if cls.is(vm.ctx.types.float_type) {
            let float = value_object.try_into_value(vm)?;
            Self::Float(float)
        } else if cls.is(vm.ctx.types.complex_type) {
            let complex = value_object.try_complex(vm)?;
            let complex = match complex {
                None => {
                    return Err(vm.new_type_error(format!(
                        "Expected type {}, not {}",
                        PyComplex::static_type().name(),
                        value_object.class().name()
                    )));
                }
                Some((value, _was_coerced)) => value,
            };
            Self::Complex {
                real: complex.re,
                imag: complex.im,
            }
        } else if cls.is(vm.ctx.types.ellipsis_type) {
            Self::Ellipsis
        } else {
            return Err(vm.new_type_error(format!(
                "got an invalid type in Constant: {}",
                value_object.class().name()
            )));
        };
        Ok(value)
    }
}

pub(super) fn number_literal_to_object(
    vm: &VirtualMachine,
    source_file: &AstSourceContext,
    constant: ast::ExprNumberLiteral,
) -> PyObjectRef {
    let ast::ExprNumberLiteral {
        node_index,
        range,
        value,
        ..
    } = constant;
    let mut c = match value {
        ast::Number::Int(n) => Constant::new_int(n, range),
        ast::Number::Float(n) => Constant::new_float(n, range),
        ast::Number::Complex { real, imag } => Constant::new_complex(real, imag, range),
    };
    c.node_index = node_index;
    c.ast_to_object(vm, source_file)
}

pub(super) fn string_literal_to_object(
    vm: &VirtualMachine,
    source_file: &AstSourceContext,
    constant: ast::ExprStringLiteral,
) -> PyObjectRef {
    let ast::ExprStringLiteral {
        node_index,
        range,
        value,
        ..
    } = constant;
    let prefix = value
        .iter()
        .next()
        .map_or(StringLiteralPrefix::Empty, |part| {
            rustpython_codegen::string_literal_ast_prefix(source_file, part)
        });
    let value = rustpython_codegen::string_literal_value(source_file, &value);
    let mut c = Constant::new_str(value, prefix, range);
    c.node_index = node_index;
    c.ast_to_object(vm, source_file)
}

pub(super) fn bytes_literal_to_object(
    vm: &VirtualMachine,
    source_file: &AstSourceContext,
    constant: ast::ExprBytesLiteral,
) -> PyObjectRef {
    let ast::ExprBytesLiteral {
        node_index,
        range,
        value,
        ..
    } = constant;
    let bytes = value.as_slice().iter().flat_map(|b| b.value.iter());
    let mut c = Constant::new_bytes(bytes.copied().collect(), range);
    c.node_index = node_index;
    c.ast_to_object(vm, source_file)
}

pub(super) fn boolean_literal_to_object(
    vm: &VirtualMachine,
    source_file: &AstSourceContext,
    constant: ast::ExprBooleanLiteral,
) -> PyObjectRef {
    let ast::ExprBooleanLiteral {
        node_index,
        range,
        value,
        ..
    } = constant;
    let mut c = Constant::new_bool(value, range);
    c.node_index = node_index;
    c.ast_to_object(vm, source_file)
}

pub(super) fn none_literal_to_object(
    vm: &VirtualMachine,
    source_file: &AstSourceContext,
    constant: ast::ExprNoneLiteral,
) -> PyObjectRef {
    let ast::ExprNoneLiteral {
        node_index, range, ..
    } = constant;
    let mut c = Constant::new_none(range);
    c.node_index = node_index;
    c.ast_to_object(vm, source_file)
}

pub(super) fn ellipsis_literal_to_object(
    vm: &VirtualMachine,
    source_file: &AstSourceContext,
    constant: ast::ExprEllipsisLiteral,
) -> PyObjectRef {
    let ast::ExprEllipsisLiteral {
        node_index, range, ..
    } = constant;
    let mut c = Constant::new_ellipsis(range);
    c.node_index = node_index;
    c.ast_to_object(vm, source_file)
}
