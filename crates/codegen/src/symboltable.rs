/* Python code is pre-scanned for symbols in the ast.

This ensures that global and nonlocal keywords are picked up.
Then the compiler can use the symbol table to generate proper
load and store instructions for names.

Inspirational file: https://github.com/python/cpython/blob/main/Python/symtable.c
*/

use crate::{
    IndexMap, IndexSet,
    error::{CodegenError, CodegenErrorType},
    preprocess::{future_import, leading_future_imports},
    source_location::{AstNodeKey, CompilerSourceSpan, node_location, signed_location},
};
use alloc::{borrow::Cow, fmt};
use bitflags::bitflags;
use ruff_python_ast::{self as ast, name::Name};
use ruff_text_size::{Ranged, TextRange};
use rustpython_compiler_core::{
    AstLocations, OneIndexed, PositionEncoding, SourceFile, SourceLocation, SourceLocationRange,
};

const DEFAULT_RECURSION_LIMIT: usize = 1000;
const RECURSION_ERROR: &str = "maximum recursion depth exceeded during compilation";

/// Captures all symbols in the current scope, and has a list of sub-scopes in this scope.
#[derive(Clone)]
pub struct SymbolTable {
    /// The name of this symbol table. Often the name of the class or function.
    pub name: Name,

    /// The type of symbol table
    pub typ: CompilerScope,

    /// The line number in the source code where this symboltable begins.
    pub line_number: u32,

    /// Monotonic creation order used by public symtable children.
    pub block_index: usize,

    // Return True if the block is a nested class or function
    pub is_nested: bool,

    /// Whether this function-like scope was created directly in a class block.
    pub is_method: bool,

    /// A set of symbols present on this scope level.
    pub symbols: IndexMap<Name, Symbol>,

    /// A list of sub-scopes in the order as found in the
    /// AST nodes.
    pub sub_tables: Vec<Self>,

    /// Annotation scopes registered in st_blocks but not added
    /// to ste_children, e.g. future-annotation function signatures.
    pub hidden_annotation_blocks: Vec<Self>,

    /// Cursor pointing to the next hidden annotation block to consume.
    pub next_hidden_annotation_block: usize,

    /// Inlined comprehension scopes removed from ste_children but
    /// can still find through st_blocks keyed by the comprehension expression.
    pub inlined_comprehension_blocks: Vec<Self>,

    /// Cursor pointing to the next inlined comprehension block to consume.
    pub next_inlined_comprehension_block: usize,

    /// Cursor pointing to the next sub-table to consume during compilation.
    pub next_sub_table: usize,

    /// Creation-order boundaries for finally bodies containing nested
    /// scopes, keyed by the first statement's AST identity.
    pub(crate) finally_scope_starts: Option<Box<IndexMap<AstNodeKey, usize>>>,

    /// Variable names in definition order (parameters first, then locals)
    pub varnames: Vec<Name>,

    /// Whether this class scope needs an implicit __class__ cell
    pub needs_class_closure: bool,

    /// Whether this class scope needs an implicit __classdict__ cell
    pub needs_classdict: bool,

    /// Whether this type param scope can see the parent class scope
    pub can_see_class_scope: bool,

    /// Whether this scope contains yield/yield from (is a generator function)
    pub is_generator: bool,

    /// Whether this scope contains await or async comprehension machinery.
    pub is_coroutine: bool,

    /// Whether this scope contains a return statement with a value.
    pub returns_value: bool,

    /// Whether this block visited at least one annotation expression.
    pub annotations_used: bool,

    has_nonlocal_directives: bool,
    // CPython's ste_directives retains the first location for a name. Only
    // synthetic AST input needs a separate record of its signed coordinates.
    directive_locations: Option<Box<IndexMap<Name, SourceLocationRange>>>,

    /// Optional description of the current type-variable evaluator context.
    pub scope_info: Option<&'static str>,

    /// Whether this annotation block is currently visiting an unevaluated
    /// function-local annotation.
    pub in_unevaluated_annotation: bool,

    /// Whether this comprehension scope should be inlined (PEP 709)
    /// True for list/set/dict comprehensions in non-generator expressions
    pub comp_inlined: bool,

    /// PEP 649: Reference to annotation scope for this block
    /// Annotations are compiled as a separate `__annotate__` function
    pub annotation_block: Option<Box<Self>>,

    /// PEP 649: Whether this scope has conditional annotations
    /// (annotations inside if/for/while/etc. blocks or at module level)
    pub has_conditional_annotations: bool,

    /// Whether `from __future__ import annotations` is active
    pub future_annotations: bool,

    /// Names of type parameters that should still be mangled in type param scopes.
    /// When Some, only names in this set are mangled; other names are left unmangled.
    /// Set on type param blocks for generic classes; inherited by non-class child scopes.
    pub mangled_names: Option<IndexSet<Name>>,
}

impl SymbolTable {
    fn directive_location(&self, name: &Name) -> Option<SourceLocationRange> {
        self.directive_locations.as_ref()?.get(name).copied()
    }

    fn new(
        name: Name,
        typ: CompilerScope,
        line_number: u32,
        is_nested: bool,
        block_index: usize,
    ) -> Self {
        let mut table = Self {
            name,
            typ,
            line_number,
            block_index,
            is_nested,
            is_method: false,
            symbols: IndexMap::default(),
            sub_tables: vec![],
            hidden_annotation_blocks: vec![],
            next_hidden_annotation_block: 0,
            inlined_comprehension_blocks: vec![],
            next_inlined_comprehension_block: 0,
            next_sub_table: 0,
            finally_scope_starts: None,
            varnames: Vec::new(),
            needs_class_closure: false,
            needs_classdict: false,
            can_see_class_scope: false,
            is_generator: false,
            is_coroutine: false,
            returns_value: false,
            annotations_used: false,
            has_nonlocal_directives: false,
            directive_locations: None,
            scope_info: None,
            in_unevaluated_annotation: false,
            comp_inlined: false,
            annotation_block: None,
            has_conditional_annotations: false,
            future_annotations: false,
            mangled_names: None,
        };
        // Like CPython's symtable_enter_block(), install the hidden argument
        // before scanning these evaluator scopes, but never in TypeParams.
        if matches!(
            typ,
            CompilerScope::Annotation | CompilerScope::TypeVariable | CompilerScope::TypeAlias
        ) {
            let name = Name::new_static(".format");
            let mut symbol = Symbol::new(name.clone());
            symbol.flags = SymbolFlags::DEF_PARAM | SymbolFlags::USE;
            table.symbols.insert(name.clone(), symbol);
            table.varnames.push(name);
        }
        table
    }

    pub fn scan_program(
        program: &ast::ModModule,
        source_file: SourceFile,
    ) -> SymbolTableResult<Self> {
        Self::scan_program_with_options(program, source_file, false, false, DEFAULT_RECURSION_LIMIT)
    }

    pub fn scan_program_with_options(
        program: &ast::ModModule,
        source_file: SourceFile,
        allow_top_level_await: bool,
        future_annotations: bool,
        recursion_limit: usize,
    ) -> SymbolTableResult<Self> {
        let future_end = leading_future_location(&program.body, &source_file, None);
        let future_annotations = future_annotations
            || leading_future_imports(&program.body).any(|import| {
                import
                    .names
                    .iter()
                    .any(|name| name.name.as_str() == "annotations")
            });
        Self::scan_program_with_locations(
            program,
            source_file,
            allow_top_level_await,
            future_annotations,
            recursion_limit,
            future_end,
            None,
        )
    }

    pub(crate) fn scan_program_with_locations(
        program: &ast::ModModule,
        source_file: SourceFile,
        allow_top_level_await: bool,
        future_annotations: bool,
        recursion_limit: usize,
        future_location: SourceLocationRange,
        ast_locations: Option<&AstLocations>,
    ) -> SymbolTableResult<Self> {
        let mut builder = SymbolTableBuilder::new(source_file);
        builder.allow_top_level_await = allow_top_level_await;
        builder.recursion_limit = recursion_limit;
        builder.future_location = future_location;
        builder.ast_locations = ast_locations;
        builder.future_annotations = future_annotations;
        builder.scan_statements(program.body.as_ref())?;
        builder.finish()
    }

    pub fn scan_expr(
        expr: &ast::ModExpression,
        source_file: SourceFile,
    ) -> SymbolTableResult<Self> {
        Self::scan_expr_with_options(expr, source_file, false, false, DEFAULT_RECURSION_LIMIT)
    }

    pub fn scan_expr_with_options(
        expr: &ast::ModExpression,
        source_file: SourceFile,
        allow_top_level_await: bool,
        future_annotations: bool,
        recursion_limit: usize,
    ) -> SymbolTableResult<Self> {
        let mut builder = SymbolTableBuilder::new(source_file);
        builder.allow_top_level_await = allow_top_level_await;
        builder.recursion_limit = recursion_limit;
        builder.future_annotations = future_annotations;
        builder.scan_expression(expr.body.as_ref(), ExpressionContext::Load)?;
        builder.finish()
    }

    #[must_use]
    pub fn lookup(&self, name: &Name) -> Option<&Symbol> {
        self.symbols.get(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompilerScope {
    Module,
    Class,
    Function,
    AsyncFunction,
    Lambda,
    Comprehension,
    TypeParams,
    /// PEP 649: Annotation scope for deferred evaluation
    Annotation,
    TypeAlias,
    TypeVariable,
}

impl fmt::Display for CompilerScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Module => write!(f, "module"),
            Self::Class => write!(f, "class"),
            Self::Function => write!(f, "function"),
            Self::AsyncFunction => write!(f, "async function"),
            Self::Lambda => write!(f, "lambda"),
            Self::Comprehension => write!(f, "comprehension"),
            Self::TypeParams => write!(f, "type parameter"),
            Self::Annotation => write!(f, "annotation"),
            Self::TypeAlias => write!(f, "type alias"),
            Self::TypeVariable => write!(f, "TypeVar bound"),
        }
    }
}

/// Indicator for a single symbol what the scope of this symbol is.
/// The scope can be unknown, which is unfortunate, but not impossible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolScope {
    Unknown,
    Local,
    GlobalExplicit,
    GlobalImplicit,
    Free,
    Cell,
}

impl SymbolScope {
    /// Returns the [`i32`] representation of this symbol scope.
    ///
    /// # See also
    /// [CPython's definition](https://github.com/python/cpython/blob/v3.14.6/Include/internal/pycore_symtable.h#L180-L184)
    #[must_use]
    pub const fn as_i32(&self) -> i32 {
        match self {
            Self::Unknown => 0,
            Self::Local => 1,
            Self::GlobalExplicit => 2,
            Self::GlobalImplicit => 3,
            Self::Free => 4,
            Self::Cell => 5,
        }
    }
}

impl From<SymbolScope> for i32 {
    fn from(scope: SymbolScope) -> Self {
        scope.as_i32()
    }
}

bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    pub struct SymbolFlags: u16 {
        const DEF_GLOBAL   = 1;
        const DEF_LOCAL    = 2;
        const DEF_PARAM    = 2 << 1;
        const DEF_NONLOCAL = 2 << 2;
        const USE          = 2 << 3;
        /// indicates that the symbol is a free variable in a class method from the scope that the
        /// class is defined in, e.g.:
        /// ```python
        /// def foo(x):
        ///     class A:
        ///         def method(self):
        ///             return x // is_free_class
        /// ```
        const DEF_FREE_CLASS = 2 << 5;
        const DEF_IMPORT     = 2 << 6;
        const DEF_ANNOT      = 2 << 7;
        const DEF_COMP_ITER  = 2 << 8;
        const DEF_TYPE_PARAM = 2 << 9;
        const DEF_COMP_CELL  = 2 << 10;
        const DEF_BOUND = (
            Self::DEF_LOCAL.bits()
            | Self::DEF_PARAM.bits()
            | Self::DEF_IMPORT.bits()
            | Self::DEF_TYPE_PARAM.bits()
        );
    }
}

/// A single symbol in a table. Has various properties such as the scope
/// of the symbol, and also the various uses of the symbol.
#[derive(Debug, Clone)]
pub struct Symbol {
    pub name: Name,
    pub scope: SymbolScope,
    pub flags: SymbolFlags,
    pub location: Option<SourceLocation>,
    pub end_location: Option<SourceLocation>,
}

impl Symbol {
    fn new(name: Name) -> Self {
        Self {
            name,
            // table,
            scope: SymbolScope::Unknown,
            flags: SymbolFlags::empty(),
            location: None,
            end_location: None,
        }
    }

    #[must_use]
    pub const fn is_global(&self) -> bool {
        matches!(
            self.scope,
            SymbolScope::GlobalExplicit | SymbolScope::GlobalImplicit
        )
    }

    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self.scope, SymbolScope::Local | SymbolScope::Cell)
    }

    #[must_use]
    pub const fn is_bound(&self) -> bool {
        self.flags.intersects(SymbolFlags::DEF_BOUND)
    }
}

#[derive(Debug)]
pub struct SymbolTableError {
    error: String,
    location: Option<SourceLocation>,
    end_location: Option<SourceLocation>,
    ast_location: Option<SourceLocationRange>,
}

impl SymbolTableError {
    #[must_use]
    pub fn into_codegen_error(self, source_path: String) -> CodegenError {
        let error = if self.error == RECURSION_ERROR {
            CodegenErrorType::RecursionError
        } else if let Some(location) = self.ast_location {
            CodegenErrorType::AstAttributeDiagnostic {
                error: Box::new(CodegenErrorType::SymbolTable(self.error)),
                location,
            }
        } else {
            CodegenErrorType::SymbolTable(self.error)
        };
        CodegenError {
            location: self.location,
            end_location: self.end_location,
            error,
            source_path,
        }
    }
}

type SymbolTableResult<T = ()> = Result<T, SymbolTableError>;

impl core::fmt::Debug for SymbolTable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "SymbolTable({:?} symbols, {:?} sub scopes)",
            self.symbols.len(),
            self.sub_tables.len()
        )
    }
}

/* Perform some sort of analysis on nonlocals, globals etc..
  See also: https://github.com/python/cpython/blob/main/Python/symtable.c#L410
*/
fn analyze_symbol_table(
    symbol_table: &mut SymbolTable,
    has_module_nonlocal: bool,
) -> SymbolTableResult {
    // CPython's analyze_block() checks the current scope's directives
    // before its children. Do this for the module, where no enclosing
    // binding can make a nonlocal valid. Statement scanning has already
    // finished, so later scan errors still take precedence.
    if has_module_nonlocal
        && let Some(symbol) = symbol_table
            .symbols
            .values()
            .find(|symbol| symbol.flags.contains(SymbolFlags::DEF_NONLOCAL))
    {
        let error = if symbol.flags.contains(SymbolFlags::DEF_GLOBAL) {
            format!("name '{}' is nonlocal and global", symbol.name)
        } else {
            "nonlocal declaration not allowed at module level".into()
        };
        return Err(SymbolTableError {
            error,
            location: symbol.location,
            end_location: symbol.end_location,
            ast_location: symbol_table.directive_location(&symbol.name),
        });
    }

    let mut analyzer = SymbolTableAnalyzer::default();
    // Discard the newfree set at the top level - it's only needed for propagation
    // Pass None for class_entry at top level
    let _newfree = analyzer.analyze_symbol_table(symbol_table, None)?;
    Ok(())
}

/* Drop __class__ and __classdict__ from free variables in class scope
   and set the appropriate flags. Equivalent to drop_class_free().
   See: https://github.com/python/cpython/blob/main/Python/symtable.c#L884

   This function removes __class__ and __classdict__ from the
   `newfree` set (which contains free variables collected from all child scopes)
   and sets the corresponding flags on the class's symbol table entry.
*/
fn drop_class_free(symbol_table: &mut SymbolTable, newfree: &mut IndexSet<Name>) {
    // Check if __class__ is in the free variables collected from children
    // If found, it means a child scope (method) references __class__
    if newfree.shift_remove("__class__") {
        symbol_table.needs_class_closure = true;
    }

    // Check if __classdict__ is in the free variables collected from children
    if newfree.shift_remove("__classdict__") {
        symbol_table.needs_classdict = true;
    }

    // Check if __conditional_annotations__ is in the free variables collected from children
    // Remove it from free set - it's handled specially in class scope
    if newfree.shift_remove("__conditional_annotations__") {
        symbol_table.has_conditional_annotations = true;
    }
}

/// PEP 709: Merge symbols from an inlined comprehension into the parent scope.
/// Matches symtable.c inline_comprehension().
fn inline_comprehension(
    parent_symbols: &mut SymbolMap,
    comp: &SymbolTable,
    comp_free: &mut IndexSet<Name>,
    inlined_cells: &mut IndexSet<Name>,
    parent_type: CompilerScope,
) -> IndexSet<Name> {
    let mut removed_class_implicits = IndexSet::default();
    for (name, sub_symbol) in &comp.symbols {
        // Skip the .0 parameter
        if sub_symbol.flags.contains(SymbolFlags::DEF_PARAM) {
            continue;
        }

        // Track inlined cells
        if sub_symbol.scope == SymbolScope::Cell
            || sub_symbol.flags.contains(SymbolFlags::DEF_COMP_CELL)
        {
            inlined_cells.insert(name.clone());
        }

        // `__class__` is never allowed to be free through a class scope, see
        // drop_class_free(). `__classdict__` and `__conditional_annotations__`
        // have no binding to reach either, and unlike CPython -- which fails with
        // an internal error while compiling such a class -- they resolve as
        // globals here.
        let scope = if sub_symbol.scope == SymbolScope::Free
            && parent_type == CompilerScope::Class
            && matches!(
                name.as_str(),
                "__class__" | "__classdict__" | "__conditional_annotations__"
            ) {
            let is_free_in_child = comp.sub_tables.iter().any(|child| {
                child
                    .symbols
                    .get(name)
                    .is_some_and(|s| s.scope == SymbolScope::Free)
            });
            if !is_free_in_child {
                comp_free.swap_remove(name);
            }
            removed_class_implicits.insert(name.clone());
            SymbolScope::GlobalImplicit
        } else {
            sub_symbol.scope
        };

        if let Some(existing) = parent_symbols.get_mut(name) {
            // A name the parent only learned about as a free variable of this
            // comprehension carries no definition of its own; the comprehension's
            // flags are what describe it.
            if existing
                .flags
                .difference(SymbolFlags::DEF_FREE_CLASS)
                .is_empty()
            {
                existing.flags.insert(sub_symbol.flags);
                existing.scope = scope;
            }
            // Propagate references to enclosing bindings, not class locals or
            // comprehension-local iteration variables.
            if scope == SymbolScope::Free
                && parent_type != CompilerScope::Class
                && sub_symbol.flags.contains(SymbolFlags::USE)
            {
                existing.flags.insert(SymbolFlags::USE);
            }
            // Name exists in parent
            if existing.is_bound() && parent_type != CompilerScope::Class {
                // Check if the name is free in any child of the comprehension
                let is_free_in_child = comp.sub_tables.iter().any(|child| {
                    child
                        .symbols
                        .get(name)
                        .is_some_and(|s| s.scope == SymbolScope::Free)
                });
                if !is_free_in_child {
                    comp_free.swap_remove(name);
                }
            }
        } else {
            // Name doesn't exist in parent, copy the comprehension binding.
            // Matches inline_comprehension(): newly introduced
            // comprehension locals stay locals in the parent scope.
            let mut symbol = sub_symbol.clone();
            symbol.scope = scope;
            parent_symbols.insert(name.clone(), symbol);
        }

        // An inlined comprehension contributes its symbols before
        // update_symbols(), including forwarding-only FREE entries. Those
        // entries have no flags of their own but are no longer placeholders
        // introduced solely to forward a nested scope's free variable.
        if parent_type == CompilerScope::Class
            && scope == SymbolScope::Free
            && comp_free.contains(name)
        {
            parent_symbols
                .get_mut(name)
                .unwrap()
                .flags
                .insert(SymbolFlags::DEF_FREE_CLASS);
        }
    }
    removed_class_implicits
}

type SymbolMap = IndexMap<Name, Symbol>;

mod stack {
    use alloc::vec::Vec;
    use core::ptr::NonNull;
    pub(super) struct StackStack<T> {
        v: Vec<NonNull<T>>,
    }
    impl<T> Default for StackStack<T> {
        fn default() -> Self {
            Self { v: Vec::new() }
        }
    }
    impl<T> StackStack<T> {
        /// Appends a reference to this stack for the duration of the function `f`. When `f`
        /// returns, the reference will be popped off the stack.
        #[cfg(feature = "std")]
        pub(super) fn with_append<F, R>(&mut self, x: &mut T, f: F) -> R
        where
            F: FnOnce(&mut Self) -> R,
        {
            self.v.push(x.into());
            let res = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| f(self)));
            self.v.pop();
            res.unwrap_or_else(|x| std::panic::resume_unwind(x))
        }

        /// Appends a reference to this stack for the duration of the function `f`. When `f`
        /// returns, the reference will be popped off the stack.
        ///
        /// Without std, panic cleanup is not guaranteed (no catch_unwind).
        #[cfg(not(feature = "std"))]
        pub fn with_append<F, R>(&mut self, x: &mut T, f: F) -> R
        where
            F: FnOnce(&mut Self) -> R,
        {
            self.v.push(x.into());
            let result = f(self);
            self.v.pop();
            result
        }

        pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &T> + '_ {
            self.as_ref().iter().copied()
        }
        pub(super) fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut T> + '_ {
            self.as_mut().iter_mut().map(|x| &mut **x)
        }
        pub(super) fn len(&self) -> usize {
            self.v.len()
        }
        pub(super) fn is_empty(&self) -> bool {
            self.len() == 0
        }

        pub(super) fn as_ref(&self) -> &[&T] {
            unsafe { &*(self.v.as_slice() as *const [NonNull<T>] as *const [&T]) }
        }

        pub(super) fn as_mut(&mut self) -> &mut [&mut T] {
            unsafe { &mut *(self.v.as_mut_slice() as *mut [NonNull<T>] as *mut [&mut T]) }
        }
    }
}
use stack::StackStack;

/// Symbol table analysis. Can be used to analyze a fully
/// build symbol table structure. It will mark variables
/// as local variables for example.
#[derive(Default)]
#[repr(transparent)]
struct SymbolTableAnalyzer {
    tables: StackStack<(SymbolMap, CompilerScope)>,
}

enum OuterBinding {
    Global,
    Local(usize),
}

impl SymbolTableAnalyzer {
    /// Analyze a symbol table and return the set of free variables.
    /// See symtable.c analyze_block().
    /// class_entry: PEP 649 - enclosing class symbols for annotation scopes
    fn analyze_symbol_table(
        &mut self,
        symbol_table: &mut SymbolTable,
        class_entry: Option<&SymbolMap>,
    ) -> SymbolTableResult<IndexSet<Name>> {
        // CPython's analyze_block() checks explicit directives before processing
        // child blocks. This read-only phase leaves closure propagation below.
        if symbol_table.typ != CompilerScope::Module && symbol_table.has_nonlocal_directives {
            for symbol in symbol_table.symbols.values() {
                if symbol.flags.contains(SymbolFlags::DEF_NONLOCAL) && symbol.location.is_some() {
                    self.validate_nonlocal(symbol, symbol_table.directive_location(&symbol.name))?;
                }
            }
        }

        let symbols = core::mem::take(&mut symbol_table.symbols);
        let sub_tables = &mut *symbol_table.sub_tables;

        let annotation_block = &mut symbol_table.annotation_block;

        // PEP 649: Determine class_entry to pass to children
        let is_class = symbol_table.typ == CompilerScope::Class;

        // Clone class symbols if needed for child scopes with can_see_class_scope
        let needs_class_symbols = (is_class
            && (sub_tables.iter().any(|st| st.can_see_class_scope)
                || annotation_block
                    .as_ref()
                    .is_some_and(|b| b.can_see_class_scope)))
            || (!is_class
                && class_entry.is_some()
                && sub_tables.iter().any(|st| st.can_see_class_scope));

        let mut class_symbols = (is_class && needs_class_symbols).then(|| symbols.clone());

        let mut child_frees: Vec<IndexSet<Name>> = Vec::new();
        let mut annotation_free = None;
        let mut inlined_cells = IndexSet::default();
        let mut info = (symbols, symbol_table.typ);
        self.tables.with_append(&mut info, |list| {
            let inner_scope = unsafe { &mut *(list as *mut _ as *mut Self) };
            let mut annotation = annotation_block
                .as_deref_mut()
                .filter(|block| !block.future_annotations);

            for child in sub_tables.iter_mut() {
                // AnnAssign's shared annotation block enters ste_children when
                // first created. It observes earlier, but not later, inline
                // comprehension bindings in its enclosing class.
                if annotation
                    .as_ref()
                    .is_some_and(|ann| ann.block_index < child.block_index)
                {
                    let ann = annotation.take().unwrap();
                    let entry = if is_class {
                        class_symbols.as_ref()
                    } else {
                        class_entry
                    };
                    let entry = ann.can_see_class_scope.then_some(entry).flatten();
                    annotation_free = Some(inner_scope.analyze_symbol_table(ann, entry)?);
                }
                let entry = if is_class {
                    class_symbols.as_ref()
                } else {
                    class_entry
                };
                let entry = child.can_see_class_scope.then_some(entry).flatten();
                let mut free = inner_scope.analyze_symbol_table(child, entry)?;
                // PEP 709: merge inlined comprehension symbols into the
                // parent without bailing out on name conflicts. CPython
                // updates the enclosing class namespace before the
                // next child's analysis, but not the outer binding set.
                if child.comp_inlined
                    && let Some(class_symbols) = &mut class_symbols
                {
                    let removed = inline_comprehension(
                        class_symbols,
                        child,
                        &mut free,
                        &mut inlined_cells,
                        CompilerScope::Class,
                    );
                    for name in removed {
                        child.symbols.shift_remove(name.as_str());
                    }
                }
                child_frees.push(free);
            }
            if let Some(ann) = annotation {
                let entry = if is_class {
                    class_symbols.as_ref()
                } else {
                    class_entry
                };
                let entry = ann.can_see_class_scope.then_some(entry).flatten();
                annotation_free = Some(inner_scope.analyze_symbol_table(ann, entry)?);
            }
            Ok(())
        })?;

        symbol_table.symbols = info.0;
        let class_inlined = class_symbols.is_some();
        if let Some(class_symbols) = class_symbols {
            symbol_table.symbols.extend(class_symbols);
        }
        let mut newfree = IndexSet::default();
        for (child, mut child_free) in sub_tables.iter_mut().zip(child_frees) {
            if child.comp_inlined && !class_inlined {
                let removed = inline_comprehension(
                    &mut symbol_table.symbols,
                    child,
                    &mut child_free,
                    &mut inlined_cells,
                    symbol_table.typ,
                );
                for name in removed {
                    child.symbols.shift_remove(name.as_str());
                }
            }
            newfree.extend(child_free);
        }
        // The non-stringized AnnAssign block is a child in CPython's
        // analyze_block(), even when its expressions will not emit code.
        if let Some(ann_free) = &annotation_free {
            newfree.extend(ann_free.iter().cloned());
        }

        let mut inlined_blocks = Vec::new();
        let mut idx = 0;
        while idx < symbol_table.sub_tables.len() {
            if symbol_table.sub_tables[idx].comp_inlined {
                let comp = symbol_table.sub_tables.remove(idx);
                let nested_inlined_blocks = comp.inlined_comprehension_blocks.clone();
                let children = comp.sub_tables.clone();
                let inserted = children.len();
                inlined_blocks.push(comp);
                inlined_blocks.extend(nested_inlined_blocks);
                symbol_table.sub_tables.splice(idx..idx, children);
                idx += inserted;
            } else {
                idx += 1;
            }
        }
        symbol_table
            .inlined_comprehension_blocks
            .extend(inlined_blocks);

        let sub_tables = &*symbol_table.sub_tables;

        for symbol in symbol_table.symbols.values_mut() {
            if inlined_cells.contains(&symbol.name) {
                symbol.flags.insert(SymbolFlags::DEF_COMP_CELL);
            }
        }

        // Analyze symbols in current scope
        let function_like_scope = SymbolTableBuilder::is_function_like_scope(symbol_table.typ);
        // Class implicit cells satisfy child requests, not this scope's own
        // closure. Keep its free names out of drop_class_free().
        let mut scope_free = IndexSet::default();
        for symbol in symbol_table.symbols.values_mut() {
            let already_cell = symbol.scope == SymbolScope::Cell;
            self.analyze_symbol(symbol, symbol_table.typ, sub_tables, class_entry)?;

            // A cell copied from an inlined comprehension was already CELL
            // before analyze_cells(); it must not consume a sibling's free
            // entry. Only a local promoted in this block consumes it.
            if function_like_scope && !already_cell && symbol.scope == SymbolScope::Cell {
                newfree.shift_remove(symbol.name.as_str());
            }

            // Collect free variables from this scope
            if symbol.scope == SymbolScope::Free
                || symbol.flags.contains(SymbolFlags::DEF_FREE_CLASS)
            {
                scope_free.insert(symbol.name.clone());
            }
        }

        // CPython analyze_cells() promotes locals after merging child frees.
        // An inlined comprehension can introduce a LOCAL that another child
        // already refers to as FREE. That child needs a cell even when the
        // comprehension itself does not close over the iteration variable.
        if function_like_scope {
            for symbol in symbol_table.symbols.values_mut() {
                if symbol.scope == SymbolScope::Local
                    && (newfree.shift_remove(&symbol.name) || inlined_cells.contains(&symbol.name))
                {
                    symbol.scope = SymbolScope::Cell;
                }
            }
        }

        // Handle class-specific implicit cells
        if symbol_table.typ == CompilerScope::Class {
            drop_class_free(symbol_table, &mut newfree);
        }

        // update_symbols(..., classflag): after class implicit frees
        // are dropped, a class block, or an annotation/type-params block that
        // can see a class scope, records existing child-free names with
        // DEF_FREE_CLASS. This preserves the current scope's own lookup kind
        // (for example GLOBAL_IMPLICIT via __classdict__) while still making
        // the name available as a closure cell for nested children such as
        // generator expressions.
        if symbol_table.typ == CompilerScope::Class || symbol_table.can_see_class_scope {
            for name in &newfree {
                if let Some(symbol) = symbol_table.symbols.get_mut(name)
                    // Forwarding-only entries do not exist until update_symbols()
                    // inserts them as FREE; they do not get DEF_FREE_CLASS.
                    && !symbol.flags.is_empty()
                {
                    symbol.flags.insert(SymbolFlags::DEF_FREE_CLASS);
                }
            }
        }

        newfree.extend(scope_free);
        Ok(newfree)
    }

    fn validate_nonlocal(
        &self,
        symbol: &Symbol,
        ast_location: Option<SourceLocationRange>,
    ) -> SymbolTableResult {
        let error = if symbol.flags.contains(SymbolFlags::DEF_GLOBAL) {
            format!("name '{}' is nonlocal and global", symbol.name)
        } else if self.tables.is_empty() {
            format!(
                "nonlocal {} defined at place without an enclosing scope",
                symbol.name
            )
        } else if self.tables.len() < 2
            || !matches!(
                self.find_outer_binding(&symbol.name),
                Some(OuterBinding::Local(_))
            )
        {
            format!("no binding for nonlocal '{}' found", symbol.name)
        } else {
            // Keep the existing type-parameter lookup rules.
            for (symbols, _typ) in self.tables.iter().rev() {
                if let Some(sym) = symbols.get(&symbol.name) {
                    if sym.flags.contains(SymbolFlags::DEF_TYPE_PARAM) {
                        return Err(SymbolTableError {
                            error: format!(
                                "nonlocal binding not allowed for type parameter '{}'",
                                symbol.name
                            ),
                            location: symbol.location,
                            end_location: symbol.end_location,
                            ast_location,
                        });
                    }
                    if sym.is_bound() {
                        break;
                    }
                }
            }
            return Ok(());
        };
        Err(SymbolTableError {
            error,
            location: symbol.location,
            end_location: symbol.end_location,
            ast_location,
        })
    }

    fn analyze_symbol(
        &mut self,
        symbol: &mut Symbol,
        st_typ: CompilerScope,
        sub_tables: &[SymbolTable],
        class_entry: Option<&SymbolMap>,
    ) -> SymbolTableResult {
        if symbol.flags.contains(SymbolFlags::DEF_NONLOCAL)
            && (st_typ == CompilerScope::Module || symbol.location.is_none())
        {
            // Generated nonlocal bindings have no explicit directive.
            self.validate_nonlocal(symbol, None)?;
        }
        match symbol.scope {
            SymbolScope::Free if symbol.flags.contains(SymbolFlags::DEF_NONLOCAL) => {
                self.found_in_outer_scope(&symbol.name);
            }
            SymbolScope::Free => {}
            SymbolScope::GlobalExplicit | SymbolScope::GlobalImplicit => {}
            SymbolScope::Local | SymbolScope::Cell => {}
            SymbolScope::Unknown => {
                // Try hard to figure out what the scope of this symbol is.
                let scope = if symbol.is_bound() {
                    if symbol.flags.contains(SymbolFlags::DEF_COMP_CELL)
                        && matches!(st_typ, CompilerScope::Module | CompilerScope::Class)
                    {
                        // CPython keeps comprehension-only cells in
                        // module/class scopes as normal local/name
                        // bindings and uses DEF_COMP_CELL to allocate the
                        // synthetic cell slot. The spliced comp child
                        // should not force the outer name itself to CELL.
                        SymbolScope::Local
                    } else {
                        self.found_in_inner_scope(sub_tables, &symbol.name, st_typ)
                            .unwrap_or(SymbolScope::Local)
                    }
                } else if let Some(scope) = class_entry
                    .and_then(|class_symbols| class_symbols.get(&symbol.name))
                    .and_then(|class_sym| {
                        // A comprehension's temporary target does not supply
                        // the compiler-generated class namespace cell. Do not
                        // let its merged symbol hide that closure dependency.
                        if symbol.name == "__classdict__"
                            && class_sym.flags.contains(SymbolFlags::DEF_COMP_ITER)
                        {
                            None
                        } else if class_sym.flags.contains(SymbolFlags::DEF_GLOBAL) {
                            Some(SymbolScope::GlobalExplicit)
                        } else if class_sym.is_bound() && class_sym.scope != SymbolScope::Free {
                            // If name is bound in enclosing class, use GlobalImplicit
                            // so it can be accessed via __classdict__
                            Some(SymbolScope::GlobalImplicit)
                        } else {
                            None
                        }
                    })
                {
                    scope
                } else if let Some(scope) = self.found_in_outer_scope(&symbol.name) {
                    // If found in enclosing scope (function/TypeParams), use that
                    scope
                } else {
                    // A name bound nowhere is global.
                    SymbolScope::GlobalImplicit
                };
                symbol.scope = scope;
            }
        }
        Ok(())
    }

    fn find_outer_binding(&self, name: &Name) -> Option<OuterBinding> {
        let mut decl_depth = None;
        for (i, (symbols, typ)) in self.tables.iter().rev().enumerate() {
            if matches!(typ, CompilerScope::Module)
                || matches!(typ, CompilerScope::Class if name != "__class__" && name != "__classdict__" && name != "__conditional_annotations__")
            {
                continue;
            }

            // __class__ and __classdict__ are implicitly declared in class scope
            // This handles the case where nested scopes reference them
            if (name == "__class__" || name == "__classdict__")
                && matches!(typ, CompilerScope::Class)
            {
                decl_depth = Some(i);
                break;
            }

            // __conditional_annotations__ is implicitly declared in class scope
            // for classes with conditional annotations
            if name == "__conditional_annotations__" && matches!(typ, CompilerScope::Class) {
                decl_depth = Some(i);
                break;
            }

            if let Some(sym) = symbols.get(name) {
                match sym.scope {
                    // A global declaration binds nothing, so a name it covers is
                    // global here only by not being found anywhere else.
                    SymbolScope::GlobalExplicit => return Some(OuterBinding::Global),
                    SymbolScope::GlobalImplicit => {}
                    _ => {
                        if sym.is_bound() {
                            decl_depth = Some(i);
                            break;
                        }
                    }
                }
            }
        }

        decl_depth.map(OuterBinding::Local)
    }

    fn found_in_outer_scope(&mut self, name: &Name) -> Option<SymbolScope> {
        let decl_depth = match self.find_outer_binding(name)? {
            OuterBinding::Global => return Some(SymbolScope::GlobalImplicit),
            OuterBinding::Local(depth) => depth,
        };
        // decl_depth is the number of tables between the current one and
        // the one that declared the cell var
        // For implicit class scope variables (__classdict__, __conditional_annotations__),
        // only propagate free to annotation/type-param scopes, not regular functions.
        // Regular method functions don't need these in their freevars.
        let is_class_implicit = name == "__classdict__" || name == "__conditional_annotations__";

        for (table, typ) in self.tables.iter_mut().rev().take(decl_depth) {
            if is_class_implicit
                && matches!(
                    typ,
                    CompilerScope::Function | CompilerScope::AsyncFunction | CompilerScope::Lambda
                )
            {
                // Skip: don't add __classdict__/__conditional_annotations__
                // as free vars in regular functions — only annotation/type scopes need them
            } else if !table.contains_key(name) {
                let mut symbol = Symbol::new(name.clone());
                symbol.scope = SymbolScope::Free;
                table.insert(name.to_owned(), symbol);
            }
        }
        Some(SymbolScope::Free)
    }

    fn found_in_inner_scope(
        &self,
        sub_tables: &[SymbolTable],
        name: &Name,
        st_typ: CompilerScope,
    ) -> Option<SymbolScope> {
        sub_tables.iter().find_map(|st| {
            // PEP 709: For inlined comprehensions, check their children
            // instead of the comp itself (its symbols are merged into parent).
            if st.comp_inlined {
                return self.found_in_inner_scope(&st.sub_tables, name, st_typ);
            }
            let sym = st.symbols.get(name)?;
            if sym.scope == SymbolScope::Free
                || (sym.flags.contains(SymbolFlags::DEF_FREE_CLASS)
                    && !matches!(st_typ, CompilerScope::Module))
            {
                if st_typ == CompilerScope::Class {
                    None
                } else {
                    Some(SymbolScope::Cell)
                }
            } else if sym.scope == SymbolScope::GlobalExplicit && self.tables.is_empty() {
                // the symbol is defined on the module level, and an inner scope declares
                // a global that points to it
                Some(SymbolScope::GlobalExplicit)
            } else {
                None
            }
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum SymbolUsage {
    Global,
    Nonlocal,
    Used,
    Assigned,
    Imported,
    AnnotationAssigned,
    Parameter,
    Iter,
    TypeParam,
}

bitflags! {
    // Statement traversal state, owned by the current lexical scope.
    #[derive(Clone, Copy)]
    struct ScanRegion: u8 {
        const CONDITIONAL = 1 << 0;
        const TRY = 1 << 1;
    }
}

/// A scope owns a statement visit region only while its visit is active.
#[derive(Clone, Copy)]
struct ActiveScanRegion {
    owner: usize,
    flags: ScanRegion,
}

const NO_FUTURE_LOCATION: SourceLocationRange = SourceLocationRange {
    line: -1,
    end_line: -1,
    col: -1,
    end_col: -1,
};

pub(crate) fn leading_future_location(
    body: &[ast::Stmt],
    source: &SourceFile,
    locations: Option<&AstLocations>,
) -> SourceLocationRange {
    leading_future_imports(body)
        .last()
        .map_or(NO_FUTURE_LOCATION, |import| {
            signed_location(
                source,
                CompilerSourceSpan {
                    range: import.range,
                    location: locations.and_then(|locations| node_location(locations, import)),
                },
            )
        })
}

struct SymbolTableBuilder<'a> {
    class_name: Option<Name>,
    // Scope stack.
    tables: Vec<SymbolTable>,
    future_annotations: bool,
    allow_top_level_await: bool,
    has_module_nonlocal: bool,
    source_file: SourceFile,
    // Track if we're inside an iterable definition expression (for nested comprehensions)
    in_iter_def_exp: bool,
    // yield/yield from inside comprehension scopes is rejected with a
    // message that names the comprehension kind.
    comprehension_yield_context: Option<&'static str>,
    active_scan_region: Option<ActiveScanRegion>,
    // Mirrors symtable ENTER_RECURSIVE guards during compilation.
    recursion_depth: usize,
    recursion_limit: usize,
    next_block_index: usize,
    future_location: SourceLocationRange,
    ast_locations: Option<&'a AstLocations>,
}

/// Enum to indicate in what mode an expression
/// was used.
/// In cpython this is stored in the AST, but I think this
/// is not logical, since it is not context free.
#[derive(Copy, Clone, PartialEq)]
enum ExpressionContext {
    Load,
    Store,
    Delete,
    Iter,
}

impl SymbolTableBuilder<'_> {
    fn new(source_file: SourceFile) -> Self {
        let mut this = Self {
            class_name: None,
            tables: vec![],
            future_annotations: false,
            allow_top_level_await: false,
            has_module_nonlocal: false,
            source_file,
            in_iter_def_exp: false,
            comprehension_yield_context: None,
            active_scan_region: None,
            recursion_depth: 0,
            recursion_limit: DEFAULT_RECURSION_LIMIT,
            next_block_index: 0,
            future_location: NO_FUTURE_LOCATION,
            ast_locations: None,
        };
        this.enter_scope(&"top".into(), CompilerScope::Module, 0);
        this
    }

    fn is_function_like_scope(typ: CompilerScope) -> bool {
        matches!(
            typ,
            CompilerScope::Function
                | CompilerScope::AsyncFunction
                | CompilerScope::Lambda
                | CompilerScope::Comprehension
                | CompilerScope::Annotation
                | CompilerScope::TypeAlias
                | CompilerScope::TypeVariable
                | CompilerScope::TypeParams
        )
    }

    fn finish(mut self) -> Result<SymbolTable, SymbolTableError> {
        assert_eq!(self.tables.len(), 1);
        let mut symbol_table = self.tables.pop().unwrap();
        // Propagate future_annotations to the symbol table
        symbol_table.future_annotations = self.future_annotations;
        analyze_symbol_table(&mut symbol_table, self.has_module_nonlocal)?;
        Ok(symbol_table)
    }

    fn enter_scope(&mut self, name: &Name, typ: CompilerScope, line_number: u32) {
        let parent = self.tables.last();
        let is_nested =
            parent.is_some_and(|table| table.is_nested || Self::is_function_like_scope(table.typ));
        let is_method = parent.is_some_and(|table| {
            table.typ == CompilerScope::Class
                && matches!(
                    typ,
                    CompilerScope::Function
                        | CompilerScope::AsyncFunction
                        | CompilerScope::Lambda
                        | CompilerScope::Comprehension
                )
        });
        // Inherit mangled_names from parent for non-class scopes
        let inherited_mangled_names = self
            .tables
            .last()
            .and_then(|t| t.mangled_names.clone())
            .filter(|_| typ != CompilerScope::Class);
        let block_index = self.next_block_index;
        self.next_block_index += 1;
        let mut table = SymbolTable::new(name.to_owned(), typ, line_number, is_nested, block_index);
        table.is_method = is_method;
        table.future_annotations = self.future_annotations;
        table.mangled_names = inherited_mangled_names;
        self.tables.push(table);
    }

    fn enter_type_param_block(
        &mut self,
        name: &Name,
        range: TextRange,
        for_class: bool,
        has_defaults: bool,
        has_kwdefaults: bool,
    ) -> SymbolTableResult {
        // Check if we're in a class scope
        let in_class = self
            .tables
            .last()
            .is_some_and(|t| t.typ == CompilerScope::Class);

        self.enter_scope(
            name,
            CompilerScope::TypeParams,
            self.line_index_start(range),
        );

        // Set properties on the newly created type param scope
        if let Some(table) = self.tables.last_mut() {
            table.can_see_class_scope = in_class;
            // For generic classes, create mangled_names set so that only
            // type parameter names get mangled (not bases or other expressions)
            if for_class {
                table.mangled_names = Some(IndexSet::default());
            }
        }

        // Add __classdict__ as a USE symbol in type param scope if in class
        if in_class {
            self.register_name(&"__classdict__".into(), SymbolUsage::Used, range)?;
        }

        if for_class {
            // It gets set when we create the type params tuple and used when
            // we build up the bases.
            self.register_name(&".type_params".into(), SymbolUsage::Assigned, range)?;
            self.register_name(&".type_params".into(), SymbolUsage::Used, range)?;
            self.register_name(&".generic_base".into(), SymbolUsage::Assigned, range)?;
            self.register_name(&".generic_base".into(), SymbolUsage::Used, range)?;
        }
        if has_defaults {
            self.register_name(&".defaults".into(), SymbolUsage::Parameter, range)?;
        }
        if has_kwdefaults {
            self.register_name(&".kwdefaults".into(), SymbolUsage::Parameter, range)?;
        }

        Ok(())
    }

    /// Pop symbol table and add to sub table of parent table.
    fn leave_scope(&mut self) {
        let table = self.tables.pop().unwrap();
        self.tables.last_mut().unwrap().sub_tables.push(table);
    }

    /// Pop symbol table without adding it to the parent children list.
    fn discard_scope(&mut self) -> SymbolTable {
        self.tables.pop().unwrap()
    }

    fn resolve_future_annotation_names_as_globals(table: &mut SymbolTable) {
        for symbol in table.symbols.values_mut() {
            if symbol.scope == SymbolScope::Unknown
                && symbol.flags.contains(SymbolFlags::USE)
                && !symbol.is_bound()
            {
                symbol.scope = SymbolScope::GlobalImplicit;
            }
        }
    }

    /// Enter annotation scope (PEP 649)
    /// Creates or reuses the annotation block for the current scope
    fn enter_annotation_scope(&mut self, line_number: u32) {
        let (can_see_class_scope, is_nested, needs_annotation_block) = {
            let current = self.tables.last().unwrap();
            (
                current.typ == CompilerScope::Class || current.can_see_class_scope,
                current.is_nested || Self::is_function_like_scope(current.typ),
                current.annotation_block.is_none(),
            )
        };

        // Create annotation block if not exists
        if needs_annotation_block {
            let block_index = self.next_block_index;
            self.next_block_index += 1;
            let mut annotation_table = SymbolTable::new(
                Name::new_static("__annotate__"),
                CompilerScope::Annotation,
                line_number,
                is_nested,
                block_index,
            );
            // Annotation scope in class can see class scope
            annotation_table.can_see_class_scope = can_see_class_scope;
            annotation_table.future_annotations = self.future_annotations;
            self.tables.last_mut().unwrap().annotation_block = Some(Box::new(annotation_table));
        }

        // Take the annotation block and push to stack for processing
        let annotation_table = self
            .tables
            .last_mut()
            .unwrap()
            .annotation_block
            .take()
            .unwrap();
        self.tables.push(*annotation_table);

        if needs_annotation_block && can_see_class_scope && !self.future_annotations {
            // Keep the class cell independently of how the annotation's
            // __classdict__ name resolves (including an explicit global).
            let parent = self.tables.len() - 2;
            if self.tables[parent].typ == CompilerScope::Class {
                self.tables[parent].needs_classdict = true;
            }
            let table = self.tables.last_mut().unwrap();
            let name = Name::new_static("__classdict__");
            table
                .symbols
                .entry(name.clone())
                .or_insert_with(|| Symbol::new(name))
                .flags
                .insert(SymbolFlags::USE);
        }
    }

    /// Leave annotation scope (PEP 649)
    /// Stores the annotation block back to parent instead of sub_tables
    fn leave_annotation_scope(&mut self) {
        let mut table = self.tables.pop().unwrap();
        if self.future_annotations {
            Self::resolve_future_annotation_names_as_globals(&mut table);
        }
        // Store back to parent's annotation_block (not sub_tables)
        let parent = self.tables.last_mut().unwrap();
        parent.annotation_block = Some(Box::new(table));
    }

    /// Walk up the scope chain to determine if we're inside an async function.
    /// Annotation and TypeParams scopes act as async barriers (always non-async).
    /// Comprehension scopes are transparent (inherit parent's async context).
    fn is_in_async_context(&self) -> bool {
        for table in self.tables.iter().rev() {
            match table.typ {
                CompilerScope::AsyncFunction => return true,
                CompilerScope::Function
                | CompilerScope::Lambda
                | CompilerScope::Class
                | CompilerScope::Module
                | CompilerScope::Annotation
                | CompilerScope::TypeAlias
                | CompilerScope::TypeVariable
                | CompilerScope::TypeParams => return false,
                // Comprehension inherits parent's async context
                CompilerScope::Comprehension => continue,
            }
        }
        false
    }

    fn allows_top_level_await(&self) -> bool {
        self.allow_top_level_await
            && self
                .tables
                .last()
                .is_some_and(|table| table.typ == CompilerScope::Module)
    }

    fn line_index_start(&self, range: TextRange) -> u32 {
        self.source_file
            .to_source_code()
            .line_index(range.start())
            .get() as _
    }

    fn scan_statements(&mut self, statements: &[ast::Stmt]) -> SymbolTableResult {
        for statement in statements {
            self.scan_statement(statement)?;
        }
        Ok(())
    }

    fn scan_parameters(&mut self, parameters: &[ast::ParameterWithDefault]) -> SymbolTableResult {
        for parameter in parameters {
            self.scan_parameter(&parameter.parameter)?;
        }
        Ok(())
    }

    fn scan_parameter(&mut self, parameter: &ast::Parameter) -> SymbolTableResult {
        // CPython reports the whole arg node, including any annotation.
        // Ruff parameter ranges also include * or **, so start at the name.
        let range = TextRange::new(parameter.name.start(), parameter.end());
        self.register_name(
            parameter.name.id(),
            SymbolUsage::Parameter,
            self.span_with_range(parameter, range),
        )
    }

    /// Scan an annotation from an AnnAssign statement (can be conditional)
    fn scan_ann_assign_annotation(&mut self, annotation: &ast::Expr) -> SymbolTableResult {
        self.scan_annotation_inner(annotation, true)
    }

    fn scan_function_annotations(
        &mut self,
        parameters: &ast::Parameters,
        returns: Option<&ast::Expr>,
        line_number: u32,
    ) -> SymbolTableResult {
        let current = self.tables.last().unwrap();
        let can_see_class_scope =
            current.typ == CompilerScope::Class || current.can_see_class_scope;
        self.enter_scope(
            &"__annotate__".into(),
            CompilerScope::Annotation,
            line_number,
        );
        self.tables.last_mut().unwrap().can_see_class_scope = can_see_class_scope;
        if can_see_class_scope {
            self.register_name(
                &"__classdict__".into(),
                SymbolUsage::Used,
                TextRange::default(),
            )?;
        }

        let was_in_unevaluated_annotation = self.tables.last().unwrap().in_unevaluated_annotation;
        self.tables.last_mut().unwrap().in_unevaluated_annotation = false;

        let result = (|| {
            for annotation in parameters
                .posonlyargs
                .iter()
                .chain(parameters.args.iter())
                .filter_map(|arg| arg.parameter.annotation.as_ref())
            {
                self.tables.last_mut().unwrap().annotations_used = true;
                self.scan_expression(annotation, ExpressionContext::Load)?;
            }
            if let Some(annotation) = parameters
                .vararg
                .as_ref()
                .and_then(|arg| arg.annotation.as_ref())
            {
                self.tables.last_mut().unwrap().annotations_used = true;
                self.scan_expression(annotation, ExpressionContext::Load)?;
            }
            if let Some(annotation) = parameters
                .kwarg
                .as_ref()
                .and_then(|arg| arg.annotation.as_ref())
            {
                self.tables.last_mut().unwrap().annotations_used = true;
                self.scan_expression(annotation, ExpressionContext::Load)?;
            }
            for annotation in parameters
                .kwonlyargs
                .iter()
                .filter_map(|arg| arg.parameter.annotation.as_ref())
            {
                self.tables.last_mut().unwrap().annotations_used = true;
                self.scan_expression(annotation, ExpressionContext::Load)?;
            }
            if let Some(annotation) = returns {
                self.tables.last_mut().unwrap().annotations_used = true;
                self.scan_expression(annotation, ExpressionContext::Load)?;
            }
            Ok(())
        })();

        self.tables.last_mut().unwrap().in_unevaluated_annotation = was_in_unevaluated_annotation;
        if self.future_annotations {
            let mut annotation_block = self.discard_scope();
            Self::resolve_future_annotation_names_as_globals(&mut annotation_block);
            self.tables
                .last_mut()
                .unwrap()
                .hidden_annotation_blocks
                .push(annotation_block);
        } else {
            self.leave_scope();
        }
        result
    }

    fn scan_annotation_inner(
        &mut self,
        annotation: &ast::Expr,
        is_ann_assign: bool,
    ) -> SymbolTableResult {
        let current_scope = self.tables.last().map(|t| t.typ);
        let is_unevaluated = is_ann_assign
            && current_scope.is_some_and(|scope| {
                matches!(
                    scope,
                    CompilerScope::Function | CompilerScope::AsyncFunction | CompilerScope::Lambda
                )
            });
        let needs_conditional_annotations = is_ann_assign
            && (matches!(current_scope, Some(CompilerScope::Module))
                || (matches!(current_scope, Some(CompilerScope::Class))
                    && self.current_scan_region().contains(ScanRegion::CONDITIONAL)));
        let should_register_conditional_annotations = needs_conditional_annotations
            && !self.tables.last().unwrap().has_conditional_annotations;

        // PEP 649: Only AnnAssign annotations can be conditional.
        // Function parameter/return annotations are never conditional.
        if needs_conditional_annotations {
            self.tables.last_mut().unwrap().has_conditional_annotations = true;
        }

        if should_register_conditional_annotations {
            self.register_name(
                &"__conditional_annotations__".into(),
                SymbolUsage::Used,
                annotation.range(),
            )?;
        }

        // Create annotation scope for deferred evaluation
        let line_number = self.line_index_start(annotation.range());
        self.enter_annotation_scope(line_number);

        // PEP 649: scan expression for symbol references
        // Class annotations are evaluated in class locals (not module globals)
        let was_in_unevaluated_annotation = self.tables.last().unwrap().in_unevaluated_annotation;
        self.tables.last_mut().unwrap().in_unevaluated_annotation = is_unevaluated;
        let result = self.scan_expression(annotation, ExpressionContext::Load);
        self.tables.last_mut().unwrap().in_unevaluated_annotation = was_in_unevaluated_annotation;

        self.leave_annotation_scope();

        result
    }

    // = check_import_from. Only the leading directives determine the boundary;
    // this pass compares the actual ASDL source coordinates after visiting aliases.
    fn check_future_import_location(&self, statement: &ast::Stmt) -> SymbolTableResult {
        let Some(import) = future_import(statement) else {
            return Ok(());
        };
        let actual = signed_location(
            &self.source_file,
            CompilerSourceSpan {
                range: import.range,
                location: self
                    .ast_locations
                    .and_then(|locations| node_location(locations, import)),
            },
        );
        let future = self.future_location;
        if actual.line > future.line
            || (actual.line == future.end_line && actual.col > future.end_col)
        {
            let location = |line: i32, column: i32| {
                let line = OneIndexed::new(usize::try_from(line).ok()?)?;
                let character_offset = usize::try_from(column)
                    .ok()
                    .and_then(|column| OneIndexed::new(column + 1))
                    .unwrap_or(OneIndexed::MIN);
                Some(SourceLocation {
                    line,
                    character_offset,
                })
            };
            return Err(SymbolTableError {
                error: "from __future__ imports must occur at the beginning of the file".to_owned(),
                location: location(actual.line, actual.col),
                end_location: location(actual.end_line, actual.end_col),
                ast_location: self
                    .ast_locations
                    .and_then(|locations| node_location(locations, import)),
            });
        }
        Ok(())
    }

    fn validate_lazy_import(&self, statement: &ast::Stmt) -> SymbolTableResult {
        let (kind, star) = match statement {
            ast::Stmt::Import(node) if node.is_lazy => ("import", false),
            ast::Stmt::ImportFrom(node) if node.is_lazy => (
                "from ... import",
                node.names
                    .first()
                    .is_some_and(|name| name.name.as_str() == "*"),
            ),
            _ => return Ok(()),
        };
        let scope = self.tables.last().unwrap();
        let reason = if self.current_scan_region().contains(ScanRegion::TRY) {
            Some(format!("lazy {kind} not allowed inside try/except blocks"))
        } else {
            match scope.typ {
                CompilerScope::Function | CompilerScope::AsyncFunction => {
                    Some(format!("lazy {kind} not allowed inside functions"))
                }
                CompilerScope::Class => Some(format!("lazy {kind} not allowed inside classes")),
                _ if star => Some("lazy from ... import * is not allowed".to_owned()),
                _ => None,
            }
        };
        if let Some(reason) = reason {
            Err(self.error_ranged(reason, self.span(statement)))
        } else {
            Ok(())
        }
    }

    fn current_scan_region(&self) -> ScanRegion {
        let owner = self.tables.last().unwrap().block_index;
        match self.active_scan_region {
            Some(region) if region.owner == owner => region.flags,
            _ => ScanRegion::empty(),
        }
    }

    /// CPython's conditional and try bits are local to an entry. Statement
    /// visits nest in stack order, so only the latest region can belong to
    /// the current entry; a newly entered scope sees no inherited flags.
    fn with_scan_region(
        &mut self,
        flags: ScanRegion,
        visit: impl FnOnce(&mut Self) -> SymbolTableResult,
    ) -> SymbolTableResult {
        let owner = self.tables.last().unwrap().block_index;
        let flags = flags | self.current_scan_region();
        let previous = self
            .active_scan_region
            .replace(ActiveScanRegion { owner, flags });
        let result = visit(self);
        self.active_scan_region = previous;
        result
    }

    fn scan_statement(&mut self, statement: &ast::Stmt) -> SymbolTableResult {
        if self.recursion_depth >= self.recursion_limit {
            return Err(SymbolTableError {
                error: RECURSION_ERROR.to_owned(),
                location: None,
                end_location: None,
                ast_location: None,
            });
        }
        self.recursion_depth += 1;
        let result = (|| {
            use ast::*;
            self.validate_lazy_import(statement)?;
            match &statement {
                Stmt::Global(StmtGlobal { names, .. }) => {
                    for name in names {
                        self.register_name(name.id(), SymbolUsage::Global, self.span(statement))?;
                    }
                }
                Stmt::Nonlocal(StmtNonlocal { names, .. }) => {
                    self.has_module_nonlocal |= self.tables.len() == 1;
                    for name in names {
                        self.register_name(name.id(), SymbolUsage::Nonlocal, self.span(statement))?;
                    }
                }
                Stmt::FunctionDef(StmtFunctionDef {
                    name,
                    body,
                    parameters,
                    decorator_list,
                    type_params,
                    returns,
                    range,
                    is_async,
                    ..
                }) => {
                    let def_range = crate::decorated_definition_range(
                        &self.source_file,
                        *range,
                        decorator_list,
                        if *is_async { "async def " } else { "def " },
                    );

                    self.register_name(
                        name.id(),
                        SymbolUsage::Assigned,
                        self.span_with_range(statement, def_range),
                    )?;
                    self.scan_parameter_defaults(parameters)?;
                    self.scan_decorators(decorator_list, ExpressionContext::Load)?;

                    // For generic functions, enter type_param block FIRST so that
                    // annotation scopes are nested inside and can see type parameters.
                    if let Some(type_params) = type_params {
                        self.enter_type_param_block(
                            name.id(),
                            def_range,
                            false,
                            // A generic function's type params scope always
                            // takes `.defaults`, even with no default anywhere
                            // in the signature.
                            true,
                            Self::has_kwonlydefaults(parameters),
                        )?;
                        self.scan_type_params(type_params)?;
                    }
                    self.enter_scope_with_parameters(
                        name.id(),
                        parameters,
                        self.line_index_start(def_range),
                        returns.as_deref(),
                        if *is_async {
                            CompilerScope::AsyncFunction
                        } else {
                            CompilerScope::Function
                        },
                        true, // skip_defaults: already scanned above
                        false,
                    )?;
                    if *is_async {
                        self.tables.last_mut().unwrap().is_coroutine = true;
                    }
                    self.scan_statements(body)?;
                    self.leave_scope();
                    if type_params.is_some() {
                        self.leave_scope();
                    }
                }
                Stmt::ClassDef(StmtClassDef {
                    name,
                    body,
                    arguments,
                    decorator_list,
                    type_params,
                    range,
                    ..
                }) => {
                    let prev_class = self.class_name.clone();
                    let def_range = crate::decorated_definition_range(
                        &self.source_file,
                        *range,
                        decorator_list,
                        "class ",
                    );

                    self.register_name(
                        name.id(),
                        SymbolUsage::Assigned,
                        self.span_with_range(statement, def_range),
                    )?;
                    self.scan_decorators(decorator_list, ExpressionContext::Load)?;

                    if let Some(type_params) = type_params {
                        self.enter_type_param_block(
                            name.id(),
                            def_range,
                            true, // for_class: enable selective mangling
                            false,
                            false,
                        )?;
                        // Set class_name for mangling in type param scope
                        self.class_name = Some(name.id().clone());
                        // Populate the selective set before visiting bounds or
                        // defaults, including references to later parameters.
                        let mangled_names = self
                            .tables
                            .last_mut()
                            .unwrap()
                            .mangled_names
                            .as_mut()
                            .unwrap();
                        mangled_names.extend(
                            type_params
                                .type_params
                                .iter()
                                .map(|param| param.name().id().clone()),
                        );
                        self.scan_type_params(type_params)?;
                    }

                    if type_params.is_none() {
                        self.class_name.clone_from(&prev_class);
                    }

                    if let Some(arguments) = arguments {
                        self.scan_expressions(&arguments.args, ExpressionContext::Load)?;
                        for keyword in &arguments.keywords {
                            if let Some(arg) = &keyword.arg {
                                self.check_name(
                                    arg.id(),
                                    ExpressionContext::Store,
                                    self.span(keyword),
                                )?;
                            }
                        }
                        for keyword in &arguments.keywords {
                            self.scan_expression(&keyword.value, ExpressionContext::Load)?;
                        }
                    }

                    self.enter_scope(
                        name.id(),
                        CompilerScope::Class,
                        self.line_index_start(def_range),
                    );
                    self.class_name = Some(name.id().clone());
                    if type_params.is_some() {
                        self.register_name(
                            &"__type_params__".into(),
                            SymbolUsage::Assigned,
                            *range,
                        )?;
                        self.register_name(&".type_params".into(), SymbolUsage::Used, *range)?;
                    }
                    self.scan_statements(body)?;
                    self.leave_scope();
                    if type_params.is_some() {
                        self.leave_scope();
                    }
                    // Restore class_name after all ClassDef processing
                    self.class_name = prev_class;
                }
                Stmt::Expr(StmtExpr { value, .. }) => {
                    self.scan_expression(value, ExpressionContext::Load)?
                }
                Stmt::If(StmtIf {
                    test,
                    body,
                    elif_else_clauses,
                    ..
                }) => {
                    self.scan_expression(test, ExpressionContext::Load)?;
                    self.with_scan_region(ScanRegion::CONDITIONAL, |builder| {
                        builder.scan_statements(body)?;
                        for elif in elif_else_clauses {
                            if let Some(test) = &elif.test {
                                builder.scan_expression(test, ExpressionContext::Load)?;
                            }
                            builder.scan_statements(&elif.body)?;
                        }
                        Ok(())
                    })?;
                }
                Stmt::For(StmtFor {
                    target,
                    iter,
                    body,
                    orelse,
                    is_async,
                    ..
                }) => {
                    if *is_async && self.allows_top_level_await() {
                        self.tables.last_mut().unwrap().is_coroutine = true;
                    }
                    if *is_async && !self.tables.last().unwrap().is_coroutine {
                        return Err(self.error_ranged(
                            "'async for' outside async function".to_owned(),
                            self.span(statement),
                        ));
                    }
                    self.scan_expression(target, ExpressionContext::Store)?;
                    self.scan_expression(iter, ExpressionContext::Load)?;
                    self.with_scan_region(ScanRegion::CONDITIONAL, |builder| {
                        builder.scan_statements(body)?;
                        builder.scan_statements(orelse)
                    })?;
                }
                Stmt::While(StmtWhile {
                    test, body, orelse, ..
                }) => {
                    self.scan_expression(test, ExpressionContext::Load)?;
                    self.with_scan_region(ScanRegion::CONDITIONAL, |builder| {
                        builder.scan_statements(body)?;
                        builder.scan_statements(orelse)
                    })?;
                }
                Stmt::Break(_) | Stmt::Continue(_) | Stmt::Pass(_) => {
                    // No symbols here.
                }
                Stmt::Import(StmtImport { names, .. })
                | Stmt::ImportFrom(StmtImportFrom { names, .. }) => {
                    for alias in names {
                        // symtable_visit_alias reports LOCATION(a), including
                        // the complete "as name" suffix when present.
                        let imported_name = if let Some(asname) = &alias.asname {
                            Cow::Borrowed(asname.id())
                        } else if alias.name.as_str() == "*" {
                            if self.tables.last().unwrap().typ != CompilerScope::Module {
                                return Err(self.error_ranged(
                                    "import * only allowed at module level".to_owned(),
                                    self.span(alias),
                                ));
                            }
                            continue;
                        } else {
                            match alias.name.split_once('.') {
                                Some((head, _)) => Cow::Owned(head.into()),
                                None => Cow::Borrowed(alias.name.id()),
                            }
                        };
                        self.register_name(
                            &imported_name,
                            SymbolUsage::Imported,
                            self.span(alias),
                        )?;
                    }
                    // symtable_visit_stmt checks placement after visiting aliases.
                    self.check_future_import_location(statement)?;
                }
                Stmt::Return(StmtReturn { value, .. }) => {
                    if let Some(expression) = value {
                        self.scan_expression(expression, ExpressionContext::Load)?;
                        self.tables.last_mut().unwrap().returns_value = true;
                    }
                }
                Stmt::Assert(StmtAssert { test, msg, .. }) => {
                    self.scan_expression(test, ExpressionContext::Load)?;
                    if let Some(expression) = msg {
                        self.scan_expression(expression, ExpressionContext::Load)?;
                    }
                }
                Stmt::Delete(StmtDelete { targets, .. }) => {
                    self.scan_expressions(targets, ExpressionContext::Delete)?;
                }
                Stmt::Assign(StmtAssign { targets, value, .. }) => {
                    self.scan_expressions(targets, ExpressionContext::Store)?;
                    self.scan_expression(value, ExpressionContext::Load)?;
                }
                Stmt::AugAssign(StmtAugAssign { target, value, .. }) => {
                    self.scan_expression(target, ExpressionContext::Store)?;
                    self.scan_expression(value, ExpressionContext::Load)?;
                }
                Stmt::AnnAssign(StmtAnnAssign {
                    target,
                    annotation,
                    value,
                    simple,
                    ..
                }) => {
                    self.tables.last_mut().unwrap().annotations_used = true;
                    // https://github.com/python/cpython/blob/main/Python/symtable.c#L1233
                    match &**target {
                        Expr::Name(ast::ExprName { id, .. }) => {
                            if *simple {
                                let existing_flags = self.tables.last().and_then(|table| {
                                    let name = maybe_mangle_name(
                                        self.class_name.as_ref(),
                                        table.mangled_names.as_ref(),
                                        id,
                                    );
                                    table.symbols.get(name.as_ref()).map(|symbol| symbol.flags)
                                });
                                if self
                                    .tables
                                    .last()
                                    .is_some_and(|table| table.typ != CompilerScope::Module)
                                    && let Some(flags) = existing_flags
                                    && flags.intersects(
                                        SymbolFlags::DEF_GLOBAL | SymbolFlags::DEF_NONLOCAL,
                                    )
                                {
                                    let usage = if flags.contains(SymbolFlags::DEF_GLOBAL) {
                                        "global"
                                    } else {
                                        "nonlocal"
                                    };
                                    return Err(self.error_ranged(
                                        format!("annotated name '{id}' can't be {usage}"),
                                        self.span(statement),
                                    ));
                                }

                                self.register_name(
                                    id,
                                    SymbolUsage::AnnotationAssigned,
                                    self.span(target.as_ref()),
                                )?;
                            } else if value.is_some() {
                                self.register_name(
                                    id,
                                    SymbolUsage::Assigned,
                                    self.span(target.as_ref()),
                                )?;
                            }
                        }
                        _ => {
                            self.scan_expression(target, ExpressionContext::Store)?;
                        }
                    }
                    self.scan_ann_assign_annotation(annotation)?;
                    if let Some(value) = value {
                        self.scan_expression(value, ExpressionContext::Load)?;
                    }
                }
                Stmt::With(StmtWith {
                    items,
                    body,
                    is_async,
                    ..
                }) => {
                    if *is_async && self.allows_top_level_await() {
                        self.tables.last_mut().unwrap().is_coroutine = true;
                    }
                    if *is_async && !self.tables.last().unwrap().is_coroutine {
                        return Err(self.error_ranged(
                            "'async with' outside async function".to_owned(),
                            self.span(statement),
                        ));
                    }
                    self.with_scan_region(ScanRegion::CONDITIONAL, |builder| {
                        for item in items {
                            builder.scan_expression(&item.context_expr, ExpressionContext::Load)?;
                            if let Some(expression) = &item.optional_vars {
                                builder.scan_expression(expression, ExpressionContext::Store)?;
                            }
                        }
                        builder.scan_statements(body)
                    })?;
                }
                Stmt::Try(StmtTry {
                    body,
                    handlers,
                    orelse,
                    finalbody,
                    ..
                }) => {
                    self.with_scan_region(ScanRegion::CONDITIONAL | ScanRegion::TRY, |builder| {
                        builder.scan_statements(body)?;
                        for handler in handlers {
                            let ExceptHandler::ExceptHandler(ast::ExceptHandlerExceptHandler {
                                type_,
                                name,
                                body,
                                ..
                            }) = &handler;
                            if let Some(expression) = type_ {
                                builder.scan_expression(expression, ExpressionContext::Load)?;
                            }
                            if let Some(name) = name {
                                builder.register_name(
                                    name.id(),
                                    SymbolUsage::Assigned,
                                    builder.span(handler),
                                )?;
                            }
                            builder.scan_statements(body)?;
                        }
                        builder.scan_statements(orelse)?;
                        let first_block = builder.next_block_index;
                        builder.scan_statements(finalbody)?;
                        if let Some(first) = finalbody.first()
                            && builder.next_block_index != first_block
                        {
                            builder
                                .tables
                                .last_mut()
                                .unwrap()
                                .finally_scope_starts
                                .get_or_insert_with(Default::default)
                                .insert(AstNodeKey::new(first), first_block);
                        }
                        Ok(())
                    })?;
                }
                Stmt::Match(StmtMatch { subject, cases, .. }) => {
                    self.scan_expression(subject, ExpressionContext::Load)?;
                    self.with_scan_region(ScanRegion::CONDITIONAL, |builder| {
                        for case in cases {
                            builder.scan_pattern(&case.pattern)?;
                            if let Some(guard) = &case.guard {
                                builder.scan_expression(guard, ExpressionContext::Load)?;
                            }
                            builder.scan_statements(&case.body)?;
                        }
                        Ok(())
                    })?;
                }
                Stmt::Raise(StmtRaise { exc, cause, .. }) => {
                    if let Some(expression) = exc {
                        self.scan_expression(expression, ExpressionContext::Load)?;
                        if let Some(expression) = cause {
                            self.scan_expression(expression, ExpressionContext::Load)?;
                        }
                    }
                }
                Stmt::TypeAlias(StmtTypeAlias {
                    name,
                    value,
                    type_params,
                    range,
                    ..
                }) => {
                    let Some(name_expr) = name.as_name_expr() else {
                        return Err(self.error_ranged(
                            "type alias expects name".to_owned(),
                            self.span(name.as_ref()),
                        ));
                    };
                    let alias_name = name_expr.id();
                    self.scan_expression(name, ExpressionContext::Store)?;
                    // Check before entering any sub-scopes
                    let in_class = self
                        .tables
                        .last()
                        .is_some_and(|t| t.typ == CompilerScope::Class);
                    let is_generic = type_params.is_some();
                    if let Some(type_params) = type_params {
                        self.enter_type_param_block(alias_name, *range, false, false, false)?;
                        self.scan_type_params(type_params)?;
                    }
                    // Value scope for lazy evaluation
                    self.enter_scope(
                        alias_name,
                        CompilerScope::TypeAlias,
                        self.line_index_start(*range),
                    );
                    if in_class {
                        if let Some(table) = self.tables.last_mut() {
                            table.can_see_class_scope = true;
                        }
                        self.register_name(
                            &"__classdict__".into(),
                            SymbolUsage::Used,
                            value.range(),
                        )?;
                    }
                    self.scan_expression(value, ExpressionContext::Load)?;
                    self.leave_scope();
                    if is_generic {
                        self.leave_scope();
                    }
                }
                Stmt::IpyEscapeCommand(stmt) => {
                    return Err(self.error_ranged("invalid syntax".to_owned(), self.span(stmt)));
                }
            }
            Ok(())
        })();
        self.recursion_depth -= 1;
        result
    }

    fn scan_decorators(
        &mut self,
        decorators: &[ast::Decorator],
        context: ExpressionContext,
    ) -> SymbolTableResult {
        for decorator in decorators {
            self.scan_expression(&decorator.expression, context)?;
        }
        Ok(())
    }

    fn scan_expressions(
        &mut self,
        expressions: &[ast::Expr],
        context: ExpressionContext,
    ) -> SymbolTableResult {
        for expression in expressions {
            self.scan_expression(expression, context)?;
        }
        Ok(())
    }

    /// Scan the interpolations of a format spec, and the format specs those
    /// carry in turn: `f"{x:{y:{z}}}"` only reaches `z` through two of them.
    fn scan_format_spec(
        &mut self,
        format_spec: &ast::InterpolatedStringFormatSpec,
    ) -> SymbolTableResult {
        for element in format_spec.elements.interpolations() {
            self.scan_expression(&element.expression, ExpressionContext::Load)?;
            if let Some(nested) = &element.format_spec {
                self.scan_format_spec(nested)?;
            }
        }
        Ok(())
    }

    fn scan_expression(
        &mut self,
        expression: &ast::Expr,
        context: ExpressionContext,
    ) -> SymbolTableResult {
        if self.recursion_depth >= self.recursion_limit {
            return Err(SymbolTableError {
                error: RECURSION_ERROR.to_owned(),
                location: None,
                end_location: None,
                ast_location: None,
            });
        }
        self.recursion_depth += 1;
        let result = (|| {
            use ast::*;

            if expression.is_constant_expr() {
                return Ok(());
            }

            // Check for expressions not allowed in certain contexts
            // (type parameters, annotations, type aliases, TypeVar bounds/defaults)
            if let Some(keyword) = match expression {
                Expr::Yield(_) | Expr::YieldFrom(_) => Some("yield"),
                Expr::Await(_) => Some("await"),
                Expr::Named(_) => Some("named"),
                _ => None,
            } {
                // Determine the context name for the error message from the
                // current symbol table entry, matching ste_type checks.
                let current_is_comprehension = self
                    .tables
                    .last()
                    .is_some_and(|table| table.typ == CompilerScope::Comprehension);
                let context_name = if keyword == "named" && current_is_comprehension {
                    None
                } else if let Some(table) = self.tables.last() {
                    match table.typ {
                        CompilerScope::Annotation => Some("an annotation"),
                        CompilerScope::TypeVariable => table.scope_info,
                        CompilerScope::TypeAlias => Some("a type alias"),
                        CompilerScope::TypeParams => Some("the definition of a generic"),
                        _ => None,
                    }
                } else {
                    None
                };

                if let Some(context_name) = context_name {
                    return Err(self.error_ranged(
                        format!("{keyword} expression cannot be used within {context_name}"),
                        self.span(expression),
                    ));
                }
            }

            match expression {
                Expr::BinOp(ExprBinOp { left, right, .. }) => {
                    self.scan_expression(left, context)?;
                    self.scan_expression(right, context)?;
                }
                Expr::BoolOp(ExprBoolOp { values, .. }) => {
                    self.scan_expressions(values, context)?;
                }
                Expr::Compare(compare) => {
                    self.scan_expression(compare.first_operand(), context)?;
                    self.scan_expressions(compare.comparators(), context)?;
                }
                Expr::Subscript(ExprSubscript { value, slice, .. }) => {
                    self.scan_expression(value, ExpressionContext::Load)?;
                    self.scan_expression(slice, ExpressionContext::Load)?;
                }
                Expr::Attribute(ExprAttribute { value, attr, .. }) => {
                    self.check_name(attr.id(), context, self.span(expression))?;
                    self.scan_expression(value, ExpressionContext::Load)?;
                }
                Expr::Dict(ExprDict { items, .. }) => {
                    for item in items {
                        if let Some(key) = &item.key {
                            self.scan_expression(key, context)?;
                        }
                    }
                    for item in items {
                        self.scan_expression(&item.value, context)?;
                    }
                }
                Expr::Await(ExprAwait { value, .. }) => {
                    let current_scope = self.tables.last().unwrap().typ;
                    if !self.allows_top_level_await()
                        && !Self::is_function_like_scope(current_scope)
                    {
                        return Err(self.error_ranged(
                            "'await' outside function".to_owned(),
                            self.span(expression),
                        ));
                    }
                    if current_scope != CompilerScope::AsyncFunction
                        && current_scope != CompilerScope::Comprehension
                        && !self.allows_top_level_await()
                    {
                        return Err(self.error_ranged(
                            "'await' outside async function".to_owned(),
                            self.span(expression),
                        ));
                    }
                    self.scan_expression(value, context)?;
                    self.tables.last_mut().unwrap().is_coroutine = true;
                }
                Expr::Yield(ExprYield { value, .. }) => {
                    if let Some(expression) = value {
                        self.scan_expression(expression, context)?;
                    }
                    self.tables.last_mut().unwrap().is_generator = true;
                    if let Some(context_name) = self.comprehension_yield_context
                        && self
                            .tables
                            .last()
                            .is_some_and(|table| table.typ == CompilerScope::Comprehension)
                    {
                        return Err(self.error_ranged(
                            format!("'yield' inside {context_name}"),
                            self.span(expression),
                        ));
                    }
                }
                Expr::YieldFrom(ExprYieldFrom { value, .. }) => {
                    self.scan_expression(value, context)?;
                    self.tables.last_mut().unwrap().is_generator = true;
                    if let Some(context_name) = self.comprehension_yield_context
                        && self
                            .tables
                            .last()
                            .is_some_and(|table| table.typ == CompilerScope::Comprehension)
                    {
                        return Err(self.error_ranged(
                            format!("'yield' inside {context_name}"),
                            self.span(expression),
                        ));
                    }
                }
                Expr::UnaryOp(ExprUnaryOp { operand, .. }) => {
                    self.scan_expression(operand, context)?;
                }
                Expr::Starred(ExprStarred { value, .. }) => {
                    self.scan_expression(value, context)?;
                }
                Expr::Tuple(ExprTuple { elts, .. })
                | Expr::Set(ExprSet { elts, .. })
                | Expr::List(ExprList { elts, .. }) => {
                    self.scan_expressions(elts, context)?;
                }
                Expr::Slice(ExprSlice {
                    lower, upper, step, ..
                }) => {
                    if let Some(lower) = lower {
                        self.scan_expression(lower, context)?;
                    }
                    if let Some(upper) = upper {
                        self.scan_expression(upper, context)?;
                    }
                    if let Some(step) = step {
                        self.scan_expression(step, context)?;
                    }
                }
                Expr::Generator(ExprGenerator {
                    elt, generators, ..
                }) => {
                    // Generator expression - is_generator = true
                    self.scan_comprehension(
                        &"genexpr".into(),
                        elt,
                        None,
                        generators,
                        self.span(expression),
                        true,
                    )?;
                }
                Expr::ListComp(ExprListComp {
                    elt, generators, ..
                }) => {
                    // List comprehension - is_generator = false (can be inlined)
                    self.scan_comprehension(
                        &"<listcomp>".into(),
                        elt,
                        None,
                        generators,
                        self.span(expression),
                        false,
                    )?;
                }
                Expr::SetComp(ExprSetComp {
                    elt, generators, ..
                }) => {
                    // Set comprehension - is_generator = false (can be inlined)
                    self.scan_comprehension(
                        &"<setcomp>".into(),
                        elt,
                        None,
                        generators,
                        self.span(expression),
                        false,
                    )?;
                }
                Expr::DictComp(ExprDictComp {
                    key,
                    value,
                    generators,
                    ..
                }) => {
                    // Dict comprehension - is_generator = false (can be inlined)
                    let (element, value) = match key.as_deref() {
                        Some(key) => (key, Some(value.as_ref())),
                        None => (value.as_ref(), None),
                    };
                    self.scan_comprehension(
                        &"<dictcomp>".into(),
                        element,
                        value,
                        generators,
                        self.span(expression),
                        false,
                    )?;
                }
                Expr::Call(ExprCall {
                    func, arguments, ..
                }) => {
                    self.scan_expression(func, ExpressionContext::Load)?;

                    self.scan_expressions(&arguments.args, ExpressionContext::Load)?;
                    for keyword in &arguments.keywords {
                        if let Some(arg) = &keyword.arg {
                            self.check_name(
                                arg.id(),
                                ExpressionContext::Store,
                                self.span(keyword),
                            )?;
                        }
                    }
                    for keyword in &arguments.keywords {
                        self.scan_expression(&keyword.value, ExpressionContext::Load)?;
                    }
                }
                Expr::Name(ExprName { id, range, .. }) => {
                    self.check_name(id, context, self.span(expression))?;

                    if !self
                        .tables
                        .last()
                        .is_some_and(|table| table.in_unevaluated_annotation)
                    {
                        // Determine the contextual usage of this symbol:
                        match context {
                            ExpressionContext::Delete => {
                                self.register_name(
                                    id,
                                    SymbolUsage::Assigned,
                                    self.span(expression),
                                )?;
                            }
                            ExpressionContext::Load => {
                                self.register_name(id, SymbolUsage::Used, self.span(expression))?;
                            }
                            ExpressionContext::Store => {
                                self.register_name(
                                    id,
                                    SymbolUsage::Assigned,
                                    self.span(expression),
                                )?;
                            }
                            ExpressionContext::Iter => {
                                self.register_name(id, SymbolUsage::Iter, self.span(expression))?;
                            }
                        }
                        // Interesting stuff about the __class__ variable:
                        // https://docs.python.org/3/reference/datamodel.html?highlight=__class__#creating-the-class-object
                        if context == ExpressionContext::Load
                            && Self::is_function_like_scope(self.tables.last().unwrap().typ)
                            && id == "super"
                        {
                            self.register_name(&"__class__".into(), SymbolUsage::Used, *range)?;
                        }
                    }
                }
                Expr::Lambda(ExprLambda {
                    body, parameters, ..
                }) => {
                    if let Some(parameters) = parameters {
                        self.enter_scope_with_parameters(
                            &"lambda".into(),
                            parameters,
                            self.line_index_start(expression.range()),
                            None, // lambdas have no return annotation
                            CompilerScope::Lambda,
                            false,
                            false,
                        )?;
                    } else {
                        self.enter_scope(
                            &"lambda".into(),
                            CompilerScope::Lambda,
                            self.line_index_start(expression.range()),
                        );
                    }
                    self.scan_expression(body, ExpressionContext::Load)?;
                    self.leave_scope();
                }
                Expr::FString(fstring) => {
                    if let Some(joined_str) = &fstring.runtime_joined_str {
                        for expr in joined_str {
                            self.scan_expression(expr, ExpressionContext::Load)?;
                        }
                        return Ok(());
                    }
                    for expr in fstring
                        .value
                        .elements()
                        .filter_map(|x| x.as_interpolation())
                    {
                        self.scan_expression(&expr.expression, ExpressionContext::Load)?;
                        if let Some(format_spec) = &expr.runtime_formatted_value_format_spec {
                            self.scan_expression(format_spec, ExpressionContext::Load)?;
                        } else if let Some(format_spec) = &expr.format_spec {
                            self.scan_format_spec(format_spec)?;
                        }
                    }
                }
                Expr::TString(tstring) => {
                    if let Some(template_str) = &tstring.runtime_template_str {
                        for expr in template_str {
                            self.scan_expression(expr, ExpressionContext::Load)?;
                        }
                        return Ok(());
                    }
                    // Scan t-string interpolation expressions (similar to f-strings)
                    for expr in tstring
                        .value
                        .elements()
                        .filter_map(|x| x.as_interpolation())
                    {
                        self.scan_expression(&expr.expression, ExpressionContext::Load)?;
                        if expr.runtime_str.is_some() {
                            if let Some(format_spec) = &expr.runtime_interpolation_format_spec {
                                self.scan_expression(format_spec, ExpressionContext::Load)?;
                            }
                        } else if let Some(format_spec) = &expr.format_spec {
                            self.scan_format_spec(format_spec)?;
                        }
                    }
                }
                // Constants
                Expr::StringLiteral(_)
                | Expr::BytesLiteral(_)
                | Expr::NumberLiteral(_)
                | Expr::Constant(_)
                | Expr::BooleanLiteral(_)
                | Expr::NoneLiteral(_)
                | Expr::EllipsisLiteral(_) => {}
                Expr::IpyEscapeCommand(expr) => {
                    return Err(self.error_ranged("invalid syntax".to_owned(), self.span(expr)));
                }
                Expr::If(ExprIf {
                    test, body, orelse, ..
                }) => {
                    self.scan_expression(test, ExpressionContext::Load)?;
                    self.scan_expression(body, ExpressionContext::Load)?;
                    self.scan_expression(orelse, ExpressionContext::Load)?;
                }

                Expr::Named(ExprNamed { target, value, .. }) => {
                    // named expressions are not allowed in the definition of
                    // comprehension iterator definitions (including nested comprehensions)
                    if self.in_iter_def_exp {
                        return Err(self.error_ranged(
                            "assignment expression cannot be used in a comprehension iterable expression"
                                .to_string(),
                            self.span(expression),
                        ));
                    }

                    if self.tables.last().unwrap().typ == CompilerScope::Comprehension
                        && let Expr::Name(ExprName { id, .. }) = &**target
                    {
                        self.extend_namedexpr_scope(id, self.span(target.as_ref()))?;
                    }

                    // CPython resolves the comprehension binding first,
                    // then visits the value before validating the store.
                    self.scan_expression(value, ExpressionContext::Load)?;
                    self.scan_expression(target, ExpressionContext::Store)?;
                }
            }
            Ok(())
        })();
        self.recursion_depth -= 1;
        result
    }

    fn scan_comprehension_iter(&mut self, iter: &ast::Expr) -> SymbolTableResult {
        // Like ste_comp_iter_expr, this restriction is inherited by nested
        // scopes without changing the normal Load context of the expression.
        let previous = core::mem::replace(&mut self.in_iter_def_exp, true);
        let result = self.scan_expression(iter, ExpressionContext::Load);
        self.in_iter_def_exp = previous;
        result
    }

    fn scan_comprehension(
        &mut self,
        scope_name: &Name,
        elt1: &ast::Expr,
        elt2: Option<&ast::Expr>,
        generators: &[ast::Comprehension],
        span: CompilerSourceSpan,
        is_generator: bool,
    ) -> SymbolTableResult {
        let range = span.range;
        assert!(!generators.is_empty());
        let outermost = &generators[0];

        // CPython evaluates the outermost iterator in the enclosing scope
        // before entering the comprehension scope.
        self.scan_comprehension_iter(&outermost.iter)?;

        // Comprehensions are compiled as functions, so create a scope for them:
        self.enter_scope(
            scope_name,
            CompilerScope::Comprehension,
            self.line_index_start(range),
        );
        if outermost.is_async {
            self.tables.last_mut().unwrap().is_coroutine = true;
        }

        // PEP 709: Mark non-generator comprehensions for inlining.
        // symtable marks all non-generator comprehensions for
        // inlining, except scopes nested under a parent that can see class
        // scope (for example annotation scopes inside classes).
        if !is_generator {
            let parent = self.tables.iter().rev().nth(1);
            let parent_can_see_class = parent.is_some_and(|t| t.can_see_class_scope);
            if !parent_can_see_class {
                self.tables.last_mut().unwrap().comp_inlined = true;
            }
        }

        // Register the passed argument to the generator function as the name ".0"
        self.register_name(&".0".into(), SymbolUsage::Parameter, range)?;

        let saved_comprehension_yield_context = self.comprehension_yield_context;
        self.comprehension_yield_context = Some(match scope_name.as_ref() {
            "<listcomp>" => "list comprehension",
            "<setcomp>" => "set comprehension",
            "<dictcomp>" => "dict comprehension",
            "genexpr" => "generator expression",
            _ => "comprehension",
        });

        self.scan_expression(&outermost.target, ExpressionContext::Iter)?;
        for if_expr in &outermost.ifs {
            self.scan_expression(if_expr, ExpressionContext::Load)?;
        }

        for generator in &generators[1..] {
            self.scan_expression(&generator.target, ExpressionContext::Iter)?;
            self.scan_comprehension_iter(&generator.iter)?;
            for if_expr in &generator.ifs {
                self.scan_expression(if_expr, ExpressionContext::Load)?;
            }
            if generator.is_async {
                self.tables.last_mut().unwrap().is_coroutine = true;
            }
        }

        if let Some(elt2) = elt2 {
            self.scan_expression(elt2, ExpressionContext::Load)?;
        }
        self.scan_expression(elt1, ExpressionContext::Load)?;
        self.tables.last_mut().unwrap().is_generator = is_generator;
        self.comprehension_yield_context = saved_comprehension_yield_context;

        // symtable_handle_comprehension(): non-generator async
        // comprehensions propagate ste_coroutine to the enclosing scope after
        // the comprehension block is exited.
        let propagate_coroutine = self.tables.last().unwrap().is_coroutine && !is_generator;
        self.leave_scope();
        if propagate_coroutine
            && self
                .tables
                .last()
                .is_none_or(|table| table.typ != CompilerScope::Comprehension)
            && !self.is_in_async_context()
            && !self.allows_top_level_await()
        {
            return Err(self.error_ranged(
                "asynchronous comprehension outside of an asynchronous function".to_owned(),
                span,
            ));
        }
        if propagate_coroutine {
            self.tables.last_mut().unwrap().is_coroutine = true;
        }

        Ok(())
    }

    /// Scan type parameter bound or default in a separate scope
    // = symtable_visit_type_param_bound_or_default
    fn scan_type_param_bound_or_default(
        &mut self,
        expr: &ast::Expr,
        scope_name: &Name,
        scope_info: &'static str,
    ) -> SymbolTableResult {
        // Bounds/defaults are compiled as annotation scopes.
        let in_class = self.tables.last().is_some_and(|t| t.can_see_class_scope);
        let line_number = self.line_index_start(expr.range());
        self.enter_scope(scope_name, CompilerScope::TypeVariable, line_number);
        if in_class {
            if let Some(table) = self.tables.last_mut() {
                table.can_see_class_scope = true;
            }
            self.register_name(&"__classdict__".into(), SymbolUsage::Used, expr.range())?;
        }

        self.tables.last_mut().unwrap().scope_info = Some(scope_info);

        // Scan the expression in this new scope
        let result = self.scan_expression(expr, ExpressionContext::Load);

        self.leave_scope();

        result
    }

    fn scan_type_params(&mut self, type_params: &ast::TypeParams) -> SymbolTableResult {
        // Each type parameter is visited as: register name, scan bound, scan default.
        for type_param in &type_params.type_params {
            if self.recursion_depth >= self.recursion_limit {
                return Err(SymbolTableError {
                    error: RECURSION_ERROR.to_owned(),
                    location: None,
                    end_location: None,
                    ast_location: None,
                });
            }
            self.recursion_depth += 1;
            let result = (|| {
                match type_param {
                    ast::TypeParam::TypeVar(ast::TypeParamTypeVar {
                        name,
                        bound,
                        default,
                        ..
                    }) => {
                        self.register_name(
                            name.id(),
                            SymbolUsage::TypeParam,
                            self.span(type_param),
                        )?;
                        if name.as_str() == "__classdict__" {
                            return Err(self.error_ranged(
                                format!(
                                    "reserved name '{}' cannot be used for type parameter",
                                    name.as_str()
                                ),
                                self.span(type_param),
                            ));
                        }

                        // Process bound in a separate scope
                        if let Some(binding) = bound {
                            let scope_info = if binding.is_tuple_expr() {
                                "a TypeVar constraint"
                            } else {
                                "a TypeVar bound"
                            };
                            self.scan_type_param_bound_or_default(binding, name.id(), scope_info)?;
                        }

                        // Process default in a separate scope
                        if let Some(default_value) = default {
                            self.scan_type_param_bound_or_default(
                                default_value,
                                name.id(),
                                "a TypeVar default",
                            )?;
                        }
                    }
                    ast::TypeParam::ParamSpec(ast::TypeParamParamSpec {
                        name, default, ..
                    }) => {
                        self.register_name(
                            name.id(),
                            SymbolUsage::TypeParam,
                            self.span(type_param),
                        )?;
                        if name == "__classdict__" {
                            return Err(self.error_ranged(
                                format!("reserved name '{name}' cannot be used for type parameter"),
                                self.span(type_param),
                            ));
                        }

                        // Process default in a separate scope
                        if let Some(default_value) = default {
                            self.scan_type_param_bound_or_default(
                                default_value,
                                name.id(),
                                "a ParamSpec default",
                            )?;
                        }
                    }
                    ast::TypeParam::TypeVarTuple(ast::TypeParamTypeVarTuple {
                        name,
                        default,
                        ..
                    }) => {
                        self.register_name(
                            name.id(),
                            SymbolUsage::TypeParam,
                            self.span(type_param),
                        )?;
                        if name == "__classdict__" {
                            return Err(self.error_ranged(
                                format!("reserved name '{name}' cannot be used for type parameter"),
                                self.span(type_param),
                            ));
                        }

                        // Process default in a separate scope
                        if let Some(default_value) = default {
                            self.scan_type_param_bound_or_default(
                                default_value,
                                name.id(),
                                "a TypeVarTuple default",
                            )?;
                        }
                    }
                }
                Ok(())
            })();
            self.recursion_depth -= 1;
            result?;
        }
        Ok(())
    }

    fn scan_patterns(&mut self, patterns: &[ast::Pattern]) -> SymbolTableResult {
        for pattern in patterns {
            self.scan_pattern(pattern)?;
        }
        Ok(())
    }

    fn scan_pattern(&mut self, pattern: &ast::Pattern) -> SymbolTableResult {
        if self.recursion_depth >= self.recursion_limit {
            return Err(SymbolTableError {
                error: RECURSION_ERROR.to_owned(),
                location: None,
                end_location: None,
                ast_location: None,
            });
        }
        self.recursion_depth += 1;
        let result = (|| {
            use ast::Pattern::{
                MatchAs, MatchClass, MatchMapping, MatchOr, MatchSequence, MatchSingleton,
                MatchStar, MatchValue,
            };
            match pattern {
                MatchValue(ast::PatternMatchValue { value, .. }) => {
                    self.scan_expression(value, ExpressionContext::Load)?
                }
                MatchSingleton(_) => {}
                MatchSequence(ast::PatternMatchSequence { patterns, .. }) => {
                    self.scan_patterns(patterns)?
                }
                MatchMapping(ast::PatternMatchMapping {
                    keys,
                    patterns,
                    rest,
                    ..
                }) => {
                    self.scan_expressions(keys, ExpressionContext::Load)?;
                    self.scan_patterns(patterns)?;
                    if let Some(rest) = rest {
                        if rest.as_str() == "_" {
                            return Err(self.error_ranged(
                                "invalid syntax".to_owned(),
                                self.span_with_range(pattern, rest.range),
                            ));
                        }
                        self.register_name(rest.id(), SymbolUsage::Assigned, self.span(pattern))?;
                    }
                }
                MatchClass(ast::PatternMatchClass { cls, arguments, .. }) => {
                    self.scan_expression(cls, ExpressionContext::Load)?;
                    self.scan_patterns(&arguments.patterns)?;
                    for kw in &arguments.keywords {
                        self.check_name(
                            kw.attr.id(),
                            ExpressionContext::Store,
                            self.span(&kw.pattern),
                        )?;
                    }
                    for kw in &arguments.keywords {
                        self.scan_pattern(&kw.pattern)?;
                    }
                }
                MatchStar(ast::PatternMatchStar { name, .. }) => {
                    if let Some(name) = name {
                        self.register_name(name.id(), SymbolUsage::Assigned, self.span(pattern))?;
                    }
                }
                MatchAs(ast::PatternMatchAs {
                    pattern: as_pattern,
                    name,
                    ..
                }) => {
                    if let Some(as_pattern) = as_pattern {
                        self.scan_pattern(as_pattern)?;
                    }
                    if let Some(name) = name {
                        self.register_name(name.id(), SymbolUsage::Assigned, self.span(pattern))?;
                    }
                }
                MatchOr(ast::PatternMatchOr { patterns, .. }) => self.scan_patterns(patterns)?,
            }
            Ok(())
        })();
        self.recursion_depth -= 1;
        result
    }

    /// Scan default parameter values (evaluated in the enclosing scope)
    fn scan_parameter_defaults(&mut self, parameters: &ast::Parameters) -> SymbolTableResult {
        for default in parameters
            .posonlyargs
            .iter()
            .chain(parameters.args.iter())
            .chain(parameters.kwonlyargs.iter())
            .filter_map(|arg| arg.default.as_ref())
        {
            self.scan_expression(default, ExpressionContext::Load)?;
        }
        Ok(())
    }

    fn has_kwonlydefaults(parameters: &ast::Parameters) -> bool {
        parameters
            .kwonlyargs
            .iter()
            .any(|arg| arg.default.is_some())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "keeps parameter/default scanning options explicit at call sites"
    )]
    fn enter_scope_with_parameters(
        &mut self,
        name: &Name,
        parameters: &ast::Parameters,
        line_number: u32,
        returns: Option<&ast::Expr>,
        scope_type: CompilerScope,
        skip_defaults: bool,
        skip_annotations: bool,
    ) -> SymbolTableResult {
        // Evaluate eventual default parameters (unless already scanned before type_param_block):
        if !skip_defaults {
            self.scan_parameter_defaults(parameters)?;
        }

        let is_function_scope = matches!(
            scope_type,
            CompilerScope::Function | CompilerScope::AsyncFunction
        );
        if is_function_scope && !skip_annotations {
            self.scan_function_annotations(parameters, returns, line_number)?;
        }

        self.enter_scope(name, scope_type, line_number);

        // Fill scope with parameter names:
        self.scan_parameters(&parameters.posonlyargs)?;
        self.scan_parameters(&parameters.args)?;
        self.scan_parameters(&parameters.kwonlyargs)?;
        if let Some(name) = &parameters.vararg {
            self.scan_parameter(name)?;
        }
        if let Some(name) = &parameters.kwarg {
            self.scan_parameter(name)?;
        }
        Ok(())
    }

    fn span(&self, node: &(impl Ranged + ast::HasNodeIndex)) -> CompilerSourceSpan {
        CompilerSourceSpan {
            range: node.range(),
            location: self
                .ast_locations
                .and_then(|locations| node_location(locations, node)),
        }
    }

    fn span_with_range(
        &self,
        node: &(impl Ranged + ast::HasNodeIndex),
        range: TextRange,
    ) -> CompilerSourceSpan {
        CompilerSourceSpan {
            range,
            ..self.span(node)
        }
    }

    fn error_ranged(&self, error: String, span: impl Into<CompilerSourceSpan>) -> SymbolTableError {
        let span = span.into();
        let source_code = self.source_file.to_source_code();
        SymbolTableError {
            error,
            location: Some(source_code.source_location(span.range.start(), PositionEncoding::Utf8)),
            end_location: Some(
                source_code.source_location(span.range.end(), PositionEncoding::Utf8),
            ),
            ast_location: span.location,
        }
    }

    fn check_name(
        &self,
        name: &Name,
        context: ExpressionContext,
        range: impl Into<CompilerSourceSpan>,
    ) -> SymbolTableResult {
        if name == "__debug__" {
            match context {
                ExpressionContext::Store | ExpressionContext::Iter => {
                    return Err(self.error_ranged("cannot assign to __debug__".to_owned(), range));
                }
                ExpressionContext::Delete => {
                    return Err(self.error_ranged("cannot delete __debug__".to_owned(), range));
                }
                _ => {}
            }
        }
        Ok(())
    }

    // Mirrors symtable_extend_namedexpr_scope(): assignment expressions
    // inside comprehensions bind in the nearest function/module-like scope, not
    // in the synthetic comprehension scope itself.
    fn extend_namedexpr_scope(
        &mut self,
        name: &Name,
        range: CompilerSourceSpan,
    ) -> SymbolTableResult {
        for table_idx in (0..self.tables.len()).rev() {
            let table_type = self.tables[table_idx].typ;
            let mangled = maybe_mangle_name(
                self.class_name.as_ref(),
                self.tables[table_idx].mangled_names.as_ref(),
                name,
            )
            .into_owned();

            if table_type == CompilerScope::Comprehension {
                if self.tables[table_idx]
                    .symbols
                    .get(mangled.as_str())
                    .is_some_and(|symbol| {
                        symbol
                            .flags
                            .contains(SymbolFlags::DEF_LOCAL | SymbolFlags::DEF_COMP_ITER)
                    })
                {
                    return Err(self.error_ranged(format!( "assignment expression cannot rebind comprehension iteration variable '{name}'" ), range));
                }
                continue;
            }

            match table_type {
                CompilerScope::Function | CompilerScope::AsyncFunction | CompilerScope::Lambda => {
                    let parent_is_global = self.tables[table_idx]
                        .symbols
                        .get(mangled.as_str())
                        .is_some_and(|symbol| symbol.flags.contains(SymbolFlags::DEF_GLOBAL));
                    let current = self.tables.last_mut().unwrap();
                    let current_symbol = current
                        .symbols
                        .entry(mangled.clone())
                        .or_insert_with(|| Symbol::new(mangled.clone()));
                    if parent_is_global {
                        current_symbol.flags.insert(SymbolFlags::DEF_GLOBAL);
                        current_symbol.scope = SymbolScope::GlobalExplicit;
                    } else {
                        current_symbol.flags.insert(SymbolFlags::DEF_NONLOCAL);
                        current_symbol.scope = SymbolScope::Free;
                    }

                    let symbol = self.tables[table_idx]
                        .symbols
                        .entry(mangled.clone())
                        .or_insert_with(|| Symbol::new(mangled.clone()));
                    symbol.flags.insert(SymbolFlags::DEF_LOCAL);
                    return Ok(());
                }
                CompilerScope::Module => {
                    let current = self.tables.last_mut().unwrap();
                    let current_symbol = current
                        .symbols
                        .entry(mangled.clone())
                        .or_insert_with(|| Symbol::new(mangled.clone()));
                    current_symbol.flags.insert(SymbolFlags::DEF_GLOBAL);
                    current_symbol.scope = SymbolScope::GlobalExplicit;

                    let symbol = self.tables[table_idx]
                        .symbols
                        .entry(mangled.clone())
                        .or_insert_with(|| Symbol::new(mangled.clone()));
                    symbol.flags.insert(SymbolFlags::DEF_GLOBAL);
                    symbol.scope = SymbolScope::GlobalExplicit;
                    return Ok(());
                }
                CompilerScope::Class => {
                    return Err(self.error_ranged("assignment expression within a comprehension cannot be used in a class body".to_string(), range));
                }
                CompilerScope::TypeParams => {
                    return Err(self.error_ranged("assignment expression within a comprehension cannot be used within the definition of a generic".to_string(), range));
                }
                CompilerScope::TypeAlias => {
                    return Err(self.error_ranged("assignment expression within a comprehension cannot be used in a type alias" .to_string(), range));
                }
                CompilerScope::TypeVariable => {
                    return Err(self.error_ranged("assignment expression within a comprehension cannot be used in a TypeVar bound" .to_string(), range));
                }
                CompilerScope::Annotation => {}
                CompilerScope::Comprehension => unreachable!(),
            }
        }

        unreachable!("named expression scope extension requires an enclosing scope")
    }

    fn register_name(
        &mut self,
        name: &Name,
        role: SymbolUsage,
        span: impl Into<CompilerSourceSpan>,
    ) -> SymbolTableResult {
        let span = span.into();
        let range = span.range;
        let source_code = self.source_file.to_source_code();
        let location = Some(source_code.source_location(range.start(), PositionEncoding::Utf8));
        let end_location = Some(source_code.source_location(range.end(), PositionEncoding::Utf8));

        // symtable_add_def_ctx() runs check_name() for definition
        // roles covered by DEF_PARAM | DEF_LOCAL | DEF_IMPORT before adding
        // the symbol. Several Rust callers reach register_name() directly
        // instead of going through scan_expression(Name), so keep the guard here.
        if matches!(
            role,
            SymbolUsage::Assigned
                | SymbolUsage::Imported
                | SymbolUsage::AnnotationAssigned
                | SymbolUsage::Parameter
                | SymbolUsage::Iter
                | SymbolUsage::TypeParam
        ) {
            self.check_name(name, ExpressionContext::Store, span)?;
        }

        let table = self.tables.last_mut().unwrap();
        let current_scope = table.typ;

        let original_name = name;
        let name = &maybe_mangle_name(self.class_name.as_ref(), table.mangled_names.as_ref(), name);
        // Some checks for the symbol that present on this scope level:
        let symbol = if let Some(symbol) = table.symbols.get_mut(name.as_ref()) {
            let flags = &symbol.flags;

            // Mirrors CPython's INNER_LOOP_CONFLICT check. extend_namedexpr_scope()
            // marks named-expression targets as global or nonlocal in the comprehension.
            // Example: [i for i in range(5) if (j := 0) for j in range(5)]
            // Here 'j' is used in named expr first, then as inner loop iter target
            if matches!(role, SymbolUsage::Iter)
                && flags.intersects(SymbolFlags::DEF_GLOBAL | SymbolFlags::DEF_NONLOCAL)
            {
                return Err(SymbolTableError {
                    error: format!(
                        "comprehension inner loop cannot rebind assignment expression target '{original_name}'"
                    ),
                    location,
                    end_location,
                    ast_location: span.location,
                });
            }

            // CPython's symtable_add_def_helper() checks the mangled key
            // but formats both duplicate diagnostics using the original name.
            let duplicate_parameter = match role {
                SymbolUsage::Parameter if flags.contains(SymbolFlags::DEF_PARAM) => Some(format!(
                    "duplicate parameter '{original_name}' in function definition"
                )),
                SymbolUsage::TypeParam if flags.contains(SymbolFlags::DEF_TYPE_PARAM) => {
                    Some(format!("duplicate type parameter '{original_name}'"))
                }
                _ => None,
            };
            if let Some(error) = duplicate_parameter {
                return Err(SymbolTableError {
                    error,
                    location,
                    end_location,
                    ast_location: span.location,
                });
            }
            match role {
                SymbolUsage::Global | SymbolUsage::Nonlocal => {
                    // CPython checks the accumulated flags even on a repeated
                    // directive. Lookup uses the mangled name; diagnostics use
                    // the spelling from the current directive.
                    let directive = if matches!(role, SymbolUsage::Global) {
                        "global"
                    } else {
                        "nonlocal"
                    };
                    let error = if flags.contains(SymbolFlags::DEF_PARAM) {
                        Some(format!(
                            "name '{original_name}' is parameter and {directive}"
                        ))
                    } else if flags.contains(SymbolFlags::USE) {
                        Some(format!(
                            "name '{original_name}' is used prior to {directive} declaration"
                        ))
                    } else if flags.contains(SymbolFlags::DEF_ANNOT) {
                        Some(format!(
                            "annotated name '{original_name}' can't be {directive}"
                        ))
                    } else if flags.contains(SymbolFlags::DEF_LOCAL) {
                        Some(format!(
                            "name '{original_name}' is assigned to before {directive} declaration"
                        ))
                    } else {
                        None
                    };
                    if let Some(error) = error {
                        return Err(SymbolTableError {
                            error,
                            location,
                            end_location,
                            ast_location: span.location,
                        });
                    }
                }
                SymbolUsage::AnnotationAssigned
                    if current_scope != CompilerScope::Module
                        && flags
                            .intersects(SymbolFlags::DEF_GLOBAL | SymbolFlags::DEF_NONLOCAL) =>
                {
                    let usage = if flags.contains(SymbolFlags::DEF_GLOBAL) {
                        "global"
                    } else {
                        "nonlocal"
                    };
                    return Err(SymbolTableError {
                        error: format!("annotated name '{name}' can't be {usage}"),
                        location,
                        end_location,
                        ast_location: span.location,
                    });
                }
                _ => {
                    // Ok?
                }
            }
            symbol
        } else {
            let symbol = Symbol::new(name.clone().into_owned());
            table
                .symbols
                .entry(name.clone().into_owned())
                .or_insert(symbol)
        };

        if matches!(role, SymbolUsage::Global | SymbolUsage::Nonlocal) && symbol.location.is_none()
        {
            symbol.location = location;
            symbol.end_location = end_location;
            if let Some(ast_location) = span.location {
                table
                    .directive_locations
                    .get_or_insert_with(Default::default)
                    .insert(symbol.name.clone(), ast_location);
            }
        }

        // Set proper scope and flags on symbol:
        let flags = &mut symbol.flags;
        match role {
            SymbolUsage::Nonlocal => {
                table.has_nonlocal_directives = true;
                symbol.scope = SymbolScope::Free;
                flags.insert(SymbolFlags::DEF_NONLOCAL);
            }
            SymbolUsage::Imported => {
                flags.insert(SymbolFlags::DEF_IMPORT);
            }
            SymbolUsage::Parameter => {
                flags.insert(SymbolFlags::DEF_PARAM);
                // Parameters are always added to varnames first
                let name_str = symbol.name.clone();
                if !table.varnames.contains(&name_str) {
                    table.varnames.push(name_str);
                }
            }
            SymbolUsage::AnnotationAssigned => {
                flags.insert(SymbolFlags::DEF_LOCAL | SymbolFlags::DEF_ANNOT);
            }
            SymbolUsage::Assigned => {
                flags.insert(SymbolFlags::DEF_LOCAL);
            }
            SymbolUsage::Global => {
                symbol.scope = SymbolScope::GlobalExplicit;
                flags.insert(SymbolFlags::DEF_GLOBAL);
            }
            SymbolUsage::Used => {
                flags.insert(SymbolFlags::USE);
            }
            SymbolUsage::Iter => {
                flags.insert(SymbolFlags::DEF_LOCAL | SymbolFlags::DEF_COMP_ITER);
            }
            SymbolUsage::TypeParam => {
                flags.insert(SymbolFlags::DEF_LOCAL | SymbolFlags::DEF_TYPE_PARAM);
            }
        }

        // A global declaration is recorded in the module block as well, so a name
        // declared global anywhere is global there too.
        if matches!(role, SymbolUsage::Global) {
            let module_table = self.tables.first_mut().expect("no module symbol table");
            let symbol = module_table
                .symbols
                .entry(name.clone().into_owned())
                .or_insert_with(|| Symbol::new(name.clone().into_owned()));
            symbol.flags.insert(SymbolFlags::DEF_GLOBAL);
            symbol.scope = SymbolScope::GlobalExplicit;
        }

        Ok(())
    }
}

pub(crate) fn mangle_name<'a>(class_name: Option<&Name>, name: &'a Name) -> Cow<'a, Name> {
    let Some(class_name) = class_name else {
        return Cow::Borrowed(name);
    };

    if !name.starts_with("__") || name.ends_with("__") || name.contains('.') {
        return Cow::Borrowed(name);
    }
    // Strip leading underscores from class name
    let class_name = class_name.trim_start_matches('_');
    if class_name.is_empty() {
        return Cow::Borrowed(name);
    }
    let mut ret = String::with_capacity(1 + class_name.len() + name.len());
    ret.push('_');
    ret.push_str(class_name);
    ret.push_str(name);
    Cow::Owned(ret.into())
}

/// Selective mangling for type parameter scopes around generic classes.
/// If `mangled_names` is Some, only mangle names that are in the set;
/// other names are left unmangled.
pub(crate) fn maybe_mangle_name<'a>(
    class_name: Option<&Name>,
    mangled_names: Option<&IndexSet<Name>>,
    name: &'a Name,
) -> Cow<'a, Name> {
    if let Some(set) = mangled_names
        && !set.contains(name)
    {
        return Cow::Borrowed(name);
    }
    mangle_name(class_name, name)
}

#[cfg(test)]
mod tests {
    use super::{CompilerScope, SymbolFlags, SymbolScope, SymbolTable, mangle_name};
    use rustpython_compiler_core::SourceFileBuilder;

    fn scan_source(source: &str) -> SymbolTable {
        scan_source_result(source).unwrap()
    }

    fn scan_source_result(source: &str) -> Result<SymbolTable, super::SymbolTableError> {
        let source_file = SourceFileBuilder::new("source_path", source).finish();
        let parsed = ruff_python_parser::parse(
            source_file.source_text(),
            ruff_python_parser::Mode::Module.into(),
        )
        .unwrap()
        .into_syntax();
        let module = match parsed {
            ruff_python_ast::Mod::Module(module) => module,
            _ => unreachable!(),
        };
        SymbolTable::scan_program(&module, source_file)
    }

    #[test]
    fn mangle_name_leaves_private_name_in_underscore_only_class() {
        assert_eq!(mangle_name(Some(&"_".into()), &"__a".into()), "__a".into());
        assert_eq!(mangle_name(Some(&"__".into()), &"__a".into()), "__a".into());
        assert_eq!(
            mangle_name(Some(&"___".into()), &"__a".into()),
            "__a".into()
        );
    }

    #[test]
    fn mangle_name_strips_leading_class_underscores() {
        assert_eq!(
            mangle_name(Some(&"_a".into()), &"__a".into()),
            "_a__a".into()
        );
        assert_eq!(
            mangle_name(Some(&"__a".into()), &"__a".into()),
            "_a__a".into()
        );
    }

    #[test]
    fn duplicate_parameter_check_uses_mangled_name_like_cpython() {
        let err = scan_source_result("class C:\n    def f(__x, _C__x):\n        pass\n")
            .expect_err("expected duplicate parameter after class-private mangling");

        assert_eq!(
            err.error,
            "duplicate parameter '_C__x' in function definition"
        );
    }

    #[test]
    fn type_parameter_diagnostics_preserve_source_spelling_and_range() {
        for (source, message, line, start, end) in [
            (
                "class C:\n def f[__T, __T](self): pass",
                "duplicate type parameter '__T'",
                2,
                13,
                16,
            ),
            (
                "class C:\n def f[__T, *__T](self): pass",
                "duplicate type parameter '__T'",
                2,
                13,
                17,
            ),
            (
                "class C:\n def f[__T, **__T](self): pass",
                "duplicate type parameter '__T'",
                2,
                13,
                18,
            ),
            (
                "class C:\n def f[__T, _C__T](self): pass",
                "duplicate type parameter '_C__T'",
                2,
                13,
                18,
            ),
            (
                "class C:\n class D[__T, __T]: pass",
                "duplicate type parameter '__T'",
                2,
                15,
                18,
            ),
            (
                "class C:\n type A[__T, __T: int] = tuple",
                "duplicate type parameter '__T'",
                2,
                14,
                22,
            ),
            (
                "class _C:\n type A[__T, __T] = tuple",
                "duplicate type parameter '__T'",
                2,
                14,
                17,
            ),
            (
                "def public[T, T](): pass",
                "duplicate type parameter 'T'",
                1,
                15,
                16,
            ),
            (
                "type A[__classdict__] = int",
                "reserved name '__classdict__' cannot be used for type parameter",
                1,
                8,
                21,
            ),
            (
                "type A[*__classdict__] = int",
                "reserved name '__classdict__' cannot be used for type parameter",
                1,
                8,
                22,
            ),
            (
                "type A[**__classdict__] = int",
                "reserved name '__classdict__' cannot be used for type parameter",
                1,
                8,
                23,
            ),
            (
                "type A[__debug__] = int",
                "cannot assign to __debug__",
                1,
                8,
                17,
            ),
            (
                "type A[*__debug__] = int",
                "cannot assign to __debug__",
                1,
                8,
                18,
            ),
            (
                "type A[**__debug__] = int",
                "cannot assign to __debug__",
                1,
                8,
                19,
            ),
        ] {
            let error = scan_source_result(source).unwrap_err();
            assert_eq!(error.error, message, "{source}");
            let location = error.location.unwrap();
            assert_eq!(location.line.get(), line, "{source}");
            assert_eq!(location.character_offset.get(), start, "{source}");
            assert_eq!(
                error.end_location.unwrap().character_offset.get(),
                end,
                "{source}"
            );
        }
    }

    #[test]
    fn super_name_marks_class_use_in_lambda_scope_like_cpython() {
        let table = scan_source("def f():\n    return lambda: super()\n");
        let function = table
            .sub_tables
            .iter()
            .find(|table| table.name == "f")
            .expect("missing function scope");
        let lambda = function
            .sub_tables
            .iter()
            .find(|table| table.typ == CompilerScope::Lambda)
            .expect("missing lambda scope");

        assert!(
            lambda.lookup(&"__class__".into()).is_some(),
            "CPython symtable Name_kind treats super as a __class__ use in any function-like scope"
        );
    }

    #[test]
    fn comprehension_iterators_resolve_super_like_other_loads() {
        for generators in [
            "for x in super()",
            "for x in super",
            "for unused in () for x in super()",
        ] {
            let table = scan_source(&format!(
                "class C:\n def f(self):\n  return [x {generators}]"
            ));
            let class = table
                .sub_tables
                .iter()
                .find(|table| table.name == "C")
                .unwrap();
            let method = class
                .sub_tables
                .iter()
                .find(|table| table.name == "f")
                .unwrap();
            let class_ref = method.lookup(&"__class__".into()).unwrap();
            assert_eq!(class_ref.scope, super::SymbolScope::Free, "{generators}");
        }
    }

    #[test]
    fn named_expression_checks_binding_value_and_store_in_cpython_order() {
        for (source, message, line, start, end) in [
            (
                "(__debug__ := await foo())",
                "'await' outside function",
                1,
                15,
                26,
            ),
            (
                "class A:\n r = [(__debug__ := 1) for i in xs]",
                "assignment expression within a comprehension cannot be used in a class body",
                2,
                8,
                17,
            ),
            (
                "[(x := 0) for x in xs]",
                "assignment expression cannot rebind comprehension iteration variable 'x'",
                1,
                3,
                4,
            ),
            (
                "[i for i in xs if (q := 0) for q in ys]",
                "comprehension inner loop cannot rebind assignment expression target 'q'",
                1,
                32,
                33,
            ),
        ] {
            let error = scan_source_result(source).unwrap_err();
            assert_eq!(error.error, message, "{source}");
            let location = error.location.unwrap();
            assert_eq!(location.line.get(), line, "{source}");
            assert_eq!(location.character_offset.get(), start, "{source}");
            assert_eq!(
                error.end_location.unwrap().character_offset.get(),
                end,
                "{source}"
            );
        }
    }

    #[test]
    fn comprehension_iterable_restriction_is_inherited_by_nested_scopes() {
        for (source, start, end) in [
            (
                "[item for item in (lambda arg=(saved := 1): arg)()]",
                32,
                42,
            ),
            ("[item for item in (lambda: (saved := 1))()]", 29, 39),
            ("[item for item in [[(saved := 1) for x in xs]]]", 22, 32),
        ] {
            let error = scan_source_result(source).unwrap_err();
            assert_eq!(
                error.error,
                "assignment expression cannot be used in a comprehension iterable expression",
                "{source}"
            );
            assert_eq!(
                error.location.unwrap().character_offset.get(),
                start,
                "{source}"
            );
            assert_eq!(
                error.end_location.unwrap().character_offset.get(),
                end,
                "{source}"
            );
        }

        // Leaving the iterable restores the enclosing context.
        scan_source("[i for i in xs]; (saved := 1)");
    }

    #[test]
    fn comprehension_iteration_target_sets_comp_iter_flag_like_cpython() {
        let table = scan_source("result = [i for i in xs]\n");
        let comprehension = table
            .inlined_comprehension_blocks
            .iter()
            .find(|table| table.typ == CompilerScope::Comprehension)
            .expect("missing comprehension scope");
        let symbol = comprehension
            .lookup(&"i".into())
            .expect("missing comprehension iteration target");

        assert!(
            symbol.flags.contains(SymbolFlags::DEF_COMP_ITER),
            "CPython symtable_add_def_helper sets DEF_COMP_ITER on comprehension iteration targets"
        );
    }

    #[test]
    fn inlined_comprehension_local_satisfies_sibling_free_variable() {
        for (element, outer_scope) in [("x", SymbolScope::Local), ("lambda: x", SymbolScope::Cell)]
        {
            let source = format!(
                "def outer(x, xs):\n    def inner():\n        hold = lambda: x\n        return [{element} for x in xs], hold\n    return inner\n"
            );
            let top = scan_source(&source);
            let outer = top.sub_tables.iter().find(|st| st.name == "outer").unwrap();
            let inner = outer
                .sub_tables
                .iter()
                .find(|st| st.name == "inner")
                .unwrap();
            assert_eq!(outer.lookup(&"x".into()).unwrap().scope, outer_scope);
            assert_eq!(inner.lookup(&"x".into()).unwrap().scope, SymbolScope::Cell);
        }
    }

    #[test]
    fn free_class_flag_distinguishes_forwarding_from_class_symbols() {
        for (class_body, has_flag) in [
            ("", false),
            ("        x = 2\n", true),
            ("        item = x\n", true),
            ("        global x\n", true),
            ("        nonlocal x\n", true),
            ("        item = [lambda: x for _ in range(2)]\n", true),
        ] {
            let source = format!(
                "def outer():\n    x = 1\n    class C:\n{class_body}        def a(self): return x\n        def b(self): return x\n"
            );
            let top = scan_source(&source);
            let outer = top.sub_tables.iter().find(|st| st.name == "outer").unwrap();
            let class = outer.sub_tables.iter().find(|st| st.name == "C").unwrap();
            let x = class.lookup(&"x".into()).unwrap();
            assert_eq!(x.flags.contains(SymbolFlags::DEF_FREE_CLASS), has_flag);
        }
    }

    #[test]
    fn class_annotation_and_alias_see_only_earlier_inlined_comprehensions() {
        for (declaration, is_alias) in [
            ("        item: x\n", false),
            ("        type Item = x\n", true),
        ] {
            let comprehension = "        xs = [x for x in range(3)]\n";
            for (before, after, scope) in [
                (
                    comprehension,
                    declaration,
                    super::SymbolScope::GlobalImplicit,
                ),
                (declaration, comprehension, super::SymbolScope::Free),
            ] {
                let top = scan_source(&format!(
                    "x = 'module'\ndef f():\n    x = 'outer'\n    class C:\n{before}{after}"
                ));
                let f = top
                    .sub_tables
                    .iter()
                    .find(|block| block.name == "f")
                    .unwrap();
                let class = f.sub_tables.iter().find(|block| block.name == "C").unwrap();
                let child = if is_alias {
                    class
                        .sub_tables
                        .iter()
                        .find(|block| block.name == "Item")
                        .unwrap()
                } else {
                    class.annotation_block.as_deref().unwrap()
                };
                assert_eq!(child.lookup(&"x".into()).unwrap().scope, scope);
            }
        }
    }

    #[test]
    fn annotation_classdict_only_has_free_class_flag_when_needed_by_child() {
        for (expression, has_flag) in [
            ("int", false),
            ("(__classdict__, (lambda: __classdict__)())", true),
        ] {
            let source = format!("class C:\n    item: {expression}\n");
            let top = scan_source(&source);
            let class = top.sub_tables.iter().find(|st| st.name == "C").unwrap();
            let block = class.annotation_block.as_ref().unwrap();
            let classdict = block.lookup(&"__classdict__".into()).unwrap();
            assert_eq!(classdict.scope, super::SymbolScope::Free);
            assert!(classdict.flags.contains(SymbolFlags::USE));
            assert_eq!(
                classdict.flags.contains(SymbolFlags::DEF_FREE_CLASS),
                has_flag
            );
        }
    }

    #[test]
    fn inlined_comprehension_children_are_spliced_like_cpython() {
        let table = scan_source("result = [(lambda: i) for i in xs]\n");

        assert!(
            !table
                .sub_tables
                .iter()
                .any(|table| table.typ == CompilerScope::Comprehension),
            "CPython removes inlined comprehension entries from ste_children"
        );
        assert!(
            table
                .sub_tables
                .iter()
                .any(|table| table.typ == CompilerScope::Lambda),
            "CPython splices children of inlined comprehensions into the parent children list"
        );

        let comprehension = table
            .inlined_comprehension_blocks
            .iter()
            .find(|table| table.typ == CompilerScope::Comprehension)
            .expect("missing inlined comprehension block");
        assert!(
            comprehension.comp_inlined,
            "CPython keeps the comprehension entry addressable through st_blocks with ste_comp_inlined set"
        );
    }

    #[test]
    fn future_annotations_annassign_still_scans_annotation_symbols_like_cpython() {
        let table = scan_source("from __future__ import annotations\nx: T\n");
        let annotation_block = table
            .annotation_block
            .as_ref()
            .expect("CPython still creates an AnnotationBlock for future annotations");

        assert!(
            annotation_block.lookup(&"T".into()).is_some(),
            "CPython symtable_visit_annotation still visits the annotation expression with future annotations"
        );
    }

    #[test]
    fn annotation_like_format_parameter_is_marked_used_like_cpython() {
        let table = scan_source("def f(x: T): pass\n");
        let annotation_block = table
            .sub_tables
            .iter()
            .find(|table| table.typ == CompilerScope::Annotation)
            .expect("missing function annotation block");
        let format = annotation_block
            .lookup(&".format".into())
            .expect("missing annotation .format parameter");
        assert_eq!(annotation_block.varnames, [".format"]);
        assert!(
            format
                .flags
                .contains(SymbolFlags::DEF_PARAM | SymbolFlags::USE),
            "CPython symtable_enter_block() adds both DEF_PARAM and USE for annotation-like .format"
        );

        let table = scan_source("type A = T\n");
        let alias = table
            .sub_tables
            .iter()
            .find(|table| table.typ == CompilerScope::TypeAlias)
            .expect("missing type alias scope");
        let format = alias
            .lookup(&".format".into())
            .expect("missing type alias .format parameter");
        assert_eq!(alias.varnames, [".format"]);
        assert!(
            format
                .flags
                .contains(SymbolFlags::DEF_PARAM | SymbolFlags::USE),
            "CPython TypeAliasBlock .format has DEF_PARAM | USE"
        );

        let table = scan_source("def f[T: B](): pass\n");
        let type_params = table
            .sub_tables
            .iter()
            .find(|table| table.typ == CompilerScope::TypeParams)
            .expect("missing type params scope");
        let type_variable = type_params
            .sub_tables
            .iter()
            .find(|table| table.typ == CompilerScope::TypeVariable)
            .expect("missing type variable scope");
        let format = type_variable
            .lookup(&".format".into())
            .expect("missing type variable .format parameter");
        assert_eq!(type_variable.varnames, [".format"]);
        assert!(type_params.lookup(&".format".into()).is_none());
        assert!(
            format
                .flags
                .contains(SymbolFlags::DEF_PARAM | SymbolFlags::USE),
            "CPython TypeVariableBlock .format has DEF_PARAM | USE"
        );
    }

    #[test]
    fn deferred_annotation_store_names_are_not_public_symbols() {
        let module = scan_source("x: int\n");
        assert!(module.lookup(&"__annotate__".into()).is_none());
        assert!(module.annotation_block.is_some());

        let module = scan_source("class C:\n    y: str\n");
        let class = module
            .sub_tables
            .iter()
            .find(|table| table.typ == CompilerScope::Class)
            .expect("missing class scope");
        assert!(class.lookup(&"__annotate_func__".into()).is_none());
        assert!(class.annotation_block.is_some());
    }

    #[test]
    fn generic_class_symbols_follow_cpython_insertion_order() {
        let module = scan_source("class C[T]:\n    q = [lambda: i for i in range(2)]\n");
        let type_params = module
            .sub_tables
            .iter()
            .find(|table| table.typ == CompilerScope::TypeParams)
            .expect("missing type parameter scope");
        let class = type_params
            .sub_tables
            .iter()
            .find(|table| table.typ == CompilerScope::Class)
            .expect("missing generic class scope");
        assert_eq!(
            class.symbols.keys().collect::<Vec<_>>(),
            ["__type_params__", ".type_params", "q", "range", "i"]
        );
    }

    #[test]
    fn function_signature_annotation_block_is_sibling_like_cpython() {
        let table = scan_source("def f(x: T): pass\n");
        assert_eq!(table.sub_tables[0].typ, CompilerScope::Annotation);
        assert!(table.sub_tables[0].annotations_used);
        assert_eq!(table.sub_tables[1].typ, CompilerScope::Function);
        assert!(
            table.sub_tables[1].annotation_block.is_none(),
            "CPython stores the function signature AnnotationBlock as a child keyed by arguments, not on the function block"
        );

        let table = scan_source("def f(x): pass\n");
        assert_eq!(table.sub_tables[0].typ, CompilerScope::Annotation);
        assert!(!table.sub_tables[0].annotations_used);
        assert_eq!(table.sub_tables[1].typ, CompilerScope::Function);
    }

    #[test]
    fn future_function_signature_annotation_block_is_hidden_like_cpython() {
        let table = scan_source("from __future__ import annotations\ndef f(x: T): pass\n");
        assert_eq!(table.sub_tables[0].typ, CompilerScope::Function);
        assert_eq!(
            table.hidden_annotation_blocks[0].typ,
            CompilerScope::Annotation
        );
        assert!(table.hidden_annotation_blocks[0].annotations_used);
        assert!(
            table.sub_tables[0].annotation_block.is_none(),
            "CPython future AnnotationBlock stays in st_blocks and is not attached to the FunctionBlock"
        );

        let table = scan_source("from __future__ import annotations\ndef f(x): pass\n");
        assert_eq!(table.sub_tables[0].typ, CompilerScope::Function);
        assert_eq!(
            table.hidden_annotation_blocks[0].typ,
            CompilerScope::Annotation
        );
        assert!(!table.hidden_annotation_blocks[0].annotations_used);
    }

    #[test]
    fn annassign_marks_current_scope_annotations_used_like_cpython() {
        let table = scan_source("x: int\n");
        assert!(
            table.annotations_used,
            "CPython AnnAssign_kind sets ste_annotations_used on the current scope"
        );

        let table = scan_source("class C:\n    x: int\n");
        let class = table
            .sub_tables
            .iter()
            .find(|table| table.typ == CompilerScope::Class)
            .expect("missing class scope");
        assert!(
            class.annotations_used,
            "CPython AnnAssign_kind sets ste_annotations_used on class scopes"
        );

        let table = scan_source("def f():\n    x: int\n");
        let function = table
            .sub_tables
            .iter()
            .find(|table| table.typ == CompilerScope::Function)
            .expect("missing function scope");
        assert!(
            function.annotations_used,
            "CPython AnnAssign_kind also marks function-local annotations"
        );
    }

    #[test]
    fn class_base_child_scope_precedes_class_scope_like_cpython() {
        let table = scan_source("class C((lambda: Base)()):\n    pass\n");
        assert_eq!(table.sub_tables[0].typ, CompilerScope::Lambda);
        assert_eq!(table.sub_tables[1].typ, CompilerScope::Class);
    }

    #[test]
    fn try_handler_child_scope_precedes_else_scope_like_cpython() {
        let table = scan_source(
            "\
def f(x):
    try:
        pass
    except Exception:
        y = 1
        def h():
            return y
    else:
        def e():
            return x
",
        );
        let function = table
            .sub_tables
            .iter()
            .find(|table| table.name == "f")
            .expect("missing function scope");

        let function_child_names = function
            .sub_tables
            .iter()
            .filter(|table| table.typ == CompilerScope::Function)
            .map(|table| table.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(function_child_names, vec!["h", "e"]);
    }

    #[test]
    fn function_default_child_scope_precedes_decorator_scope_like_cpython() {
        let table = scan_source(
            "\
@(lambda decorator_arg: decorator_arg)
def f(x=(lambda: 1)()):
    pass
",
        );
        let lambdas = table
            .sub_tables
            .iter()
            .filter(|table| table.typ == CompilerScope::Lambda)
            .collect::<Vec<_>>();

        assert_eq!(lambdas.len(), 2);
        assert!(
            lambdas[0].varnames.is_empty(),
            "CPython symtable visits function defaults before decorators"
        );
        assert_eq!(lambdas[1].varnames, vec!["decorator_arg"]);
    }

    #[test]
    fn future_annotations_still_rejects_named_expr_in_annotation_like_cpython() {
        let err =
            scan_source_result("from __future__ import annotations\nx: (y := int)\n").unwrap_err();

        assert_eq!(
            err.error,
            "named expression cannot be used within an annotation"
        );
    }

    #[test]
    fn import_star_outside_module_uses_cpython_symtable_message() {
        let err = scan_source_result("def f():\n    from m import *\n").unwrap_err();

        assert_eq!(err.error, "import * only allowed at module level");
    }

    #[test]
    fn import_as_error_location_uses_alias_location_like_cpython() {
        for (source, line, start, end) in [
            ("import module as __debug__\n", 1, 8, 27),
            ("import thing.more as __debug__", 1, 8, 31),
            ("from thing import other as __debug__", 1, 19, 37),
            ("from thing import (\n other as __debug__,\n)", 2, 2, 20),
            ("from __future__ import division as __debug__", 1, 24, 45),
            ("lazy import thing as __debug__", 1, 13, 31),
            (
                "pass\nfrom __future__ import division as __debug__",
                2,
                24,
                45,
            ),
            (
                "pass; from __future__ import division as __debug__",
                1,
                30,
                51,
            ),
            (
                "def f():\n from __future__ import division as __debug__",
                2,
                25,
                46,
            ),
        ] {
            let err = scan_source_result(source).unwrap_err();
            assert_eq!(err.error, "cannot assign to __debug__", "{source:?}");
            let location = err.location.unwrap();
            let end_location = err.end_location.unwrap();
            assert_eq!(location.line.get(), line, "{source:?}");
            assert_eq!(end_location.line.get(), line, "{source:?}");
            assert_eq!(location.character_offset.get(), start, "{source:?}");
            assert_eq!(end_location.character_offset.get(), end, "{source:?}");
        }
    }

    #[test]
    fn function_def_error_location_uses_statement_location_like_cpython() {
        let source = "def __debug__():\n    pass\n";
        let err = scan_source_result(source).unwrap_err();

        assert_eq!(err.error, "cannot assign to __debug__");
        let location = err.location.unwrap();
        assert_eq!(location.line.get(), 1);
        assert_eq!(
            location.character_offset.get(),
            1,
            "CPython reports LOCATION(s) for FunctionDef, at 'def'"
        );
    }

    #[test]
    fn decorated_definition_positions_start_at_the_header_like_cpython() {
        for (source, line, column) in [
            ("@d # def is not a header\ndef \tNAME(): pass", 2, 1),
            ("@d\n# class is not a header\nclass\tNAME: pass", 3, 1),
            ("@(d\n  # def is not a header\n)\ndef NAME(): pass", 4, 1),
            ("@d\nasync\tdef NAME(): pass", 2, 1),
            ("@d\nasync \\\n def NAME(): pass", 2, 1),
            ("def outer():\n    @d\n    def NAME(): pass", 3, 5),
        ] {
            let table = scan_source(&source.replace("NAME", "named"));
            let owner = if source.starts_with("def outer") {
                table
                    .sub_tables
                    .iter()
                    .find(|table| table.name == "outer" && table.typ == CompilerScope::Function)
                    .unwrap()
            } else {
                &table
            };
            let scope = owner
                .sub_tables
                .iter()
                .find(|table| {
                    table.name == "named"
                        && matches!(
                            table.typ,
                            CompilerScope::Function
                                | CompilerScope::AsyncFunction
                                | CompilerScope::Class
                        )
                })
                .unwrap();
            assert_eq!(scope.line_number, line, "{source:?}");

            let err = scan_source_result(&source.replace("NAME", "__debug__")).unwrap_err();
            assert_eq!(err.error, "cannot assign to __debug__", "{source:?}");
            let location = err.location.unwrap();
            assert_eq!(location.line.get(), line as usize, "{source:?}");
            assert_eq!(location.character_offset.get(), column, "{source:?}");
        }
    }

    #[test]
    fn global_after_assign_error_location_uses_statement_location_like_cpython() {
        let source = "def f():\n    x = 1\n    global x\n";
        let err = scan_source_result(source).unwrap_err();

        assert_eq!(
            err.error,
            "name 'x' is assigned to before global declaration"
        );
        let location = err.location.unwrap();
        assert_eq!(location.line.get(), 3);
        assert_eq!(
            location.character_offset.get(),
            5,
            "CPython reports LOCATION(s) for global directives, at 'global'"
        );
    }

    #[test]
    fn repeated_global_rechecks_prior_uses_and_definitions() {
        for (statement, reason) in [
            ("x", "is used prior to"),
            ("x = 1", "is assigned to before"),
            ("del x", "is assigned to before"),
        ] {
            let source = format!("def f():\n    global x\n    {statement}\n    global x\n");
            let err = scan_source_result(&source).unwrap_err();
            assert_eq!(err.error, format!("name 'x' {reason} global declaration"));
            let start = err.location.unwrap();
            let end = err.end_location.unwrap();
            assert_eq!((start.line.get(), start.character_offset.get()), (4, 5));
            assert_eq!((end.line.get(), end.character_offset.get()), (4, 13));
        }
        // Repetition alone is legal. Imports do not carry any of the
        // definition flags checked by a scope directive.
        assert!(scan_source_result("global x\nglobal x\n").is_ok());
        assert!(scan_source_result("def f():\n    global x\n    import x\n    global x\n").is_ok());
    }

    #[test]
    fn module_nonlocal_is_rejected_during_scope_analysis() {
        let module_error = "nonlocal declaration not allowed at module level";
        let conflict = "name 'x' is nonlocal and global";
        for (source, error, line, start_col, end_col) in [
            ("nonlocal x", module_error, 1, 1, 11),
            ("nonlocal x\nnonlocal x", module_error, 1, 1, 11),
            (
                "x\nnonlocal x",
                "name 'x' is used prior to nonlocal declaration",
                2,
                1,
                11,
            ),
            (
                "x: int\nnonlocal x",
                "annotated name 'x' can't be nonlocal",
                2,
                1,
                11,
            ),
            ("global x\nnonlocal x", conflict, 1, 1, 9),
            ("nonlocal x\nglobal x", conflict, 1, 1, 11),
            ("nonlocal x\ndef f():\n    global x", conflict, 1, 1, 11),
            (
                "nonlocal x\n__debug__ = 42",
                "cannot assign to __debug__",
                2,
                1,
                10,
            ),
            (
                "nonlocal x\ndef f(x):\n    global x",
                "name 'x' is parameter and global",
                3,
                5,
                13,
            ),
            (
                "def f():\n    nonlocal missing\nnonlocal x",
                module_error,
                3,
                1,
                11,
            ),
            (
                "def f():\n    nonlocal x",
                "no binding for nonlocal 'x' found",
                2,
                5,
                15,
            ),
        ] {
            let err = scan_source_result(source).unwrap_err();
            assert_eq!(err.error, error, "{source}");
            let start = err.location.unwrap();
            let end = err.end_location.unwrap();
            assert_eq!(
                (start.line.get(), start.character_offset.get()),
                (line, start_col),
                "{source}"
            );
            assert_eq!(
                (end.line.get(), end.character_offset.get()),
                (line, end_col),
                "{source}"
            );
        }

        assert!(scan_source_result(
            "def f():\n    x = 0\n    def g():\n        nonlocal x\n        return x\n    return g"
        ).is_ok());
    }

    #[test]
    fn private_scope_directive_conflicts_use_source_spelling() {
        for (directive, statement, message) in [
            (
                "global",
                "__x = 1",
                "name '__x' is assigned to before global declaration",
            ),
            (
                "nonlocal",
                "__x",
                "name '__x' is used prior to nonlocal declaration",
            ),
            (
                "nonlocal",
                "__x: int",
                "annotated name '__x' can't be nonlocal",
            ),
        ] {
            let source =
                format!("class C:\n    def f():\n        {statement}\n        {directive} __x\n");
            let err = scan_source_result(&source).unwrap_err();
            assert_eq!(err.error, message);
            let start = err.location.unwrap();
            assert_eq!((start.line.get(), start.character_offset.get()), (4, 9));
        }
    }

    #[test]
    fn parent_directive_errors_precede_child_scope_analysis() {
        for (source, error, line, column, end_column) in [
            (
                "def f():\n    def g():\n        nonlocal child\n    nonlocal parent",
                "no binding for nonlocal 'parent' found",
                4,
                5,
                20,
            ),
            (
                "def f():\n    def g():\n        nonlocal child\n    global outer\n    nonlocal outer",
                "name 'outer' is nonlocal and global",
                4,
                5,
                17,
            ),
            (
                "def f[T]():\n    def g():\n        nonlocal child\n    nonlocal T",
                "nonlocal binding not allowed for type parameter 'T'",
                4,
                5,
                15,
            ),
            (
                "class C:\n    def f(self):\n        nonlocal child\n    nonlocal outer",
                "no binding for nonlocal 'outer' found",
                4,
                5,
                19,
            ),
        ] {
            let err = scan_source_result(source).unwrap_err();
            assert_eq!(err.error, error, "{source}");
            let start = err.location.unwrap();
            let end = err.end_location.unwrap();
            assert_eq!(
                (start.line.get(), start.character_offset.get()),
                (line, column)
            );
            assert_eq!(
                (end.line.get(), end.character_offset.get()),
                (line, end_column)
            );
        }

        for source in [
            "def f():\n    x = 1\n    class C:\n        x = 2\n        def g(self):\n            nonlocal x\n            return x",
            "def f():\n    x = 1\n    class C:\n        nonlocal x\n        x = 2\n    return x",
            "def f[T]():\n    T = 1\n    def g():\n        nonlocal T\n        return T",
            "class C[T]:\n    T = 1\n    def g(self):\n        nonlocal T",
            "class C[T]:\n    def g(self):\n        nonlocal __class__\n        return __class__",
        ] {
            assert!(scan_source_result(source).is_ok(), "{source}");
        }
    }

    #[test]
    fn type_param_debug_name_is_checked_like_cpython_add_def_ctx() {
        let source = "class C[__debug__]:\n    pass\n";
        let err = scan_source_result(source).unwrap_err();

        assert_eq!(err.error, "cannot assign to __debug__");
        let location = err.location.unwrap();
        assert_eq!(location.line.get(), 1);
        assert_eq!(
            location.character_offset.get(),
            9,
            "CPython symtable_add_def_ctx checks DEF_TYPE_PARAM | DEF_LOCAL at LOCATION(tp)"
        );
    }

    #[test]
    fn except_handler_name_error_location_uses_handler_location_like_cpython() {
        let source = "try:\n    pass\nexcept Exception as __debug__:\n    pass\n";
        let err = scan_source_result(source).unwrap_err();

        assert_eq!(err.error, "cannot assign to __debug__");
        let location = err.location.unwrap();
        assert_eq!(location.line.get(), 3);
        assert_eq!(
            location.character_offset.get(),
            1,
            "CPython reports LOCATION(eh) for except-handler names, at 'except'"
        );
    }

    #[test]
    fn match_star_capture_error_location_uses_pattern_location_like_cpython() {
        let source = "match subject:\n    case [*__debug__]:\n        pass\n";
        let err = scan_source_result(source).unwrap_err();

        assert_eq!(err.error, "cannot assign to __debug__");
        let location = err.location.unwrap();
        assert_eq!(location.line.get(), 2);
        assert_eq!(
            location.character_offset.get(),
            11,
            "CPython reports LOCATION(p) for MatchStar, at the '*'"
        );
    }

    #[test]
    fn named_expr_in_lambda_inside_comprehension_iter_is_rejected_like_cpython() {
        let err = scan_source_result("[x for x in (lambda: (y := 1))()]\n").unwrap_err();

        assert_eq!(
            err.error,
            "assignment expression cannot be used in a comprehension iterable expression"
        );
    }

    #[test]
    fn yield_in_lambda_inside_comprehension_body_is_not_comprehension_yield_like_cpython() {
        scan_source_result("[(lambda: (yield x)) for x in xs]\n").expect(
            "CPython checks ste_comprehension on the current lambda block, not the enclosing comprehension",
        );
    }

    #[test]
    fn yield_in_comprehension_scans_value_before_comprehension_error_like_cpython() {
        let err = scan_source_result("[(yield (x := 1)) for x in xs]\n").unwrap_err();

        assert_eq!(
            err.error,
            "assignment expression cannot rebind comprehension iteration variable 'x'"
        );
    }

    #[test]
    fn named_expr_in_function_annotation_comprehension_is_allowed_like_cpython() {
        scan_source_result("def f(x: [(y := int) for _ in xs]): pass\n").expect(
            "CPython skips AnnotationBlock while extending namedexpr scope from a comprehension",
        );
    }

    #[test]
    fn named_expr_in_class_annotation_comprehension_uses_cpython_message() {
        let err = scan_source_result("class C:\n    x: [(y := int) for _ in xs]\n").unwrap_err();

        assert_eq!(
            err.error,
            "assignment expression within a comprehension cannot be used in a class body"
        );
    }

    #[test]
    fn named_expr_in_type_alias_comprehension_uses_cpython_message() {
        let err = scan_source_result("type A = [(y := int) for _ in xs]\n").unwrap_err();

        assert_eq!(
            err.error,
            "assignment expression within a comprehension cannot be used in a type alias"
        );
    }

    #[test]
    fn named_expr_in_type_parameters_block_uses_cpython_message() {
        let err = scan_source_result("class C[T]((base := object)): pass\n").unwrap_err();

        assert_eq!(
            err.error,
            "named expression cannot be used within the definition of a generic"
        );
    }

    #[test]
    fn named_expr_in_typevar_bound_comprehension_uses_cpython_message() {
        let err = scan_source_result("def f[T: [(y := int) for _ in xs]](): pass\n").unwrap_err();

        assert_eq!(
            err.error,
            "assignment expression within a comprehension cannot be used in a TypeVar bound"
        );
    }
}
