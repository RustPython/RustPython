//! Dispose of discarded parser trees without recursing through unbounded ownership chains.
use ast::visitor::transformer::{self, Transformer};
use core::cell::{Cell, RefCell};
use ruff_python_ast as ast;

enum Node {
    Expr(ast::Expr),
    Stmt(ast::Stmt),
    Pattern(ast::Pattern),
    Interpolation(ast::InterpolatedStringElement),
    TypeParam(ast::TypeParam),
    ExceptHandler(ast::ExceptHandler),
    Constant(ast::ConstantValue),
}
// Indirect helper nodes (such as a keyword or a comprehension) cannot
// form recursive chains without passing through one of the visited nodes.
const CHUNK_DEPTH: usize = 16;

#[derive(Default)]
struct Drain {
    pending: RefCell<Vec<Node>>,
    depth: Cell<usize>,
}
impl Drain {
    fn push(&self, node: Node) {
        self.pending.borrow_mut().push(node);
    }
    // Keep shallow trees intact so they need no worklist allocation. For
    // deeper ones, detach one subtree per chunk, then drop the chunks in turn.
    fn visit_chunk<T>(
        &self,
        node: &mut T,
        detach: impl FnOnce(&mut T) -> Node,
        walk: impl FnOnce(&Self, &mut T),
    ) {
        let depth = self.depth.get();
        if depth == CHUNK_DEPTH {
            self.push(detach(node));
        } else {
            self.depth.set(depth + 1);
            walk(self, node);
            self.depth.set(depth);
        }
    }

    fn finish(&self) {
        loop {
            let next = self.pending.borrow_mut().pop();
            let Some(mut node) = next else { break };
            match &mut node {
                Node::Expr(n) => self.visit_expr(n),
                Node::Stmt(n) => self.visit_stmt(n),
                Node::Pattern(n) => self.visit_pattern(n),
                Node::Interpolation(n) => self.visit_interpolated_string_element(n),
                Node::TypeParam(n) => self.visit_type_param(n),
                Node::ExceptHandler(n) => self.visit_except_handler(n),
                Node::Constant(n) => match n {
                    ast::ConstantValue::Tuple(xs) | ast::ConstantValue::Frozenset(xs) => {
                        for x in core::mem::take(xs) {
                            self.push(Node::Constant(x));
                        }
                    }
                    ast::ConstantValue::None
                    | ast::ConstantValue::Boolean(_)
                    | ast::ConstantValue::Str(_)
                    | ast::ConstantValue::Bytes(_)
                    | ast::ConstantValue::Integer(_)
                    | ast::ConstantValue::Float(_)
                    | ast::ConstantValue::Complex { .. }
                    | ast::ConstantValue::Ellipsis => {}
                },
            }
        }
    }
    fn expr_runtime(&self, node: &mut ast::Expr) {
        match node {
            ast::Expr::BoolOp(n) => {
                if let Some(xs) = n.runtime_values.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
            }
            ast::Expr::Dict(n) => {
                if let Some(xs) = n.runtime_values.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
            }
            ast::Expr::Set(n) => {
                if let Some(xs) = n.runtime_elts.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
            }
            ast::Expr::Compare(n) => {
                if let Some(xs) = n.runtime_comparators.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
            }
            ast::Expr::FString(n) => {
                if let Some(xs) = n.runtime_joined_str.take() {
                    for x in xs {
                        self.push(Node::Expr(x));
                    }
                }
                if let Some(xs) = n.runtime_values.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
            }
            ast::Expr::TString(n) => {
                if let Some(xs) = n.runtime_template_str.take() {
                    for x in xs {
                        self.push(Node::Expr(x));
                    }
                }
                if let Some(xs) = n.runtime_values.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
            }
            ast::Expr::List(n) => {
                if let Some(xs) = n.runtime_elts.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
            }
            ast::Expr::Tuple(n) => {
                if let Some(xs) = n.runtime_elts.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
            }
            ast::Expr::Constant(n) => self.push(Node::Constant(core::mem::replace(
                &mut n.value,
                ast::ConstantValue::None,
            ))),
            _ => {}
        }
    }
    fn stmt_runtime(&self, node: &mut ast::Stmt) {
        match node {
            ast::Stmt::FunctionDef(n) => {
                if let Some(xs) = n.runtime_decorator_list.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
                if let Some(xs) = n.runtime_body.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
            }
            ast::Stmt::ClassDef(n) => {
                if let Some(xs) = n.runtime_decorator_list.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
                if let Some(xs) = n.runtime_body.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
            }
            ast::Stmt::Delete(n) => {
                if let Some(xs) = n.runtime_targets.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
            }
            ast::Stmt::Assign(n) => {
                if let Some(xs) = n.runtime_targets.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
            }
            ast::Stmt::For(n) => {
                if let Some(xs) = n.runtime_body.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
                if let Some(xs) = n.runtime_orelse.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
            }
            ast::Stmt::While(n) => {
                if let Some(xs) = n.runtime_body.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
                if let Some(xs) = n.runtime_orelse.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
            }
            ast::Stmt::If(n) => {
                if let Some(xs) = n.runtime_body.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
            }
            ast::Stmt::With(n) => {
                if let Some(xs) = n.runtime_body.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
            }
            ast::Stmt::Try(n) => {
                if let Some(xs) = n.runtime_body.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
                if let Some(xs) = n.runtime_handlers.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::ExceptHandler(x));
                    }
                }
                if let Some(xs) = n.runtime_orelse.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
                if let Some(xs) = n.runtime_finalbody.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Stmt(x));
                    }
                }
            }
            _ => {}
        }
    }
    fn pattern_runtime(&self, node: &mut ast::Pattern) {
        match node {
            ast::Pattern::MatchSequence(n) => {
                if let Some(xs) = n.runtime_patterns.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Pattern(x));
                    }
                }
            }
            ast::Pattern::MatchMapping(n) => {
                if let Some(xs) = n.runtime_keys.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Expr(x));
                    }
                }
                if let Some(xs) = n.runtime_patterns.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Pattern(x));
                    }
                }
            }
            ast::Pattern::MatchClass(n) => {
                if let Some(xs) = n.runtime_patterns.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Pattern(x));
                    }
                }
                if let Some(xs) = n.runtime_kwd_patterns.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Pattern(x));
                    }
                }
            }
            ast::Pattern::MatchOr(n) => {
                if let Some(xs) = n.runtime_patterns.take() {
                    for x in xs.into_iter().flatten() {
                        self.push(Node::Pattern(x));
                    }
                }
            }
            _ => {}
        }
    }
    fn interpolation_runtime(&self, node: &mut ast::InterpolatedStringElement) {
        if let ast::InterpolatedStringElement::Interpolation(n) = node {
            if let Some(x) = n.runtime_str.take() {
                self.push(Node::Constant(x));
            }
            if let Some(x) = n.runtime_interpolation_format_spec.take() {
                self.push(Node::Expr(*x));
            }
            if let Some(x) = n.runtime_formatted_value_format_spec.take() {
                self.push(Node::Expr(*x));
            }
        }
    }
}
impl Transformer for Drain {
    fn visit_expr(&self, node: &mut ast::Expr) {
        self.visit_chunk(
            node,
            |node| {
                Node::Expr(core::mem::replace(
                    node,
                    ast::Expr::NoneLiteral(Default::default()),
                ))
            },
            |drain, node| {
                drain.expr_runtime(node);
                transformer::walk_expr(drain, node);
            },
        );
    }
    fn visit_stmt(&self, node: &mut ast::Stmt) {
        self.visit_chunk(
            node,
            |node| {
                Node::Stmt(core::mem::replace(
                    node,
                    ast::Stmt::Pass(ast::StmtPass {
                        node_index: Default::default(),
                        range: Default::default(),
                    }),
                ))
            },
            |drain, node| {
                drain.stmt_runtime(node);
                transformer::walk_stmt(drain, node);
            },
        );
    }
    fn visit_pattern(&self, node: &mut ast::Pattern) {
        self.visit_chunk(
            node,
            |node| {
                Node::Pattern(core::mem::replace(
                    node,
                    ast::Pattern::MatchAs(ast::PatternMatchAs {
                        node_index: Default::default(),
                        range: Default::default(),
                        pattern: None,
                        name: None,
                    }),
                ))
            },
            |drain, node| {
                drain.pattern_runtime(node);
                transformer::walk_pattern(drain, node);
            },
        );
    }
    fn visit_interpolated_string_element(&self, node: &mut ast::InterpolatedStringElement) {
        self.visit_chunk(
            node,
            |node| {
                Node::Interpolation(core::mem::replace(
                    node,
                    ast::InterpolatedStringElement::Literal(
                        ast::InterpolatedStringLiteralElement {
                            node_index: Default::default(),
                            range: Default::default(),
                            value: "".into(),
                        },
                    ),
                ))
            },
            |drain, node| {
                drain.interpolation_runtime(node);
                transformer::walk_interpolated_string_element(drain, node);
            },
        );
    }
    fn visit_elif_else_clause(&self, n: &mut ast::ElifElseClause) {
        if let Some(xs) = n.runtime_body.take() {
            for x in xs.into_iter().flatten() {
                self.push(Node::Stmt(x));
            }
        }
        if let Some(xs) = n.runtime_orelse.take() {
            for x in xs.into_iter().flatten() {
                self.push(Node::Stmt(x));
            }
        }
        transformer::walk_elif_else_clause(self, n);
    }
    fn visit_comprehension(&self, n: &mut ast::Comprehension) {
        if let Some(xs) = n.runtime_ifs.take() {
            for x in xs.into_iter().flatten() {
                self.push(Node::Expr(x));
            }
        }
        transformer::walk_comprehension(self, n);
    }
    fn visit_parameters(&self, n: &mut ast::Parameters) {
        if let Some(xs) = n.runtime_defaults.take() {
            for x in xs.into_iter().flatten() {
                self.push(Node::Expr(x));
            }
        }
        transformer::walk_parameters(self, n);
    }
    fn visit_arguments(&self, n: &mut ast::Arguments) {
        if let Some(xs) = n.runtime_args.take() {
            for x in xs.into_iter().flatten() {
                self.push(Node::Expr(x));
            }
        }
        if let Some(xs) = n.runtime_bases.take() {
            for x in xs.into_iter().flatten() {
                self.push(Node::Expr(x));
            }
        }
        transformer::walk_arguments(self, n);
    }
    fn visit_type_params(&self, n: &mut ast::TypeParams) {
        if let Some(xs) = n.runtime_type_params.take() {
            for x in xs.into_iter().flatten() {
                self.push(Node::TypeParam(x));
            }
        }
        transformer::walk_type_params(self, n);
    }
    fn visit_match_case(&self, n: &mut ast::MatchCase) {
        if let Some(xs) = n.runtime_body.take() {
            for x in xs.into_iter().flatten() {
                self.push(Node::Stmt(x));
            }
        }
        transformer::walk_match_case(self, n);
    }
    fn visit_except_handler(&self, node: &mut ast::ExceptHandler) {
        let ast::ExceptHandler::ExceptHandler(n) = node;
        if let Some(xs) = n.runtime_body.take() {
            for x in xs.into_iter().flatten() {
                self.push(Node::Stmt(x));
            }
        }
        transformer::walk_except_handler(self, node);
    }
}
pub(super) fn drain(mut tree: ast::Mod) {
    let d = Drain::default();
    match &mut tree {
        ast::Mod::Module(n) => {
            if let Some(xs) = n.runtime_body.take() {
                for x in xs.into_iter().flatten() {
                    d.push(Node::Stmt(x));
                }
            }
            d.visit_body(&mut n.body)
        }
        ast::Mod::Expression(n) => d.visit_expr(&mut n.body),
    }
    d.finish();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompileError, CompileOpts, Mode, compile};

    fn unary_chain(len: usize) -> ast::Expr {
        let mut expression = ast::Expr::NoneLiteral(Default::default());
        for _ in 0..len {
            expression = ast::ExprUnaryOp {
                range: Default::default(),
                node_index: Default::default(),
                op: ast::UnaryOp::Not,
                operand: Box::new(expression),
            }
            .into();
        }
        expression
    }

    #[test]
    fn shallow_chunks_do_not_allocate_work() {
        let mut expression = unary_chain(CHUNK_DEPTH - 1);
        let drain = Drain::default();
        drain.visit_expr(&mut expression);
        assert_eq!(drain.pending.borrow().capacity(), 0);
    }

    #[test]
    fn deeper_chunks_are_detached_and_drained() {
        let mut expression = unary_chain(CHUNK_DEPTH * 5);
        let drain = Drain::default();
        drain.visit_expr(&mut expression);
        assert_eq!(drain.pending.borrow().len(), 1);
        drain.finish();
        assert!(drain.pending.borrow().is_empty());
    }

    #[test]
    fn rejected_compile_preserves_recursion_error() {
        // Lower the compiler budget on modest, ordinary input: no native
        // stack failure is required to exercise the rejected-parse path.
        let opts = CompileOpts {
            recursion_limit: 2,
            ..CompileOpts::default()
        };
        let error = compile("not not not value", Mode::Eval, "<test>", opts).unwrap_err();
        assert!(matches!(
            error,
            CompileError::Codegen(crate::codegen::error::CodegenError {
                error: crate::codegen::error::CodegenErrorType::RecursionError,
                ..
            })
        ));
    }
}
