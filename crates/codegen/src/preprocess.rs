use alloc::{
    boxed::Box,
    string::{String, ToString},
    vec::Vec,
};
use rustpython_bigint::BigInt;

use ruff_python_ast::{
    self as ast, AtomicNodeIndex, ConversionFlag, Expr, ExprFString, FString, FStringFlags,
    FStringValue, HasNodeIndex, InterpolatedElement, InterpolatedStringElement,
    InterpolatedStringElements, InterpolatedStringFormatSpec, InterpolatedStringLiteralElement,
    Operator,
    visitor::transformer::{self, Transformer},
};
use ruff_text_size::{Ranged, TextRange};

use crate::{
    compile::{FutureFeature, ruff_int_to_bigint},
    error::{CodegenError, CodegenErrorType},
    string_literal_value,
};
use core::cell::{Cell, RefCell};
use rustpython_compiler_core::{
    AstLocationError, AstLocations, PositionEncoding, SourceFile, SourceLocationRange, bytecode,
};

use rustpython_literal::float::bigint_to_finite_float;
use rustpython_wtf8::Wtf8Buf;

const MAXDIGITS: usize = 3;
const F_LJUST: u8 = 1;

/// ast_preprocess.c ControlFlowInFinallyContext
#[derive(Clone, Copy)]
struct ControlFlowInFinallyContext {
    in_finally: bool,
    in_funcdef: bool,
    in_loop: bool,
}

/// ast_preprocess.c before_return
fn before_return<E>(
    contexts: &[ControlFlowInFinallyContext],
    stmt: &ast::Stmt,
    warn: &mut impl FnMut(&ast::Stmt, String) -> Result<(), E>,
) -> Result<(), E> {
    if let Some(ctx) = contexts.last()
        && ctx.in_finally
        && !ctx.in_funcdef
    {
        warn(stmt, "'return' in a 'finally' block".to_owned())?;
    }
    Ok(())
}

/// ast_preprocess.c before_loop_exit
fn before_loop_exit<E>(
    contexts: &[ControlFlowInFinallyContext],
    stmt: &ast::Stmt,
    kw: &str,
    warn: &mut impl FnMut(&ast::Stmt, String) -> Result<(), E>,
) -> Result<(), E> {
    if let Some(ctx) = contexts.last()
        && ctx.in_finally
        && !ctx.in_loop
    {
        warn(stmt, format!("'{kw}' in a 'finally' block"))?;
    }
    Ok(())
}

fn visit_body_with_control_flow_context<E>(
    body: &[ast::Stmt],
    contexts: &mut Vec<ControlFlowInFinallyContext>,
    warn: &mut impl FnMut(&ast::Stmt, String) -> Result<(), E>,
    in_finally: bool,
    in_funcdef: bool,
    in_loop: bool,
) -> Result<(), E> {
    contexts.push(ControlFlowInFinallyContext {
        in_finally,
        in_funcdef,
        in_loop,
    });
    visit_body_for_control_flow_in_finally(body, contexts, warn)?;
    contexts.pop();
    Ok(())
}

fn visit_body_for_control_flow_in_finally<E>(
    body: &[ast::Stmt],
    contexts: &mut Vec<ControlFlowInFinallyContext>,
    warn: &mut impl FnMut(&ast::Stmt, String) -> Result<(), E>,
) -> Result<(), E> {
    for stmt in body {
        visit_stmt_for_control_flow_in_finally(stmt, contexts, warn)?;
    }
    Ok(())
}

/// ast_preprocess.c astfold_stmt control-flow warning traversal.
fn visit_stmt_for_control_flow_in_finally<E>(
    stmt: &ast::Stmt,
    contexts: &mut Vec<ControlFlowInFinallyContext>,
    warn: &mut impl FnMut(&ast::Stmt, String) -> Result<(), E>,
) -> Result<(), E> {
    match stmt {
        ast::Stmt::FunctionDef(function) => {
            visit_body_with_control_flow_context(
                &function.body,
                contexts,
                warn,
                false,
                true,
                false,
            )?;
        }
        ast::Stmt::ClassDef(class) => {
            visit_body_for_control_flow_in_finally(&class.body, contexts, warn)?;
        }
        ast::Stmt::Return(_) => {
            before_return(contexts, stmt, warn)?;
        }
        ast::Stmt::For(for_stmt) => {
            visit_body_with_control_flow_context(
                &for_stmt.body,
                contexts,
                warn,
                false,
                false,
                true,
            )?;
            visit_body_for_control_flow_in_finally(&for_stmt.orelse, contexts, warn)?;
        }
        ast::Stmt::While(while_stmt) => {
            visit_body_with_control_flow_context(
                &while_stmt.body,
                contexts,
                warn,
                false,
                false,
                true,
            )?;
            visit_body_for_control_flow_in_finally(&while_stmt.orelse, contexts, warn)?;
        }
        ast::Stmt::If(if_stmt) => {
            visit_body_for_control_flow_in_finally(&if_stmt.body, contexts, warn)?;
            for clause in &if_stmt.elif_else_clauses {
                visit_body_for_control_flow_in_finally(&clause.body, contexts, warn)?;
            }
        }
        ast::Stmt::Try(try_stmt) => {
            visit_body_for_control_flow_in_finally(&try_stmt.body, contexts, warn)?;
            for handler in &try_stmt.handlers {
                match handler {
                    ast::ExceptHandler::ExceptHandler(handler) => {
                        visit_body_for_control_flow_in_finally(&handler.body, contexts, warn)?;
                    }
                }
            }
            visit_body_for_control_flow_in_finally(&try_stmt.orelse, contexts, warn)?;
            visit_body_with_control_flow_context(
                &try_stmt.finalbody,
                contexts,
                warn,
                true,
                false,
                false,
            )?;
        }
        ast::Stmt::With(with_stmt) => {
            visit_body_for_control_flow_in_finally(&with_stmt.body, contexts, warn)?;
        }
        ast::Stmt::Match(match_stmt) => {
            for case in &match_stmt.cases {
                visit_body_for_control_flow_in_finally(&case.body, contexts, warn)?;
            }
        }
        ast::Stmt::Break(_) => {
            before_loop_exit(contexts, stmt, "break", warn)?;
        }
        ast::Stmt::Continue(_) => {
            before_loop_exit(contexts, stmt, "continue", warn)?;
        }
        _ => {}
    }
    Ok(())
}

/// ast_preprocess.c control_flow_in_finally_warning
pub fn warn_control_flow_in_finally<E>(
    module: &ast::Mod,
    mut warn: impl FnMut(&ast::Stmt, String) -> Result<(), E>,
) -> Result<(), E> {
    let mut contexts = Vec::new();
    match module {
        ast::Mod::Module(module) => {
            visit_body_for_control_flow_in_finally(&module.body, &mut contexts, &mut warn)?;
        }
        ast::Mod::Expression(_) => {}
    }
    Ok(())
}

pub fn has_future_annotations(module: &ast::Mod) -> bool {
    future_features(module).contains(bytecode::CodeFlags::FUTURE_ANNOTATIONS)
}

pub fn future_features(module: &ast::Mod) -> bytecode::CodeFlags {
    checked_future_features(module).unwrap_or_else(|err| err.features)
}

pub struct FutureFeatureError {
    pub features: bytecode::CodeFlags,
    pub range: TextRange,
    pub kind: FutureFeatureErrorKind,
}

impl FutureFeatureError {
    #[must_use]
    pub fn into_codegen_error(self, source_file: &SourceFile) -> CodegenError {
        let source_code = source_file.to_source_code();
        CodegenError {
            location: Some(source_code.source_location(self.range.start(), PositionEncoding::Utf8)),
            end_location: Some(
                source_code.source_location(self.range.end(), PositionEncoding::Utf8),
            ),
            error: self.kind.into(),
            source_path: source_file.name().to_owned(),
        }
    }
}

pub enum FutureFeatureErrorKind {
    InvalidFeature(String),
    InvalidBraces,
}

impl From<FutureFeatureErrorKind> for CodegenErrorType {
    fn from(kind: FutureFeatureErrorKind) -> Self {
        match kind {
            FutureFeatureErrorKind::InvalidFeature(feature) => Self::InvalidFutureFeature(feature),
            FutureFeatureErrorKind::InvalidBraces => Self::InvalidFutureBraces,
        }
    }
}

/// Classify one imported name like CPython's future_check_features.
pub(crate) fn future_alias_flags(
    name: &str,
) -> Result<bytecode::CodeFlags, FutureFeatureErrorKind> {
    let feature = name
        .parse()
        .map_err(FutureFeatureErrorKind::InvalidFeature)?;
    Ok(match feature {
        FutureFeature::Braces => return Err(FutureFeatureErrorKind::InvalidBraces),
        FutureFeature::Annotations => bytecode::CodeFlags::FUTURE_ANNOTATIONS,
        FutureFeature::BarryAsFLUFL => bytecode::CodeFlags::FUTURE_BARRY_AS_BDFL,
        FutureFeature::AbsoluteImport
        | FutureFeature::Division
        | FutureFeature::GeneratorStop
        | FutureFeature::Generators
        | FutureFeature::NestedScopes
        | FutureFeature::PrintFunction
        | FutureFeature::UnicodeLiterals
        | FutureFeature::WithStatement => bytecode::CodeFlags::empty(),
    })
}

pub fn checked_future_features(
    module: &ast::Mod,
) -> Result<bytecode::CodeFlags, FutureFeatureError> {
    let ast::Mod::Module(module) = module else {
        return Ok(bytecode::CodeFlags::empty());
    };
    checked_future_features_in_body(&module.body)
}

pub(crate) fn future_import(statement: &ast::Stmt) -> Option<&ast::StmtImportFrom> {
    match statement {
        ast::Stmt::ImportFrom(import)
            if import.level == 0
                && import
                    .module
                    .as_ref()
                    .is_some_and(|name| name.as_str() == "__future__") =>
        {
            Some(import)
        }
        _ => None,
    }
}

pub(crate) fn leading_future_imports(
    body: &[ast::Stmt],
) -> impl Iterator<Item = &ast::StmtImportFrom> {
    let mut statements = body.iter();
    if let Some(ast::Stmt::Expr(ast::StmtExpr { value, .. })) = statements.clone().next()
        && string_literal_expr_value(value).is_some()
    {
        statements.next();
    }
    statements.map_while(future_import)
}

pub fn checked_future_features_in_body(
    body: &[ast::Stmt],
) -> Result<bytecode::CodeFlags, FutureFeatureError> {
    checked_future_features_in_body_located(body).map_err(|(error, _)| error)
}

/// Preserve the failing alias identity for synthetic AST diagnostics, without
/// changing the public FutureFeatureError range API.
fn checked_future_features_in_body_located(
    body: &[ast::Stmt],
) -> Result<bytecode::CodeFlags, (FutureFeatureError, &ast::Alias)> {
    let mut future_features = bytecode::CodeFlags::empty();
    for import in leading_future_imports(body) {
        for alias in &import.names {
            let flags = future_alias_flags(alias.name.as_str()).map_err(|kind| {
                (
                    FutureFeatureError {
                        features: future_features,
                        range: alias.range,
                        kind,
                    },
                    alias,
                )
            })?;
            future_features |= flags;
        }
    }
    Ok(future_features)
}

pub(crate) fn checked_future_features_with_ast_locations(
    module: &ast::Mod,
    source_file: &SourceFile,
    locations: &AstLocations,
) -> Result<bytecode::CodeFlags, CodegenError> {
    let ast::Mod::Module(module) = module else {
        return Ok(bytecode::CodeFlags::empty());
    };
    checked_future_features_in_body_located(&module.body).map_err(|(error, alias)| {
        let mut error = error.into_codegen_error(source_file);
        if let Some(location) = crate::source_location::node_location(locations, alias) {
            error.error = CodegenErrorType::AstAttributeDiagnostic {
                error: Box::new(error.error),
                location,
            };
        }
        error
    })
}

pub fn preprocess_statements(
    body: &mut [ast::Stmt],
    source_file: &SourceFile,
    optimize: u8,
    future_annotations: bool,
    syntax_check_only: bool,
) {
    let preprocessor = AstPreprocessor {
        source_file,
        optimize,
        future_annotations,
        constant_folding: !syntax_check_only,
        locations: None,
        location_error: None,
        generated_location_source: None,
    };
    for stmt in body {
        preprocessor.visit_stmt(stmt);
    }
}

pub fn preprocess_mod(
    module: &mut ast::Mod,
    source_file: &SourceFile,
    optimize: u8,
    future_annotations: bool,
    syntax_check_only: bool,
) {
    let preprocessor = AstPreprocessor {
        source_file,
        optimize,
        future_annotations,
        constant_folding: !syntax_check_only,
        locations: None,
        location_error: None,
        generated_location_source: None,
    };
    match module {
        ast::Mod::Module(module) => preprocessor.visit_astfold_body(&mut module.body),
        ast::Mod::Expression(expr) => preprocessor.visit_expr(&mut expr.body),
    }
}

/// Run preprocessing while retaining explicit Python AST location provenance.
/// The table is borrowed only inside native transformations, never across Python calls.
pub fn preprocess_mod_with_locations(
    module: &mut ast::Mod,
    source_file: &SourceFile,
    optimize: u8,
    future_annotations: bool,
    syntax_check_only: bool,
    locations: &mut AstLocations,
) -> Result<(), AstLocationError> {
    let table = RefCell::new(core::mem::take(locations));
    let error = Cell::new(None);
    let preprocessor = AstPreprocessor {
        source_file,
        optimize,
        future_annotations,
        constant_folding: !syntax_check_only,
        locations: Some(&table),
        location_error: Some(&error),
        generated_location_source: None,
    };
    match module {
        ast::Mod::Module(module) => preprocessor.visit_astfold_body(&mut module.body),
        ast::Mod::Expression(expr) => preprocessor.visit_expr(&mut expr.body),
    }
    *locations = table.into_inner();
    error.get().map_or(Ok(()), Err)
}

pub fn preprocess_statements_with_locations(
    body: &mut [ast::Stmt],
    source_file: &SourceFile,
    optimize: u8,
    future_annotations: bool,
    syntax_check_only: bool,
    locations: &mut AstLocations,
) -> Result<(), AstLocationError> {
    let table = RefCell::new(core::mem::take(locations));
    let error = Cell::new(None);
    let preprocessor = AstPreprocessor {
        source_file,
        optimize,
        future_annotations,
        constant_folding: !syntax_check_only,
        locations: Some(&table),
        location_error: Some(&error),
        generated_location_source: None,
    };
    for stmt in body {
        preprocessor.visit_stmt(stmt);
    }
    *locations = table.into_inner();
    error.get().map_or(Ok(()), Err)
}

/// Lower parsed input while saving semantic coordinates for generated statements.
pub(crate) fn preprocess_parser_input_with_generated_locations(
    module: &mut ast::Mod,
    source: &rustpython_compiler_core::SourceFile,
    optimize: u8,
    future_annotations: bool,
    single: bool,
    locations: &mut AstLocations,
) -> Result<(), AstLocationError> {
    let table = RefCell::new(core::mem::take(locations));
    let error = Cell::new(None);
    let preprocessor = AstPreprocessor {
        optimize,
        future_annotations,
        constant_folding: true,
        source_file: source,
        locations: Some(&table),
        location_error: Some(&error),
        generated_location_source: Some(source),
    };
    match module {
        ast::Mod::Module(module) if single => {
            for stmt in &mut module.body {
                preprocessor.visit_stmt(stmt);
            }
        }
        ast::Mod::Module(module) => preprocessor.visit_astfold_body(&mut module.body),
        ast::Mod::Expression(expr) => preprocessor.visit_expr(&mut expr.body),
    }
    *locations = table.into_inner();
    error.get().map_or(Ok(()), Err)
}

#[derive(Clone, Copy)]
struct AstPreprocessor<'a> {
    source_file: &'a SourceFile,
    optimize: u8,
    future_annotations: bool,
    constant_folding: bool,
    locations: Option<&'a RefCell<AstLocations>>,
    location_error: Option<&'a Cell<Option<AstLocationError>>>,
    // A sparse table on parser input only records synthesized locations.
    generated_location_source: Option<&'a rustpython_compiler_core::SourceFile>,
}

impl AstPreprocessor<'_> {
    fn has_explicit_locations(&self) -> bool {
        self.locations.is_some() && self.generated_location_source.is_none()
    }

    fn record_location_error(&self, error: AstLocationError) {
        if let Some(slot) = self.location_error
            && slot.get().is_none()
        {
            slot.set(Some(error));
        }
    }

    fn location(&self, node: &impl HasNodeIndex) -> Option<SourceLocationRange> {
        self.locations?
            .borrow()
            .get(node.node_index().load().as_u32()?)
    }

    fn fresh_location(&self, location: SourceLocationRange) -> AtomicNodeIndex {
        let index = AtomicNodeIndex::NONE;
        if let Some(locations) = self.locations {
            match locations.borrow_mut().allocate(Some(location)) {
                Ok(id) => index.set(ast::NodeIndex::from(id)),
                Err(error) => self.record_location_error(error),
            }
        }
        index
    }

    fn artificial_elements(&self, elements: &mut InterpolatedStringElements) {
        if !self.has_explicit_locations() {
            return;
        }
        let artificial = SourceLocationRange {
            line: -1,
            end_line: -1,
            col: -1,
            end_col: -1,
        };
        for element in elements.iter_mut() {
            match element {
                InterpolatedStringElement::Literal(literal) => {
                    if literal.node_index.load().as_u32().is_none() {
                        literal.node_index = self.fresh_location(artificial);
                    }
                }
                InterpolatedStringElement::Interpolation(value) => {
                    if let Some(spec) = &mut value.format_spec {
                        if spec.node_index.load().as_u32().is_none() {
                            spec.node_index = self.fresh_location(artificial);
                        }
                        self.artificial_elements(&mut spec.elements);
                        // This visitor only runs on the result of optimize_format.
                        // final ast_preprocess.c constructs a Constant format spec,
                        // not a JoinedStr. Preserve that explicit shape in the
                        // existing runtime AST field rather than inferring it
                        // from the artificial coordinates during serialization.
                        if let [InterpolatedStringElement::Literal(literal)] = &spec.elements[..] {
                            value.runtime_formatted_value_format_spec =
                                Some(Box::new(Expr::Constant(ast::ExprConstant {
                                    node_index: spec.node_index.clone(),
                                    range: spec.range,
                                    value: ast::ConstantValue::Str(literal.value.clone()),
                                    kind: None,
                                    invalid_type: None,
                                })));
                        }
                    }
                }
            }
        }
    }

    fn visit_astfold_body(self, body: &mut ast::Suite) {
        let mut docstring = body_starts_with_docstring(body);
        if docstring && self.optimize >= 2 {
            remove_docstring_from_body(body, &self);
            docstring = false;
        }

        for stmt in body.iter_mut() {
            self.visit_stmt(stmt);
        }

        if !docstring && body_starts_with_docstring(body) {
            wrap_first_docstring_as_fstring(body, self.has_explicit_locations());
        }
    }
}

impl Transformer for AstPreprocessor<'_> {
    fn visit_stmt(&self, stmt: &mut ast::Stmt) {
        match stmt {
            ast::Stmt::FunctionDef(function) => {
                if let Some(type_params) = &mut function.type_params {
                    self.visit_type_params(type_params);
                }
                self.visit_parameters(&mut function.parameters);
                self.visit_astfold_body(&mut function.body);
                for decorator in &mut function.decorator_list {
                    self.visit_decorator(decorator);
                }
                if let Some(returns) = &mut function.returns {
                    self.visit_annotation(returns);
                }
            }
            ast::Stmt::ClassDef(class) => {
                if let Some(type_params) = &mut class.type_params {
                    self.visit_type_params(type_params);
                }
                if let Some(arguments) = &mut class.arguments {
                    self.visit_arguments(arguments);
                }
                self.visit_astfold_body(&mut class.body);
                for decorator in &mut class.decorator_list {
                    self.visit_decorator(decorator);
                }
            }
            // Ruff's general transformer follows evaluation order. The
            // astfold pass instead walks these fields in CPython AST order.
            ast::Stmt::Assign(node) => {
                for target in &mut node.targets {
                    self.visit_expr(target);
                }
                self.visit_expr(&mut node.value);
            }
            ast::Stmt::AugAssign(node) => {
                self.visit_expr(&mut node.target);
                self.visit_expr(&mut node.value);
            }
            ast::Stmt::AnnAssign(node) => {
                self.visit_expr(&mut node.target);
                self.visit_annotation(&mut node.annotation);
                if let Some(value) = &mut node.value {
                    self.visit_expr(value);
                }
            }
            ast::Stmt::TypeAlias(node) => {
                self.visit_expr(&mut node.name);
                if let Some(type_params) = &mut node.type_params {
                    self.visit_type_params(type_params);
                }
                self.visit_expr(&mut node.value);
            }
            ast::Stmt::For(node) => {
                self.visit_expr(&mut node.target);
                self.visit_expr(&mut node.iter);
                self.visit_body(&mut node.body);
                self.visit_body(&mut node.orelse);
            }
            _ => transformer::walk_stmt(self, stmt),
        }
    }

    fn visit_annotation(&self, expr: &mut Expr) {
        if !self.future_annotations {
            transformer::walk_annotation(self, expr);
        }
    }

    /// ast_preprocess.c astfold_arguments: positional defaults come last.
    fn visit_parameters(&self, parameters: &mut ast::Parameters) {
        for arg in &mut parameters.posonlyargs {
            self.visit_parameter(&mut arg.parameter);
        }
        for arg in &mut parameters.args {
            self.visit_parameter(&mut arg.parameter);
        }
        if let Some(arg) = &mut parameters.vararg {
            self.visit_parameter(arg);
        }
        for arg in &mut parameters.kwonlyargs {
            self.visit_parameter(&mut arg.parameter);
        }
        for arg in &mut parameters.kwonlyargs {
            if let Some(default) = &mut arg.default {
                self.visit_expr(default);
            }
        }
        if let Some(arg) = &mut parameters.kwarg {
            self.visit_parameter(arg);
        }
        for arg in parameters
            .posonlyargs
            .iter_mut()
            .chain(&mut parameters.args)
        {
            if let Some(default) = &mut arg.default {
                self.visit_expr(default);
            }
        }
    }

    fn visit_comprehension(&self, comprehension: &mut ast::Comprehension) {
        self.visit_expr(&mut comprehension.target);
        self.visit_expr(&mut comprehension.iter);
        for filter in &mut comprehension.ifs {
            self.visit_expr(filter);
        }
    }

    fn visit_pattern(&self, pattern: &mut ast::Pattern) {
        // CPython astfold_pattern applies only numeric folding to value
        // patterns and mapping keys, not the general expression visitor.
        match pattern {
            ast::Pattern::MatchValue(value) => {
                if self.constant_folding {
                    fold_match_value_constant_expr(&mut value.value);
                }
            }
            ast::Pattern::MatchMapping(mapping) => {
                if self.constant_folding {
                    for key in &mut mapping.keys {
                        fold_match_value_constant_expr(key);
                    }
                }
                for pattern in &mut mapping.patterns {
                    self.visit_pattern(pattern);
                }
            }
            _ => transformer::walk_pattern(self, pattern),
        }
    }

    fn visit_interpolated_string_element(&self, element: &mut InterpolatedStringElement) {
        let InterpolatedStringElement::Interpolation(value) = element else {
            return;
        };
        self.visit_expr(&mut value.expression);
        // AST input preserves the exact format-spec expression separately
        // from Ruff's lowered spec. Visit the expression used by codegen
        // and serialization, exactly once, as in astfold_expr.
        if let Some(spec) = value
            .runtime_formatted_value_format_spec
            .as_mut()
            .or(value.runtime_interpolation_format_spec.as_mut())
        {
            self.visit_expr(spec);
        } else if let Some(spec) = &mut value.format_spec {
            for part in &mut spec.elements {
                self.visit_interpolated_string_element(part);
            }
        }
    }

    fn visit_expr(&self, expr: &mut Expr) {
        match expr {
            Expr::Dict(node) => {
                for item in &mut node.items {
                    if let Some(key) = &mut item.key {
                        self.visit_expr(key);
                    }
                }
                for item in &mut node.items {
                    self.visit_expr(&mut item.value);
                }
            }
            Expr::ListComp(node) => {
                self.visit_expr(&mut node.elt);
                for generator in &mut node.generators {
                    self.visit_comprehension(generator);
                }
            }
            Expr::SetComp(node) => {
                self.visit_expr(&mut node.elt);
                for generator in &mut node.generators {
                    self.visit_comprehension(generator);
                }
            }
            Expr::DictComp(node) => {
                if let Some(key) = &mut node.key {
                    self.visit_expr(key);
                }
                self.visit_expr(&mut node.value);
                for generator in &mut node.generators {
                    self.visit_comprehension(generator);
                }
            }
            Expr::Generator(node) => {
                self.visit_expr(&mut node.elt);
                for generator in &mut node.generators {
                    self.visit_comprehension(generator);
                }
            }
            Expr::FString(_) | Expr::TString(_) => {
                let (runtime, values) = match expr {
                    Expr::FString(node) => (&mut node.runtime_joined_str, &mut node.runtime_values),
                    Expr::TString(node) => {
                        (&mut node.runtime_template_str, &mut node.runtime_values)
                    }
                    _ => unreachable!(),
                };
                if let Some(runtime) = runtime {
                    for value in runtime {
                        self.visit_expr(value);
                    }
                } else if let Some(values) = values {
                    for value in values.iter_mut().flatten() {
                        self.visit_expr(value);
                    }
                } else {
                    transformer::walk_expr(self, expr);
                }
            }
            Expr::Named(node) => self.visit_expr(&mut node.value),
            _ => transformer::walk_expr(self, expr),
        }
        widen_implicit_call_generator_range(expr);
        if self.constant_folding {
            if let Some((mut optimized, literals)) =
                optimize_format(expr, self.source_file, self.locations)
            {
                if let Expr::FString(fstring) = &mut optimized {
                    for part in &mut fstring.value {
                        if let ast::FStringPartMut::FString(part) = part {
                            let artificial = SourceLocationRange {
                                line: -1,
                                end_line: -1,
                                col: -1,
                                end_col: -1,
                            };
                            for (offset, value) in literals {
                                let InterpolatedStringElement::Literal(literal) =
                                    &mut part.elements[offset]
                                else {
                                    unreachable!("surrogate data must belong to a literal");
                                };
                                let index = self.fresh_location(artificial);
                                if let Some(id) = index.load().as_u32() {
                                    self.locations.unwrap().borrow_mut().set_wtf8_constant(
                                        id,
                                        bytecode::ConstantData::Str { value },
                                    );
                                }
                                literal.node_index = index;
                            }
                            self.artificial_elements(&mut part.elements);
                            break;
                        }
                    }
                }
                *expr = optimized;
            } else if let Some(optimized) = fold_debug_constant(expr, self.optimize) {
                *expr = optimized;
            }
        }
    }
}

/// Give a generator expression written straight into a call's parentheses the
/// range of those parentheses.
///
/// `genexp` is a grammar rule of its own that consumes the parentheses it is
/// written in, so every position taken from the node covers them. The parser
/// here leaves the node spanning only the element through the last iterable.
fn widen_implicit_call_generator_range(expr: &mut Expr) {
    let Expr::Call(call) = expr else {
        return;
    };
    let [Expr::Generator(generator)] = &mut *call.arguments.args else {
        return;
    };
    if !generator.parenthesized {
        generator.range = call.arguments.range;
    }
}

fn fold_debug_constant(expr: &Expr, optimize: u8) -> Option<Expr> {
    let Expr::Name(name) = expr else {
        return None;
    };
    if !matches!(name.ctx, ast::ExprContext::Load) || name.id.as_str() != "__debug__" {
        return None;
    }

    Some(Expr::BooleanLiteral(ast::ExprBooleanLiteral {
        node_index: name.node_index.clone(),
        range: name.range,
        value: optimize == 0,
    }))
}

type SurrogateLiterals = Vec<(usize, Wtf8Buf)>;

fn optimize_format(
    expr: &mut Expr,
    source_file: &SourceFile,
    locations: Option<&RefCell<AstLocations>>,
) -> Option<(Expr, SurrogateLiterals)> {
    let Expr::BinOp(binop) = expr else {
        return None;
    };
    if !matches!(binop.op, Operator::Mod) {
        return None;
    }
    let (format, _) = string_literal_expr_value(&binop.left)?;
    let Expr::Tuple(tuple) = binop.right.as_mut() else {
        return None;
    };
    if tuple
        .elts
        .iter()
        .any(|expr| matches!(expr, Expr::Starred(_)))
    {
        return None;
    }

    // Ruff uses U+FFFD for a lone surrogate. Recover the exact value from
    // source tokens or the Python AST constant table before splitting it.
    let source_value;
    let ast_locations = if matches!(binop.left.as_ref(), Expr::Constant(_)) {
        locations.map(RefCell::borrow)
    } else {
        None
    };
    let original = match binop.left.as_ref() {
        Expr::StringLiteral(literal) if format.contains(char::REPLACEMENT_CHARACTER) => {
            source_value = string_literal_value(source_file, &literal.value);
            Some(&*source_value)
        }
        Expr::Constant(node) => match ast_locations
            .as_ref()
            .and_then(|locations| locations.wtf8_constant(node.node_index.load().as_u32()?))
        {
            Some(bytecode::ConstantData::Str { value }) => Some(&**value),
            _ => None,
        },
        _ => None,
    };
    let (bytes, utf8) = match original {
        Some(value) => {
            let utf8 = value.as_str().ok();
            if utf8.is_none() && locations.is_none() {
                return None;
            }
            (value.as_bytes(), utf8)
        }
        None => (format.as_bytes(), Some(format)),
    };

    let mut literals = SurrogateLiterals::new();
    let elements = parse_format(bytes, utf8, &mut tuple.elts, &mut literals)?;
    Some((
        Expr::FString(ExprFString {
            node_index: binop.node_index.clone(),
            range: binop.range,
            value: FStringValue::single(FString {
                range: binop.range,
                node_index: binop.node_index.clone(),
                elements: InterpolatedStringElements::from(elements),
                flags: FStringFlags::empty(),
            }),
            runtime_joined_str: None,
            runtime_values: None,
        }),
        literals,
    ))
}

fn parse_format(
    bytes: &[u8],
    utf8: Option<&str>,
    args: &mut [Expr],
    literals: &mut SurrogateLiterals,
) -> Option<Vec<InterpolatedStringElement>> {
    let mut elements = Vec::with_capacity(args.len().saturating_mul(2).saturating_add(1));
    let mut pos = 0;
    let mut arg_idx = 0;

    loop {
        let start = pos;
        let escaped = scan_literal(bytes, &mut pos);
        if pos != start {
            // ASCII percent boundaries are also Unicode code-point boundaries.
            let value = if let Some(text) = utf8 {
                let text = &text[start..pos];
                if escaped {
                    text.replace("%%", "%")
                } else {
                    text.to_owned()
                }
            } else {
                let mut bytes = bytes[start..pos].to_vec();
                if escaped {
                    let mut read = 0;
                    let mut write = 0;
                    while read < bytes.len() {
                        let byte = bytes[read];
                        bytes[write] = byte;
                        read += if byte == b'%' { 2 } else { 1 };
                        write += 1;
                    }
                    bytes.truncate(write);
                }
                match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(error) => {
                        // Collapsing %% preserves every WTF-8 code point,
                        // including adjacent surrogates.
                        let value = Wtf8Buf::from_bytes(error.into_bytes())
                            .expect("splitting a valid WTF-8 format preserves its encoding");
                        let text = value.to_string_lossy().into_owned();
                        literals.push((elements.len(), value));
                        text
                    }
                }
            };
            elements.push(generated_literal(value).into());
        }
        if pos >= bytes.len() {
            if arg_idx == args.len() {
                return Some(elements);
            }
            break;
        }
        let Some(arg) = args.get_mut(arg_idx) else {
            break;
        };
        debug_assert_eq!(bytes[pos], b'%');
        pos += 1;
        let Some(formatted) = parse_format_arg(bytes, &mut pos, arg) else {
            break;
        };
        elements.push(formatted.into());
        arg_idx += 1;
    }

    // A rejected fold leaves the original modulo expression in place.
    // Restore only the arguments already moved into formatted elements.
    let moved = elements.into_iter().filter_map(|element| match element {
        InterpolatedStringElement::Interpolation(formatted) => Some(*formatted.expression),
        InterpolatedStringElement::Literal(_) => None,
    });
    for (slot, original) in args[..arg_idx].iter_mut().zip(moved) {
        *slot = original;
    }
    None
}

fn scan_literal(bytes: &[u8], pos: &mut usize) -> bool {
    let mut escaped = false;
    while *pos < bytes.len() {
        if bytes[*pos] != b'%' {
            *pos += 1;
        } else if bytes.get(*pos + 1) == Some(&b'%') {
            escaped = true;
            *pos += 2;
        } else {
            break;
        }
    }
    escaped
}

fn parse_format_arg(bytes: &[u8], pos: &mut usize, arg: &mut Expr) -> Option<InterpolatedElement> {
    let (spec, flags, width, precision) = simple_format_arg_parse(bytes, pos)?;
    let conversion = match spec {
        b's' => ConversionFlag::Str,
        b'r' => ConversionFlag::Repr,
        b'a' => ConversionFlag::Ascii,
        _ => return None,
    };

    let mut format_spec = String::new();
    if flags & F_LJUST == 0
        && let Some(width) = width
        && width > 0
    {
        format_spec.push('>');
    }
    if let Some(width) = width {
        format_spec.push_str(&width.to_string());
    }
    if let Some(precision) = precision {
        format_spec.push('.');
        format_spec.push_str(&precision.to_string());
    }

    let range = arg.range();
    let format_spec = (!format_spec.is_empty()).then(|| {
        Box::new(InterpolatedStringFormatSpec {
            range: TextRange::default(),
            node_index: AtomicNodeIndex::NONE,
            elements: InterpolatedStringElements::from(vec![generated_literal(format_spec).into()]),
        })
    });

    Some(InterpolatedElement {
        range,
        node_index: arg.node_index().clone(),
        expression: Box::new(core::mem::replace(
            arg,
            Expr::NoneLiteral(ast::ExprNoneLiteral {
                range,
                node_index: AtomicNodeIndex::NONE,
            }),
        )),
        debug_text: None,
        conversion,
        format_spec,
        runtime_str: None,
        runtime_interpolation_format_spec: None,
        runtime_formatted_value_format_spec: None,
    })
}

fn simple_format_arg_parse(
    bytes: &[u8],
    pos: &mut usize,
) -> Option<(u8, u8, Option<u16>, Option<u16>)> {
    let mut flags = 0;
    let mut ch = next_char(bytes, pos)?;
    loop {
        match ch {
            b'-' => flags |= F_LJUST,
            b'+' | b' ' | b'#' | b'0' => {}
            _ => break,
        }
        ch = next_char(bytes, pos)?;
    }

    let width = parse_digits(bytes, pos, &mut ch)?;
    let precision = if ch == b'.' {
        ch = next_char(bytes, pos)?;
        Some(parse_digits(bytes, pos, &mut ch)?.unwrap_or(0))
    } else {
        None
    };

    Some((ch, flags, width, precision))
}

fn parse_digits(bytes: &[u8], pos: &mut usize, ch: &mut u8) -> Option<Option<u16>> {
    if !ch.is_ascii_digit() {
        return Some(None);
    }

    let mut value = 0u16;
    let mut digits = 0usize;
    while ch.is_ascii_digit() {
        value = value * 10 + (*ch as u16 - b'0' as u16);
        *ch = next_char(bytes, pos)?;
        digits += 1;
        if digits >= MAXDIGITS {
            return None;
        }
    }
    Some(Some(value))
}

fn next_char(bytes: &[u8], pos: &mut usize) -> Option<u8> {
    let ch = bytes.get(*pos).copied()?;
    *pos += 1;
    Some(ch)
}

fn generated_literal(value: String) -> InterpolatedStringLiteralElement {
    InterpolatedStringLiteralElement {
        range: TextRange::default(),
        node_index: AtomicNodeIndex::NONE,
        value: value.into_boxed_str(),
    }
}

fn remove_docstring_from_body(body: &mut ast::Suite, preprocessor: &AstPreprocessor<'_>) {
    let statement_location = body.first().and_then(|node| preprocessor.location(node));
    if let Some(range) = take_docstring(body) {
        if !body.is_empty() {
            return;
        }
        let start = range.start();
        let statement_location = statement_location.or_else(|| {
            let source = preprocessor.generated_location_source?;
            let start = source
                .to_source_code()
                .source_location(start, rustpython_compiler_core::PositionEncoding::Utf8);
            let line = i32::try_from(start.line.get()).ok();
            let col = i32::try_from(start.character_offset.to_zero_indexed()).ok();
            match (line, col) {
                (Some(line), Some(col)) => Some(SourceLocationRange {
                    line,
                    end_line: line,
                    col,
                    end_col: col,
                }),
                _ => {
                    preprocessor.record_location_error(AstLocationError::CoordinateOverflow);
                    None
                }
            }
        });
        let node_index = statement_location.map_or(AtomicNodeIndex::NONE, |location| {
            let Some(end_col) = location.col.checked_add(4) else {
                preprocessor.record_location_error(AstLocationError::CoordinateOverflow);
                return AtomicNodeIndex::NONE;
            };
            preprocessor.fresh_location(SourceLocationRange {
                end_line: location.line,
                end_col,
                ..location
            })
        });
        // The four semantic columns can extend beyond the physical line (or even EOF).
        let pass_range = if preprocessor.generated_location_source.is_some() {
            TextRange::empty(start)
        } else {
            TextRange::new(start, start + ruff_text_size::TextSize::from(4))
        };
        body.push(ast::Stmt::Pass(ast::StmtPass {
            node_index,
            range: pass_range,
        }));
    }
}

fn take_docstring(body: &mut ast::Suite) -> Option<TextRange> {
    let ast::Stmt::Expr(expr_stmt) = body.first()? else {
        return None;
    };
    if string_literal_expr_value(&expr_stmt.value).is_some() {
        // CPython anchors a replacement pass at the original statement,
        // even when parentheses move the literal to a different line.
        let range = expr_stmt.range;
        body.remove(0);
        return Some(range);
    }
    None
}

fn body_starts_with_docstring(body: &[ast::Stmt]) -> bool {
    let Some(ast::Stmt::Expr(expr_stmt)) = body.first() else {
        return false;
    };
    string_literal_expr_value(&expr_stmt.value).is_some()
}

fn wrap_first_docstring_as_fstring(body: &mut [ast::Stmt], explicit_locations: bool) {
    let Some(ast::Stmt::Expr(expr_stmt)) = body.first_mut() else {
        return;
    };
    let Some((value, range)) = string_literal_expr_value(&expr_stmt.value) else {
        return;
    };
    let value = value.to_string();
    let literal_index = expr_stmt.value.node_index().clone();
    let wrapper_range = expr_stmt.range;
    let wrapper_index = if explicit_locations {
        expr_stmt.node_index.clone()
    } else {
        AtomicNodeIndex::NONE
    };
    *expr_stmt.value = ast::Expr::FString(ast::ExprFString {
        node_index: wrapper_index.clone(),
        range: wrapper_range,
        value: FStringValue::single(FString {
            range: wrapper_range,
            node_index: wrapper_index,
            elements: InterpolatedStringElements::from(vec![InterpolatedStringElement::Literal(
                InterpolatedStringLiteralElement {
                    range,
                    node_index: literal_index,
                    value: value.into_boxed_str(),
                },
            )]),
            flags: FStringFlags::empty(),
        }),
        runtime_joined_str: None,
        runtime_values: None,
    });
}

fn string_literal_expr_value(expr: &Expr) -> Option<(&str, TextRange)> {
    match expr {
        Expr::StringLiteral(string) => Some((string.value.to_str(), expr.range())),
        Expr::Constant(ast::ExprConstant {
            value: ast::ConstantValue::Str(value),
            ..
        }) => Some((value.as_ref(), expr.range())),
        _ => None,
    }
}

/// Numeric constants have two representations before preprocessing: Ruff's
/// unsigned literal token and the Constant value from Python AST input.
enum MatchNumber {
    Int(BigInt),
    Float(f64),
    Complex { real: f64, imag: f64 },
}

impl MatchNumber {
    fn from_expr(expr: &Expr) -> Option<Self> {
        Some(match expr {
            Expr::NumberLiteral(node) => match &node.value {
                ast::Number::Int(value) => Self::Int(ruff_int_to_bigint(value).ok()?),
                ast::Number::Float(value) => Self::Float(*value),
                ast::Number::Complex { real, imag } => Self::Complex {
                    real: *real,
                    imag: *imag,
                },
            },
            Expr::Constant(node) => match &node.value {
                ast::ConstantValue::Integer(value) => Self::Int(value.parse().ok()?),
                ast::ConstantValue::Float(value) => Self::Float(*value),
                ast::ConstantValue::Complex { real, imag } => Self::Complex {
                    real: *real,
                    imag: *imag,
                },
                _ => return None,
            },
            _ => return None,
        })
    }

    fn negated(self) -> Self {
        match self {
            Self::Int(value) => Self::Int(-value),
            Self::Float(value) => Self::Float(-value),
            Self::Complex { real, imag } => Self::Complex {
                real: -real,
                imag: -imag,
            },
        }
    }

    fn into_constant(self) -> ast::ConstantValue {
        match self {
            Self::Int(value) => ast::ConstantValue::Integer(value.to_string().into_boxed_str()),
            Self::Float(value) => ast::ConstantValue::Float(value),
            Self::Complex { real, imag } => ast::ConstantValue::Complex { real, imag },
        }
    }
}

fn fold_match_value_constant_expr(expr: &mut Expr) {
    let folded = match expr {
        Expr::UnaryOp(unary) if matches!(unary.op, ast::UnaryOp::UAdd | ast::UnaryOp::USub) => {
            MatchNumber::from_expr(&unary.operand).map(|value| {
                if unary.op == ast::UnaryOp::USub {
                    value.negated()
                } else {
                    value
                }
            })
        }
        Expr::BinOp(binop) if matches!(binop.op, Operator::Add | Operator::Sub) => {
            fold_match_value_constant_expr(&mut binop.left);
            fold_match_number_binop(&binop.left, binop.op, &binop.right)
        }
        _ => None,
    };
    if let Some(value) = folded {
        *expr = Expr::Constant(ast::ExprConstant {
            node_index: expr.node_index().clone(),
            range: expr.range(),
            value: value.into_constant(),
            kind: None,
            invalid_type: None,
        });
    }
}

fn fold_match_number_binop(left: &Expr, op: Operator, right: &Expr) -> Option<MatchNumber> {
    let MatchNumber::Complex { real, imag } = MatchNumber::from_expr(right)? else {
        return None;
    };
    let left = match MatchNumber::from_expr(left)? {
        MatchNumber::Int(value) => {
            // CPython refuses to convert an overflowing integer to float and
            // leaves the binary expression unfolded in this optimization pass.
            bigint_to_finite_float(&value)?
        }
        MatchNumber::Float(value) => value,
        MatchNumber::Complex {
            real: left_real,
            imag: left_imag,
        } => {
            return Some(match op {
                Operator::Add => MatchNumber::Complex {
                    real: left_real + real,
                    imag: left_imag + imag,
                },
                Operator::Sub => MatchNumber::Complex {
                    real: left_real - real,
                    imag: left_imag - imag,
                },
                _ => return None,
            });
        }
    };
    let (real, imag) = match op {
        Operator::Add => (left + real, imag),
        Operator::Sub => (left - real, -imag),
        _ => return None,
    };
    Some(MatchNumber::Complex { real, imag })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpython_compiler_core::SourceFileBuilder;

    #[test]
    fn replacement_pass_uses_the_statement_start() {
        for (source, start) in [
            ("(\"doc\")", 0),
            ("class C:\n    (\n        \"doc\"\n    )", 13),
        ] {
            let ast::Mod::Module(module) = preprocess_source_with_optimize(source, 2) else {
                panic!("expected module");
            };
            let body = if let [ast::Stmt::ClassDef(class)] = &module.body[..] {
                &class.body
            } else {
                &module.body
            };
            let [ast::Stmt::Pass(pass)] = &body[..] else {
                panic!("expected a replacement pass");
            };
            assert_eq!(pass.range, TextRange::new(start.into(), (start + 4).into()));
        }
    }

    #[test]
    fn astfold_dict_visits_all_keys_before_its_values() {
        let source = "{'a %r' % (x,): 'b %r' % (x,), 'c %r' % (x,): 'd %r' % (x,)}";
        let mut tree =
            ruff_python_parser::parse(source, ruff_python_parser::Mode::Expression.into())
                .unwrap()
                .into_syntax();
        preprocess_mod_with_locations(
            &mut tree,
            &SourceFileBuilder::new("<test>", source).finish(),
            0,
            false,
            false,
            &mut AstLocations::default(),
        )
        .unwrap();
        let ast::Mod::Expression(expression) = tree else {
            panic!("expected expression");
        };
        let Expr::Dict(dict) = *expression.body else {
            panic!("expected dictionary");
        };
        let id = |expr: &Expr| {
            let Expr::FString(expr) = expr else {
                panic!("expected formatted string");
            };
            let part = expr.value.f_strings().next().unwrap();
            part.elements[0].node_index().load().as_u32().unwrap()
        };
        let [first, second] = &dict.items[..] else {
            panic!("expected two dictionary items");
        };
        let ids = [
            id(first.key.as_ref().unwrap()),
            id(second.key.as_ref().unwrap()),
            id(&first.value),
            id(&second.value),
        ];
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
    }

    #[test]
    fn percent_format_fold_reuses_arguments_only_on_success() {
        fn argument_allocations(expr: &Expr) -> Vec<*const Expr> {
            let Expr::BinOp(binop) = expr else {
                panic!("expected modulo expression");
            };
            let Expr::Tuple(tuple) = binop.right.as_ref() else {
                panic!("expected tuple");
            };
            tuple
                .elts
                .iter()
                .map(|expr| {
                    let Expr::Call(call) = expr else {
                        panic!("expected call");
                    };
                    call.arguments.args.as_ptr()
                })
                .collect()
        }

        for (source, should_fold) in [
            ("'%s %r' % (f(x), g(y))", true),
            ("'%s %d' % (f(x), g(y))", false),
            ("'%s' % (f(x), g(y))", false),
            ("'%s %r %s' % (f(x), g(y))", false),
            ("'%s %r %' % (f(x), g(y))", false),
        ] {
            let ast::Mod::Expression(mut parsed) =
                ruff_python_parser::parse(source, ruff_python_parser::Mode::Expression.into())
                    .unwrap()
                    .into_syntax()
            else {
                panic!("expected expression");
            };
            let before = argument_allocations(&parsed.body);
            let folded = optimize_format(
                &mut parsed.body,
                &SourceFileBuilder::new("<test>", source).finish(),
                None,
            );
            if !should_fold {
                assert!(folded.is_none());
                assert_eq!(argument_allocations(&parsed.body), before);
                continue;
            }

            let Some((Expr::FString(fstring), literals)) = folded else {
                panic!("expected formatted string");
            };
            assert!(literals.is_empty());
            let part = fstring.value.f_strings().next().unwrap();
            let after: Vec<_> = part
                .elements
                .iter()
                .filter_map(|element| {
                    let InterpolatedStringElement::Interpolation(element) = element else {
                        return None;
                    };
                    let Expr::Call(call) = element.expression.as_ref() else {
                        panic!("expected call");
                    };
                    Some(call.arguments.args.as_ptr())
                })
                .collect();
            assert_eq!(after, before);
        }
    }

    #[test]
    fn preprocessing_preserves_first_location_error() {
        for first_error in [
            AstLocationError::ExhaustedNodeIdentities,
            AstLocationError::CoordinateOverflow,
        ] {
            let ast::Mod::Module(mut module) =
                ruff_python_parser::parse("\"doc\"", ruff_python_parser::Mode::Module.into())
                    .unwrap()
                    .into_syntax()
            else {
                panic!("expected module");
            };
            let location = SourceLocationRange {
                line: 1,
                end_line: 1,
                col: i32::MAX,
                end_col: i32::MAX,
            };
            let mut locations = AstLocations::default();
            // One entry exhausts the identity cursor without allocating a huge AST.
            locations.insert(AstLocations::MAX_ID, location).unwrap();
            module.body[0]
                .node_index()
                .set(ast::NodeIndex::from(AstLocations::MAX_ID));
            let locations = RefCell::new(locations);
            let error = Cell::new(None);
            let source_file = SourceFileBuilder::new("<test>", "\"doc\"").finish();
            let preprocessor = AstPreprocessor {
                source_file: &source_file,
                optimize: 2,
                future_annotations: false,
                constant_folding: true,
                locations: Some(&locations),
                location_error: Some(&error),
                generated_location_source: None,
            };

            if first_error == AstLocationError::ExhaustedNodeIdentities {
                preprocessor.fresh_location(location);
            }
            remove_docstring_from_body(&mut module.body, &preprocessor);
            assert_eq!(error.get(), Some(first_error));
            preprocessor.fresh_location(location);
            assert_eq!(error.get(), Some(first_error));
        }
    }

    fn first_match_value(source: &str) -> ast::Expr {
        let parsed = ruff_python_parser::parse(source, ruff_python_parser::Mode::Module.into())
            .unwrap()
            .into_syntax();
        let mut module = parsed;
        let future_annotations = has_future_annotations(&module);
        preprocess_mod(
            &mut module,
            &SourceFileBuilder::new("<test>", source).finish(),
            0,
            future_annotations,
            false,
        );
        let ast::Mod::Module(module) = module else {
            panic!("expected module");
        };
        let [ast::Stmt::Match(match_stmt)] = &module.body[..] else {
            panic!("expected a single match statement");
        };
        let ast::Pattern::MatchValue(value) = &match_stmt.cases[0].pattern else {
            panic!("expected a value pattern");
        };
        *value.value.clone()
    }

    fn preprocess_source(source: &str) -> ast::Mod {
        let mut module = ruff_python_parser::parse(source, ruff_python_parser::Mode::Module.into())
            .unwrap()
            .into_syntax();
        let future_annotations = has_future_annotations(&module);
        preprocess_mod(
            &mut module,
            &SourceFileBuilder::new("<test>", source).finish(),
            0,
            future_annotations,
            false,
        );
        module
    }

    fn preprocess_source_with_optimize(source: &str, optimize: u8) -> ast::Mod {
        let mut module = ruff_python_parser::parse(source, ruff_python_parser::Mode::Module.into())
            .unwrap()
            .into_syntax();
        let future_annotations = has_future_annotations(&module);
        preprocess_mod(
            &mut module,
            &SourceFileBuilder::new("<test>", source).finish(),
            optimize,
            future_annotations,
            false,
        );
        module
    }

    fn preprocess_source_syntax_check_only(source: &str, optimize: u8) -> ast::Mod {
        let mut module = ruff_python_parser::parse(source, ruff_python_parser::Mode::Module.into())
            .unwrap()
            .into_syntax();
        let future_annotations = has_future_annotations(&module);
        preprocess_mod(
            &mut module,
            &SourceFileBuilder::new("<test>", source).finish(),
            optimize,
            future_annotations,
            true,
        );
        module
    }

    #[test]
    fn preprocess_match_attributes_according_to_pattern_kind() {
        let module = preprocess_source_with_optimize(
            "\
match subject:
    case __debug__.real:
        pass
    case {__debug__.real: -1}:
        pass
    case __debug__.__class__():
        pass
",
            1,
        );
        let ast::Mod::Module(module) = module else {
            panic!("expected module");
        };
        let [ast::Stmt::Match(stmt)] = module.body.as_slice() else {
            panic!("expected match");
        };
        let [value, mapping, class] = stmt.cases.as_slice() else {
            panic!("expected three match cases");
        };
        let ast::Pattern::MatchValue(value) = &value.pattern else {
            panic!("expected value pattern");
        };
        let ast::Pattern::MatchMapping(mapping) = &mapping.pattern else {
            panic!("expected mapping pattern");
        };
        for expr in [&*value.value, &mapping.keys[0]] {
            assert!(matches!(expr, Expr::Attribute(attr)
                if matches!(&*attr.value, Expr::Name(name) if name.id.as_str() == "__debug__")));
        }
        assert!(
            matches!(&mapping.patterns[0], ast::Pattern::MatchValue(value)
            if matches!(&*value.value, Expr::Constant(_)))
        );
        let ast::Pattern::MatchClass(class) = &class.pattern else {
            panic!("expected class pattern");
        };
        assert!(matches!(&*class.cls, Expr::Attribute(attr)
            if matches!(&*attr.value, Expr::BooleanLiteral(literal) if !literal.value)));
    }

    #[test]
    fn folds_match_value_negative_float_in_preprocess() {
        let value = first_match_value(
            "\
match value:
    case -1.5:
        pass
",
        );
        let ast::Expr::Constant(number) = value else {
            panic!("expected folded constant, got {value:?}");
        };
        assert!(matches!(number.value, ast::ConstantValue::Float(value) if value == -1.5));
    }

    #[test]
    fn folds_match_value_complex_binop_in_preprocess() {
        let value = first_match_value(
            "\
match value:
    case 1 + 2j:
        pass
",
        );
        let ast::Expr::Constant(number) = value else {
            panic!("expected folded constant, got {value:?}");
        };
        assert!(
            matches!(number.value, ast::ConstantValue::Complex { real, imag } if real == 1.0 && imag == 2.0)
        );
    }

    #[test]
    fn match_value_preprocessing_keeps_unrecognized_binary_shapes() {
        for source in ["1 + 2", "1.0 + 2.0"] {
            let mut expr = ruff_python_parser::parse_expression(source)
                .unwrap()
                .into_syntax()
                .body;
            fold_match_value_constant_expr(&mut expr);
            assert!(matches!(*expr, ast::Expr::BinOp(_)));
        }
    }

    #[test]
    fn folds_match_value_complex_complex_binop_in_preprocess() {
        let left = ast::Expr::NumberLiteral(ast::ExprNumberLiteral {
            node_index: AtomicNodeIndex::NONE,
            range: TextRange::default(),
            value: ast::Number::Complex {
                real: 0.0,
                imag: 1.0,
            },
        });
        let right = ast::Expr::NumberLiteral(ast::ExprNumberLiteral {
            node_index: AtomicNodeIndex::NONE,
            range: TextRange::default(),
            value: ast::Number::Complex {
                real: 0.0,
                imag: 2.0,
            },
        });
        let number = fold_match_number_binop(&left, ast::Operator::Add, &right)
            .expect("CPython fold_const_match_patterns() uses PyNumber_Add");
        assert!(
            matches!(number, MatchNumber::Complex { real, imag } if real == 0.0 && imag == 3.0)
        );
    }

    #[test]
    fn folds_match_value_real_minus_zero_complex_preserves_negative_zero_in_preprocess() {
        let value = first_match_value(
            "\
match value:
    case 0 - 0j:
        pass
",
        );
        let ast::Expr::Constant(number) = value else {
            panic!("expected folded constant, got {value:?}");
        };
        assert!(
            matches!(number.value, ast::ConstantValue::Complex { real, imag }
                if real == 0.0 && imag == 0.0 && imag.is_sign_negative())
        );
    }

    #[test]
    fn future_annotations_skip_annotation_preprocess_like_cpython() {
        let module = preprocess_source(
            "\
from __future__ import annotations
def f(x: __debug__) -> __debug__:
    pass
y: __debug__
z = __debug__
",
        );
        let ast::Mod::Module(module) = module else {
            panic!("expected module");
        };
        let ast::Stmt::FunctionDef(function) = &module.body[1] else {
            panic!("expected function");
        };
        let annotation = function.parameters.args[0]
            .parameter
            .annotation
            .as_deref()
            .expect("missing parameter annotation");
        assert!(
            matches!(annotation, ast::Expr::Name(name) if name.id.as_str() == "__debug__"),
            "future annotations should skip parameter annotation folding, got {annotation:?}"
        );
        let returns = function
            .returns
            .as_deref()
            .expect("missing return annotation");
        assert!(
            matches!(returns, ast::Expr::Name(name) if name.id.as_str() == "__debug__"),
            "future annotations should skip return annotation folding, got {returns:?}"
        );
        let ast::Stmt::AnnAssign(ann_assign) = &module.body[2] else {
            panic!("expected annotated assignment");
        };
        assert!(
            matches!(ann_assign.annotation.as_ref(), ast::Expr::Name(name) if name.id.as_str() == "__debug__"),
            "future annotations should skip annotated assignment annotation folding, got {:?}",
            ann_assign.annotation
        );
        let ast::Stmt::Assign(assign) = &module.body[3] else {
            panic!("expected assignment");
        };
        assert!(
            matches!(assign.value.as_ref(), ast::Expr::BooleanLiteral(boolean) if boolean.value),
            "non-annotation expression should still fold __debug__, got {:?}",
            assign.value
        );
    }

    #[test]
    fn late_future_annotations_do_not_affect_preprocess_like_cpython() {
        let module = preprocess_source(
            "\
x = 1
from __future__ import annotations
y: __debug__
",
        );
        let ast::Mod::Module(module) = module else {
            panic!("expected module");
        };
        let ast::Stmt::AnnAssign(ann_assign) = &module.body[2] else {
            panic!("expected annotated assignment");
        };
        assert!(
            matches!(ann_assign.annotation.as_ref(), ast::Expr::BooleanLiteral(boolean) if boolean.value),
            "late future import should not disable annotation folding, got {:?}",
            ann_assign.annotation
        );
    }

    #[test]
    fn optimize_two_wraps_new_docstring_after_removing_original() {
        let module = preprocess_source_with_optimize("\"first\"\n\"second\"\n", 2);
        let ast::Mod::Module(module) = module else {
            panic!("expected module");
        };
        let [ast::Stmt::Expr(expr)] = &module.body[..] else {
            panic!("expected only the second statement to remain");
        };
        assert!(
            matches!(expr.value.as_ref(), ast::Expr::FString(_)),
            "CPython wraps the new leading string as JoinedStr so it is not a docstring"
        );
    }

    #[test]
    fn syntax_check_only_disables_constant_folding_but_keeps_docstring_strip() {
        let module = preprocess_source_syntax_check_only("\"doc\"\nvalue = __debug__\n", 2);
        let ast::Mod::Module(module) = module else {
            panic!("expected module");
        };
        assert!(
            matches!(module.body[0], ast::Stmt::Assign(_)),
            "optimize=2 should still strip docstrings in syntax_check_only mode"
        );
        let ast::Stmt::Assign(assign) = &module.body[0] else {
            panic!("expected assignment");
        };
        assert!(
            matches!(assign.value.as_ref(), ast::Expr::Name(name) if name.id.as_str() == "__debug__"),
            "syntax_check_only should skip __debug__ folding, got {:?}",
            assign.value
        );
    }
}
