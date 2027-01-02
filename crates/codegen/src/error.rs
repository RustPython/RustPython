use alloc::{boxed::Box, fmt};
use core::fmt::Display;
use rustpython_compiler_core::{SourceLocation, SourceLocationRange};
use thiserror::Error;

// pub type CodegenError = rustpython_parser_core::source_code::LocatedError<CodegenErrorType>;

#[derive(Error, Debug)]
pub struct CodegenError {
    pub location: Option<SourceLocation>,
    pub end_location: Option<SourceLocation>,
    #[source]
    pub error: CodegenErrorType,
    pub source_path: String,
}

impl CodegenError {
    /// Signed coordinates from an AST object when OneIndexed cannot represent them.
    #[must_use]
    pub fn ast_syntax_location(&self) -> Option<SourceLocationRange> {
        match &self.error {
            CodegenErrorType::AstSyntaxDiagnostic { location, .. }
            | CodegenErrorType::AstAttributeDiagnostic { location, .. } => Some(*location),
            _ => None,
        }
    }

    /// _PyCompile_Error constructs SyntaxError with a location tuple. The
    /// symbol table and future-feature scanner add location attributes later.
    #[must_use]
    pub const fn uses_location_argument(&self) -> bool {
        self.location.is_some()
            && self.end_location.is_some()
            && !matches!(
                self.error,
                CodegenErrorType::SymbolTable(_)
                    | CodegenErrorType::AstAttributeDiagnostic { .. }
                    | CodegenErrorType::InvalidFutureFeature(_)
                    | CodegenErrorType::InvalidFutureBraces
            )
    }
}

impl fmt::Display for CodegenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // TODO:
        self.error.fmt(f)
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum InternalError {
    AllocationFailed,
    StackUnderflow,
    InconsistentStackDepth,
    InvalidStackEffect,
    MalformedControlFlowGraph,
    MissingSymbol(String),
    ConstIndexOutOfRange { index: usize, len: usize },
}

impl Display for InternalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllocationFailed => write!(f, "compiler allocation failed"),
            Self::StackUnderflow => write!(f, "Invalid CFG, stack underflow"),
            Self::InconsistentStackDepth => write!(f, "Invalid CFG, inconsistent stackdepth"),
            Self::InvalidStackEffect => write!(f, "Invalid stack effect"),
            Self::MalformedControlFlowGraph => write!(f, "malformed control flow graph."),
            Self::MissingSymbol(s) => write!(
                f,
                "The symbol '{s}' must be present in the symbol table, even when it is undefined in python."
            ),
            Self::ConstIndexOutOfRange { index, len } => {
                write!(
                    f,
                    "LOAD_CONST index {index} is out of range for consts (len={len})"
                )
            }
        }
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum CodegenErrorType {
    /// Invalid assignment, cannot store value in target.
    Assign(&'static str),
    /// Invalid delete
    Delete(&'static str),
    SyntaxError(String),
    AstSyntaxDiagnostic {
        error: Box<Self>,
        location: SourceLocationRange,
    },
    /// Signed AST coordinates applied with PyErr_RangedSyntaxLocationObject,
    /// rather than passed in the SyntaxError constructor's location tuple.
    AstAttributeDiagnostic {
        error: Box<Self>,
        location: SourceLocationRange,
    },
    SymbolTable(String),
    /// Multiple `*` detected
    MultipleStarArgs,
    MultipleStarredExpressionsInSequencePattern,
    MultipleStarredNamesInSequencePattern,
    /// Misplaced `*` expression
    InvalidStarExpr,
    /// Break statement outside of loop.
    InvalidBreak,
    /// Continue statement outside of loop.
    InvalidContinue,
    InvalidReturn,
    InvalidYield,
    InvalidYieldFrom,
    InvalidAwait,
    InvalidAsyncFor,
    InvalidAsyncWith,
    InvalidAsyncComprehension,
    AsyncYieldFrom,
    AsyncReturnValue,
    InvalidFuturePlacement,
    InvalidFutureFeature(String),
    InvalidFutureBraces,
    RecursionError,
    MemoryError,
    DocstringContainsSurrogate(rustpython_wtf8::Wtf8Buf),
    AstLocation(rustpython_compiler_core::AstLocationError),
    /// A partial internal AST location map reached a span operation.
    MixedAstLocationProvenance,
    TooManyStarUnpack,
    TooManyExpressionsInStarUnpackingSequencePattern,
    EmptyWithItems,
    EmptyWithBody,
    ForbiddenName,
    DuplicateStore(String),
    UnreachableWildcardPattern,
    UnreachableNameCapturePattern(String),
    RepeatedAttributePattern(String),
    ConflictingNameBindPattern,
    /// break/continue/return inside except* block
    BreakContinueReturnInExceptStar,
}

impl core::error::Error for CodegenErrorType {}

impl fmt::Display for CodegenErrorType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MixedAstLocationProvenance => {
                write!(f, "mixed AST location provenance")
            }
            Self::AstLocation(error) => match error {
                rustpython_compiler_core::AstLocationError::ExhaustedNodeIdentities => {
                    write!(f, "too many AST location identities")
                }
                rustpython_compiler_core::AstLocationError::ConflictingLocation => {
                    write!(f, "conflicting AST location identity")
                }
                rustpython_compiler_core::AstLocationError::CoordinateOverflow => {
                    write!(f, "AST location coordinate overflow")
                }
            },
            Self::Assign(target) => write!(f, "cannot assign to {target}"),
            Self::Delete(target) => write!(f, "cannot delete {target}"),
            Self::SyntaxError(err) | Self::SymbolTable(err) => write!(f, "{}", err.as_str()),
            Self::AstSyntaxDiagnostic { error, .. }
            | Self::AstAttributeDiagnostic { error, .. } => error.fmt(f),
            Self::MultipleStarArgs => {
                write!(f, "multiple starred expressions in assignment")
            }
            Self::MultipleStarredExpressionsInSequencePattern => {
                write!(f, "multiple starred expressions in sequence pattern")
            }
            Self::MultipleStarredNamesInSequencePattern => {
                write!(f, "multiple starred names in sequence pattern")
            }
            Self::InvalidStarExpr => write!(f, "can't use starred expression here"),
            Self::InvalidBreak => write!(f, "'break' outside loop"),
            Self::InvalidContinue => write!(f, "'continue' not properly in loop"),
            Self::InvalidReturn => write!(f, "'return' outside function"),
            Self::InvalidYield => write!(f, "'yield' outside function"),
            Self::InvalidYieldFrom => write!(f, "'yield from' outside function"),
            Self::InvalidAwait => write!(f, "'await' outside async function"),
            Self::InvalidAsyncFor => write!(f, "'async for' outside async function"),
            Self::InvalidAsyncWith => write!(f, "'async with' outside async function"),
            Self::InvalidAsyncComprehension => {
                write!(
                    f,
                    "asynchronous comprehension outside of an asynchronous function"
                )
            }
            Self::AsyncYieldFrom => write!(f, "'yield from' inside async function"),
            Self::AsyncReturnValue => write!(f, "'return' with value in async generator"),
            Self::InvalidFuturePlacement => write!(
                f,
                "from __future__ imports must occur at the beginning of the file"
            ),
            Self::InvalidFutureFeature(feat) => {
                // Match future.c's %.100s without splitting a UTF-8 code point.
                let feat = &feat[..feat.floor_char_boundary(100)];
                write!(f, "future feature {feat} is not defined")
            }
            Self::InvalidFutureBraces => write!(f, "not a chance"),
            Self::DocstringContainsSurrogate(_) => {
                write!(f, "docstring contains surrogate code points")
            }
            Self::MemoryError => write!(f, "compiler allocation failed"),
            Self::RecursionError => {
                write!(f, "maximum recursion depth exceeded during compilation")
            }
            Self::TooManyStarUnpack => {
                write!(f, "too many expressions in star-unpacking assignment")
            }
            Self::TooManyExpressionsInStarUnpackingSequencePattern => {
                write!(f, "too many expressions in star-unpacking sequence pattern")
            }
            Self::EmptyWithItems => {
                write!(f, "empty items on With")
            }
            Self::EmptyWithBody => {
                write!(f, "empty body on With")
            }
            Self::ForbiddenName => {
                write!(f, "forbidden attribute name")
            }
            Self::DuplicateStore(s) => write!(f, "multiple assignments to name '{s}' in pattern"),
            Self::UnreachableWildcardPattern => {
                write!(f, "wildcard makes remaining patterns unreachable")
            }
            Self::UnreachableNameCapturePattern(name) => {
                write!(
                    f,
                    "name capture '{name}' makes remaining patterns unreachable"
                )
            }
            Self::RepeatedAttributePattern(name) => {
                write!(f, "attribute name repeated in class pattern: {name}")
            }
            Self::ConflictingNameBindPattern => {
                write!(f, "alternative patterns bind different names")
            }
            Self::BreakContinueReturnInExceptStar => {
                write!(
                    f,
                    "'break', 'continue' and 'return' cannot appear in an except* block"
                )
            }
        }
    }
}
