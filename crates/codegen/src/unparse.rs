use crate::{
    interpolated_string_literal_value, interpolation_debug_text, interpolation_expression_text,
    string_literal_part_value,
};
use alloc::fmt;
use core::fmt::Write as _;
use ruff_python_ast as ast;
use ruff_text_size::Ranged;
use rustpython_compiler_core::{AstConstantKind, AstLocations, SourceFile, bytecode::ConstantData};
use rustpython_literal::escape::{AsciiEscape, UnicodeEscape};
use rustpython_wtf8::{Wtf8, Wtf8Buf};

pub(crate) mod precedence {
    macro_rules! precedence {
        ($($op:ident,)*) => {
            precedence!(@0, $($op,)*);
        };
        (@$i:expr, $op1:ident, $($op:ident,)*) => {
            pub(crate) const $op1: u8 = $i;
            precedence!(@$i + 1, $($op,)*);
        };
        (@$i:expr,) => {};
    }

    precedence!(
        TUPLE, TEST, OR, AND, NOT, CMP, // "EXPR" =
        BOR, BXOR, BAND, SHIFT, ARITH, TERM, FACTOR, POWER, AWAIT, ATOM,
    );

    pub(crate) const EXPR: u8 = BOR;
}

struct Unparser<'a, 'b> {
    out: &'a mut Wtf8Buf,
    source: &'b SourceFile,
    locations: Option<&'b AstLocations>,
}

impl<'a, 'b> Unparser<'a, 'b> {
    const fn new(
        out: &'a mut Wtf8Buf,
        source: &'b SourceFile,
        locations: Option<&'b AstLocations>,
    ) -> Self {
        Self {
            out,
            source,
            locations,
        }
    }

    fn p(&mut self, s: &str) -> fmt::Result {
        self.out.write_str(s)
    }

    fn p_id(&mut self, s: &ast::Identifier) -> fmt::Result {
        self.p(s.as_str())
    }

    fn p_if(&mut self, cond: bool, s: &str) -> fmt::Result {
        if cond {
            self.p(s)?;
        }
        Ok(())
    }

    fn p_delim(&mut self, first: &mut bool, s: &str) -> fmt::Result {
        self.p_if(!core::mem::take(first), s)
    }

    fn unparse_float(&mut self, value: f64, literal_inf: bool) -> fmt::Result {
        #[allow(clippy::correctness, clippy::assertions_on_constants)]
        const {
            assert!(f64::MAX_10_EXP == 308)
        };

        if literal_inf && value.is_infinite() {
            self.p(if value.is_sign_negative() {
                "-1e309"
            } else {
                "1e309"
            })
        } else {
            self.p(&rustpython_literal::float::to_string(value))
        }
    }

    fn unparse_complex(&mut self, real: f64, imag: f64, literal_inf: bool) -> fmt::Result {
        let repr = rustpython_literal::complex::to_string(real, imag);
        if literal_inf && (real.is_infinite() || imag.is_infinite()) {
            self.p(&repr.replace("inf", "1e309"))
        } else {
            self.p(&repr)
        }
    }

    // CPython append_ast_constant descends into tuples. Frozensets fall
    // through to append_repr and keep inf and Ellipsis in element repr output.
    fn unparse_constant_value(
        &mut self,
        value: &ast::ConstantValue,
        original: Option<&ConstantData>,
        literal_inf: bool,
    ) -> fmt::Result {
        // The VM saves a parallel constant tree when an AST value contains
        // lone surrogates that Ruff's UTF-8 strings cannot represent.
        let originals = match original {
            Some(ConstantData::Tuple { elements } | ConstantData::Frozenset { elements }) => {
                elements.as_slice()
            }
            _ => &[],
        };
        match value {
            ast::ConstantValue::None => self.p("None"),
            ast::ConstantValue::Boolean(value) => self.p(if *value { "True" } else { "False" }),
            ast::ConstantValue::Str(value) => {
                let text: &Wtf8 = match original {
                    Some(ConstantData::Str { value }) => value.as_ref(),
                    _ => value.as_ref().into(),
                };
                UnicodeEscape::new_repr(text).str_repr().write(self.out)
            }
            ast::ConstantValue::Bytes(value) => AsciiEscape::new_repr(value.as_ref())
                .bytes_repr()
                .write(self.out),
            ast::ConstantValue::Integer(value) => self.p(value.as_ref()),
            ast::ConstantValue::Tuple(elements) => {
                self.p("(")?;
                let mut first = true;
                for (index, element) in elements.iter().enumerate() {
                    self.p_delim(&mut first, ", ")?;
                    self.unparse_constant_value(element, originals.get(index), literal_inf)?;
                }
                self.p_if(elements.len() == 1, ",")?;
                self.p(")")
            }
            ast::ConstantValue::Frozenset(elements) => {
                if elements.is_empty() {
                    self.p("frozenset()")
                } else {
                    self.p("frozenset({")?;
                    let mut first = true;
                    for (index, element) in elements.iter().enumerate() {
                        self.p_delim(&mut first, ", ")?;
                        self.unparse_constant_value(element, originals.get(index), false)?;
                    }
                    self.p("})")
                }
            }
            ast::ConstantValue::Float(value) => self.unparse_float(*value, literal_inf),
            ast::ConstantValue::Complex { real, imag } => {
                self.unparse_complex(*real, *imag, literal_inf)
            }
            ast::ConstantValue::Ellipsis => self.p("Ellipsis"),
        }
    }

    fn unparse_expr(&mut self, ast: &ast::Expr, level: u8) -> fmt::Result {
        macro_rules! op_prec {
            ($op_ty:ident, $x:expr, $enu:path, $($var:ident($op:literal, $prec:ident)),*$(,)?) => {
                match $x {
                    $(<$enu>::$var => (op_prec!(@space $op_ty, $op), precedence::$prec),)*
                }
            };
            (@space bin, $op:literal) => {
                concat!(" ", $op, " ")
            };
            (@space un, $op:literal) => {
                $op
            };
        }
        macro_rules! group_if {
            ($lvl:expr, $body:block) => {{
                let group = level > $lvl;
                self.p_if(group, "(")?;
                let ret = $body;
                self.p_if(group, ")")?;
                ret
            }};
        }
        match &ast {
            ast::Expr::BoolOp(ast::ExprBoolOp {
                op,
                values,
                node_index: _,
                range: _range,
                ..
            }) => {
                let (op, prec) = op_prec!(bin, op, ast::BoolOp, And("and", AND), Or("or", OR));
                group_if!(prec, {
                    let mut first = true;
                    for val in values {
                        self.p_delim(&mut first, op)?;
                        self.unparse_expr(val, prec + 1)?;
                    }
                })
            }
            ast::Expr::Named(ast::ExprNamed {
                target,
                value,
                node_index: _,
                range: _range,
                ..
            }) => {
                group_if!(precedence::TUPLE, {
                    self.unparse_expr(target, precedence::ATOM)?;
                    self.p(" := ")?;
                    self.unparse_expr(value, precedence::ATOM)?;
                })
            }
            ast::Expr::BinOp(ast::ExprBinOp {
                left,
                op,
                right,
                node_index: _,
                range: _range,
                ..
            }) => {
                let right_associative = matches!(op, ast::Operator::Pow);
                let (op, prec) = op_prec!(
                    bin,
                    op,
                    ast::Operator,
                    Add("+", ARITH),
                    Sub("-", ARITH),
                    Mult("*", TERM),
                    MatMult("@", TERM),
                    Div("/", TERM),
                    Mod("%", TERM),
                    Pow("**", POWER),
                    LShift("<<", SHIFT),
                    RShift(">>", SHIFT),
                    BitOr("|", BOR),
                    BitXor("^", BXOR),
                    BitAnd("&", BAND),
                    FloorDiv("//", TERM),
                );
                group_if!(prec, {
                    self.unparse_expr(left, prec + right_associative as u8)?;
                    self.p(op)?;
                    self.unparse_expr(right, prec + !right_associative as u8)?;
                })
            }
            ast::Expr::UnaryOp(ast::ExprUnaryOp {
                op,
                operand,
                node_index: _,
                range: _range,
                ..
            }) => {
                let (op, prec) = op_prec!(
                    un,
                    op,
                    ast::UnaryOp,
                    Invert("~", FACTOR),
                    Not("not ", NOT),
                    UAdd("+", FACTOR),
                    USub("-", FACTOR)
                );
                group_if!(prec, {
                    self.p(op)?;
                    self.unparse_expr(operand, prec)?;
                })
            }
            ast::Expr::Lambda(ast::ExprLambda {
                parameters,
                body,
                node_index: _,
                range: _range,
                ..
            }) => {
                group_if!(precedence::TEST, {
                    self.p("lambda")?;
                    if let Some(parameters) = parameters {
                        self.p_if(
                            !parameters.posonlyargs.is_empty() || !parameters.args.is_empty(),
                            " ",
                        )?;
                        self.unparse_arguments(parameters)?;
                    }
                    self.p(": ")?;
                    self.unparse_expr(body, precedence::TEST)?;
                })
            }
            ast::Expr::If(ast::ExprIf {
                test,
                body,
                orelse,
                node_index: _,
                range: _range,
                ..
            }) => {
                group_if!(precedence::TEST, {
                    self.unparse_expr(body, precedence::TEST + 1)?;
                    self.p(" if ")?;
                    self.unparse_expr(test, precedence::TEST + 1)?;
                    self.p(" else ")?;
                    self.unparse_expr(orelse, precedence::TEST)?;
                })
            }
            ast::Expr::Dict(ast::ExprDict {
                items,
                node_index: _,
                range: _range,
                ..
            }) => {
                self.p("{")?;
                let mut first = true;
                for item in items {
                    self.p_delim(&mut first, ", ")?;
                    if let Some(key) = &item.key {
                        self.unparse_expr(key, precedence::TEST)?;
                        self.p(": ")?;
                        self.unparse_expr(&item.value, precedence::TEST)?;
                    } else {
                        self.p("**")?;
                        self.unparse_expr(&item.value, precedence::EXPR)?;
                    }
                }
                self.p("}")?;
            }
            ast::Expr::Set(ast::ExprSet {
                elts,
                node_index: _,
                range: _range,
                ..
            }) => {
                self.p("{")?;
                let mut first = true;
                for v in elts {
                    self.p_delim(&mut first, ", ")?;
                    self.unparse_expr(v, precedence::TEST)?;
                }
                self.p("}")?;
            }
            ast::Expr::ListComp(ast::ExprListComp {
                elt,
                generators,
                node_index: _,
                range: _range,
                ..
            }) => {
                self.p("[")?;
                self.unparse_expr(elt, precedence::TEST)?;
                self.unparse_comp(generators)?;
                self.p("]")?;
            }
            ast::Expr::SetComp(ast::ExprSetComp {
                elt,
                generators,
                node_index: _,
                range: _range,
                ..
            }) => {
                self.p("{")?;
                self.unparse_expr(elt, precedence::TEST)?;
                self.unparse_comp(generators)?;
                self.p("}")?;
            }
            ast::Expr::DictComp(ast::ExprDictComp {
                key,
                value,
                generators,
                node_index: _,
                range: _range,
                ..
            }) => {
                self.p("{")?;
                if let Some(key) = key {
                    self.unparse_expr(key, precedence::TEST)?;
                    self.p(": ")?;
                } else {
                    self.p("**")?;
                }
                self.unparse_expr(value, precedence::TEST)?;
                self.unparse_comp(generators)?;
                self.p("}")?;
            }
            ast::Expr::Generator(ast::ExprGenerator {
                parenthesized: _,
                elt,
                generators,
                node_index: _,
                range: _range,
                ..
            }) => {
                self.p("(")?;
                self.unparse_expr(elt, precedence::TEST)?;
                self.unparse_comp(generators)?;
                self.p(")")?;
            }
            ast::Expr::Await(ast::ExprAwait {
                value,
                node_index: _,
                range: _range,
                ..
            }) => {
                group_if!(precedence::AWAIT, {
                    self.p("await ")?;
                    self.unparse_expr(value, precedence::ATOM)?;
                })
            }
            ast::Expr::Yield(ast::ExprYield {
                value,
                node_index: _,
                range: _range,
                ..
            }) => {
                if let Some(value) = value {
                    self.p("(yield ")?;
                    self.unparse_expr(value, precedence::TEST)?;
                    self.p(")")?;
                } else {
                    self.p("(yield)")?;
                }
            }
            ast::Expr::YieldFrom(ast::ExprYieldFrom {
                value,
                node_index: _,
                range: _range,
                ..
            }) => {
                self.p("(yield from ")?;
                self.unparse_expr(value, precedence::TEST)?;
                self.p(")")?;
            }
            ast::Expr::Compare(compare) => {
                group_if!(precedence::CMP, {
                    let new_lvl = precedence::CMP + 1;
                    self.unparse_expr(compare.first_operand(), new_lvl)?;
                    for (_, op, cmp) in compare.iter() {
                        self.p(" ")?;
                        self.p(op.as_str())?;
                        self.p(" ")?;
                        self.unparse_expr(cmp, new_lvl)?;
                    }
                })
            }
            ast::Expr::Call(ast::ExprCall {
                func,
                arguments: ast::Arguments { args, keywords, .. },
                node_index: _,
                range_start: _range_start,
                ..
            }) => {
                self.unparse_expr(func, precedence::ATOM)?;
                self.p("(")?;
                if let (
                    [
                        ast::Expr::Generator(ast::ExprGenerator {
                            elt,
                            generators,
                            node_index: _,
                            range: _range,
                            ..
                        }),
                    ],
                    [],
                ) = (&**args, &**keywords)
                {
                    // make sure a single genexpr doesn't get double parens
                    self.unparse_expr(elt, precedence::TEST)?;
                    self.unparse_comp(generators)?;
                } else {
                    let mut first = true;
                    for arg in args {
                        self.p_delim(&mut first, ", ")?;
                        self.unparse_expr(arg, precedence::TEST)?;
                    }
                    for kw in keywords {
                        self.p_delim(&mut first, ", ")?;
                        if let Some(arg) = &kw.arg {
                            self.p_id(arg)?;
                            self.p("=")?;
                        } else {
                            self.p("**")?;
                        }
                        self.unparse_expr(&kw.value, precedence::TEST)?;
                    }
                }
                self.p(")")?;
            }
            ast::Expr::FString(fstring) => self.unparse_fstring(fstring)?,
            ast::Expr::TString(tstring) => self.unparse_tstring(tstring)?,
            ast::Expr::StringLiteral(ast::ExprStringLiteral { value, .. }) => {
                if value.iter().next().is_some_and(|part| {
                    crate::string_literal_ast_prefix(self.source, part).is_unicode()
                }) {
                    self.p("u")?
                }
                let decoded = value.to_str();
                let original;
                let decoded = if decoded.contains(char::REPLACEMENT_CHARACTER) {
                    // CPython append_ast_constant uses the original Unicode
                    // object. Recover lone surrogates before taking its repr.
                    original = crate::string_literal_value(self.source, value);
                    &*original
                } else {
                    decoded.as_ref()
                };
                UnicodeEscape::new_repr(decoded)
                    .str_repr()
                    .write(self.out)?
            }
            ast::Expr::BytesLiteral(ast::ExprBytesLiteral { value, .. }) => {
                AsciiEscape::new_repr(&value.bytes().collect::<Vec<_>>())
                    .bytes_repr()
                    .write(self.out)?
            }
            ast::Expr::NumberLiteral(ast::ExprNumberLiteral { value, .. }) => match value {
                ast::Number::Int(int) => write!(self.out, "{int}")?,
                &ast::Number::Float(fp) => self.unparse_float(fp, true)?,
                &ast::Number::Complex { real, imag } => self.unparse_complex(real, imag, true)?,
            },
            ast::Expr::Constant(ast::ExprConstant {
                value, node_index, ..
            }) => {
                if matches!(value, ast::ConstantValue::Ellipsis) {
                    self.p("...")?;
                } else {
                    if let Some(kind) = self
                        .locations
                        .and_then(|locations| locations.constant_kind(node_index.load().as_u32()?))
                    {
                        match kind {
                            AstConstantKind::Text(text) => self.out.push_wtf8(text),
                            AstConstantKind::Bytes(bytes) => {
                                AsciiEscape::new_repr(bytes).bytes_repr().write(self.out)?;
                            }
                        }
                    }
                    let original = self
                        .locations
                        .and_then(|locations| locations.wtf8_constant(node_index.load().as_u32()?));
                    self.unparse_constant_value(value, original, true)?;
                }
            }
            ast::Expr::BooleanLiteral(ast::ExprBooleanLiteral { value, .. }) => {
                self.p(if *value { "True" } else { "False" })?
            }
            ast::Expr::NoneLiteral(ast::ExprNoneLiteral { .. }) => self.p("None")?,
            ast::Expr::EllipsisLiteral(ast::ExprEllipsisLiteral { .. }) => self.p("...")?,
            ast::Expr::Attribute(ast::ExprAttribute { value, attr, .. }) => {
                self.unparse_expr(value, precedence::ATOM)?;
                let period = if matches!(
                    value.as_ref(),
                    ast::Expr::NumberLiteral(ast::ExprNumberLiteral {
                        value: ast::Number::Int(_),
                        ..
                    }) | ast::Expr::Constant(ast::ExprConstant {
                        value: ast::ConstantValue::Integer(_),
                        ..
                    })
                ) {
                    " ."
                } else {
                    "."
                };
                self.p(period)?;
                self.p_id(attr)?;
            }
            ast::Expr::Subscript(ast::ExprSubscript { value, slice, .. }) => {
                self.unparse_expr(value, precedence::ATOM)?;
                let lvl = precedence::TUPLE;
                self.p("[")?;
                self.unparse_expr(slice, lvl)?;
                self.p("]")?;
            }
            ast::Expr::Starred(ast::ExprStarred { value, .. }) => {
                self.p("*")?;
                self.unparse_expr(value, precedence::EXPR)?;
            }
            ast::Expr::Name(ast::ExprName { id, .. }) => self.p(id.as_str())?,
            ast::Expr::List(ast::ExprList { elts, .. }) => {
                self.p("[")?;
                let mut first = true;
                for elt in elts {
                    self.p_delim(&mut first, ", ")?;
                    self.unparse_expr(elt, precedence::TEST)?;
                }
                self.p("]")?;
            }
            ast::Expr::Tuple(ast::ExprTuple { elts, .. }) => {
                if elts.is_empty() {
                    self.p("()")?;
                } else {
                    group_if!(precedence::TUPLE, {
                        let mut first = true;
                        for elt in elts {
                            self.p_delim(&mut first, ", ")?;
                            self.unparse_expr(elt, precedence::TEST)?;
                        }
                        self.p_if(elts.len() == 1, ",")?;
                    })
                }
            }
            ast::Expr::Slice(ast::ExprSlice {
                lower,
                upper,
                step,
                node_index: _,
                range: _range,
                ..
            }) => {
                if let Some(lower) = lower {
                    self.unparse_expr(lower, precedence::TEST)?;
                }
                self.p(":")?;
                if let Some(upper) = upper {
                    self.unparse_expr(upper, precedence::TEST)?;
                }
                if let Some(step) = step {
                    self.p(":")?;
                    self.unparse_expr(step, precedence::TEST)?;
                }
            }
            ast::Expr::IpyEscapeCommand(_) => {}
        }
        Ok(())
    }

    fn unparse_arguments(&mut self, args: &ast::Parameters) -> fmt::Result {
        let mut first = true;
        for (i, arg) in args.posonlyargs.iter().chain(&args.args).enumerate() {
            self.p_delim(&mut first, ", ")?;
            self.unparse_function_arg(arg)?;
            self.p_if(i + 1 == args.posonlyargs.len(), ", /")?;
        }
        if args.vararg.is_some() || !args.kwonlyargs.is_empty() {
            self.p_delim(&mut first, ", ")?;
            self.p("*")?;
        }
        if let Some(vararg) = &args.vararg {
            self.unparse_arg(vararg)?;
        }
        for kwarg in &args.kwonlyargs {
            self.p_delim(&mut first, ", ")?;
            self.unparse_function_arg(kwarg)?;
        }
        if let Some(kwarg) = &args.kwarg {
            self.p_delim(&mut first, ", ")?;
            self.p("**")?;
            self.unparse_arg(kwarg)?;
        }
        Ok(())
    }
    fn unparse_function_arg(&mut self, arg: &ast::ParameterWithDefault) -> fmt::Result {
        self.unparse_arg(&arg.parameter)?;
        if let Some(default) = &arg.default {
            self.p("=")?;
            self.unparse_expr(default, precedence::TEST)?;
        }
        Ok(())
    }

    fn unparse_arg(&mut self, arg: &ast::Parameter) -> fmt::Result {
        self.p_id(&arg.name)?;
        if let Some(ann) = &arg.annotation {
            self.p(": ")?;
            self.unparse_expr(ann, precedence::TEST)?;
        }
        Ok(())
    }

    fn unparse_comp(&mut self, generators: &[ast::Comprehension]) -> fmt::Result {
        for comp in generators {
            self.p(if comp.is_async {
                " async for "
            } else {
                " for "
            })?;
            self.unparse_expr(&comp.target, precedence::TUPLE)?;
            self.p(" in ")?;
            self.unparse_expr(&comp.iter, precedence::TEST + 1)?;
            for cond in &comp.ifs {
                self.p(" if ")?;
                self.unparse_expr(cond, precedence::TEST + 1)?;
            }
        }
        Ok(())
    }

    fn unparse_fstring(&mut self, fstring: &ast::ExprFString) -> fmt::Result {
        self.p("f")?;
        let mut body = InterpolationBody::new(self.source, self.locations);
        body.joined_str(fstring);
        body.write_repr(self.out)
    }

    fn unparse_tstring(&mut self, template: &ast::ExprTString) -> fmt::Result {
        self.p("t")?;
        let mut body = InterpolationBody::new(self.source, self.locations);
        if let Some(values) = &template.runtime_template_str {
            for value in values {
                body.template_element(value);
            }
            return body.write_repr(self.out);
        }
        for tstring in &template.value {
            let flags = tstring.flags.into();
            for element in &tstring.elements {
                match element {
                    ast::InterpolatedStringElement::Literal(literal) => {
                        body.literal_element(literal, flags);
                    }
                    ast::InterpolatedStringElement::Interpolation(interpolation) => {
                        body.interpolation(interpolation, flags, true);
                    }
                }
            }
        }
        body.write_repr(self.out)
    }
}

// CPython builds the whole Unicode body before taking its repr. An ordinary
// Rust String would lose the original code points before that escaping step.
struct InterpolationBody<'a> {
    value: Wtf8Buf,
    source: &'a SourceFile,
    locations: Option<&'a AstLocations>,
}

impl<'a> InterpolationBody<'a> {
    fn new(source: &'a SourceFile, locations: Option<&'a AstLocations>) -> Self {
        Self {
            value: Wtf8Buf::new(),
            source,
            locations,
        }
    }

    fn write_repr(&self, out: &mut impl fmt::Write) -> fmt::Result {
        UnicodeEscape::new_repr(&self.value).str_repr().write(out)
    }

    fn literal(&mut self, text: &Wtf8) {
        let mut start = 0;
        for (index, byte) in text.as_bytes().iter().enumerate() {
            let escaped = match byte {
                b'{' => "{{",
                b'}' => "}}",
                _ => continue,
            };
            // ASCII braces always land on WTF-8 code point boundaries.
            self.value.push_wtf8(&text[start..index]);
            self.value.push_str(escaped);
            start = index + 1;
        }
        self.value.push_wtf8(&text[start..]);
    }

    fn joined_str(&mut self, fstring: &ast::ExprFString) {
        if let Some(values) = &fstring.runtime_joined_str {
            for value in values {
                self.joined_element(value, false);
            }
        } else {
            for part in &fstring.value {
                match part {
                    ast::FStringPartRef::Literal(literal) => {
                        if literal.value.contains(char::REPLACEMENT_CHARACTER) {
                            let value = string_literal_part_value(self.source, literal);
                            self.literal(&value);
                        } else {
                            self.literal(literal.value.as_ref().into());
                        }
                    }
                    ast::FStringPartRef::FString(fstring) => {
                        self.formatted_elements(&fstring.elements, fstring.flags.into());
                    }
                }
            }
        }
    }

    // The VM represents Python AST JoinedStr values separately from Ruff
    // source-token parts. A FormattedValue becomes a single raw field instead
    // of a nested f-string; a JoinedStr format spec supplies only its body.
    fn joined_element(&mut self, value: &ast::Expr, is_format_spec: bool) {
        match value {
            ast::Expr::Constant(ast::ExprConstant {
                value: ast::ConstantValue::Str(value),
                node_index,
                ..
            }) => {
                let text: &Wtf8 = match self
                    .locations
                    .and_then(|locations| locations.wtf8_constant(node_index.load().as_u32()?))
                {
                    Some(ConstantData::Str { value }) => value,
                    _ => value.as_ref().into(),
                };
                self.literal(text);
            }
            ast::Expr::FString(fstring)
                if fstring.runtime_joined_str.is_none() || is_format_spec =>
            {
                self.joined_str(fstring);
            }
            _ => Unparser::new(&mut self.value, self.source, self.locations)
                .unparse_expr(value, precedence::TEST)
                .expect("writing to a WTF-8 buffer is infallible"),
        }
    }

    // A Python AST Interpolation is stored as a single t-string element.
    fn template_element(&mut self, value: &ast::Expr) {
        if let ast::Expr::TString(template) = value
            && let [tstring] = template.value.as_slice()
        {
            let mut elements = tstring.elements.iter();
            if let Some(ast::InterpolatedStringElement::Interpolation(interpolation)) =
                elements.next()
                && elements.next().is_none()
                && interpolation.runtime_str.is_some()
            {
                self.interpolation(interpolation, tstring.flags.into(), true);
                return;
            }
        }
        self.joined_element(value, false);
    }

    fn literal_element(
        &mut self,
        literal: &ast::InterpolatedStringLiteralElement,
        flags: ast::AnyStringFlags,
    ) {
        if literal.value.contains(char::REPLACEMENT_CHARACTER) {
            let value = interpolated_string_literal_value(self.source, literal, flags);
            self.literal(&value);
        } else {
            self.literal(literal.value.as_ref().into());
        }
    }

    fn formatted_elements(
        &mut self,
        elements: &[ast::InterpolatedStringElement],
        flags: ast::AnyStringFlags,
    ) {
        for element in elements {
            match element {
                ast::InterpolatedStringElement::Literal(literal) => {
                    self.literal_element(literal, flags);
                }
                ast::InterpolatedStringElement::Interpolation(interpolation) => {
                    self.interpolation(interpolation, flags, false);
                }
            }
        }
    }

    fn interpolation(
        &mut self,
        interpolation: &ast::InterpolatedElement,
        flags: ast::AnyStringFlags,
        template: bool,
    ) {
        use alloc::borrow::Cow;
        let mut conversion = interpolation.conversion;
        let spec = interpolation.format_spec.as_deref();
        if let Some(debug_text) = &interpolation.debug_text {
            let (text, _) =
                interpolation_debug_text(self.source, debug_text, interpolation.expression.range());
            self.literal(text.as_str().into());
            if conversion == ast::ConversionFlag::None && spec.is_none() {
                conversion = ast::ConversionFlag::Repr;
            }
        }

        // CPython formats FormattedValue.value, but preserves Interpolation.str.
        let expression = if template {
            match &interpolation.runtime_str {
                Some(ast::ConstantValue::Str(value)) => Some(Cow::Borrowed(value.as_ref())),
                _ => interpolation_expression_text(self.source, interpolation).map(Cow::Owned),
            }
        } else {
            None
        };

        let original = if template {
            self.locations.and_then(|locations| {
                locations.wtf8_constant(interpolation.node_index.load().as_u32()?)
            })
        } else {
            None
        };
        let mut rendered;
        let expression: &Wtf8 = if let Some(ConstantData::Str { value }) = original {
            value
        } else if let Some(expression) = &expression {
            expression.as_ref().into()
        } else {
            rendered = Wtf8Buf::new();
            Unparser::new(&mut rendered, self.source, self.locations)
                .unparse_expr(&interpolation.expression, precedence::TEST + 1)
                .expect("writing to a WTF-8 buffer is infallible");
            &rendered
        };

        self.value
            .push_str(if expression.as_bytes().starts_with(b"{") {
                "{ "
            } else {
                "{"
            });
        self.value.push_wtf8(expression);
        if conversion != ast::ConversionFlag::None {
            self.value.push_char('!');
            self.value.push_char(conversion as u8 as char);
        }
        let runtime_spec = if template {
            interpolation.runtime_interpolation_format_spec.as_deref()
        } else {
            interpolation.runtime_formatted_value_format_spec.as_deref()
        };
        if let Some(runtime_spec) = runtime_spec {
            self.value.push_char(':');
            self.joined_element(runtime_spec, true);
        } else if let Some(spec) = spec {
            self.value.push_char(':');
            // A format spec uses FormattedValue children even for templates.
            self.formatted_elements(&spec.elements, flags);
        }
        self.value.push_char('}');
    }
}

pub(crate) struct UnparseExpr<'a> {
    expr: &'a ast::Expr,
    source: &'a SourceFile,
}

impl<'a> UnparseExpr<'a> {
    pub(crate) const fn new(expr: &'a ast::Expr, source: &'a SourceFile) -> Self {
        Self { expr, source }
    }

    pub(crate) fn to_wtf8(&self, locations: Option<&AstLocations>) -> Wtf8Buf {
        let mut out = Wtf8Buf::new();
        Unparser::new(&mut out, self.source, locations)
            .unparse_expr(self.expr, precedence::TEST)
            .expect("writing to a WTF-8 buffer is infallible");
        out
    }
}

impl fmt::Display for UnparseExpr<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_wtf8(None).to_string_lossy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotation_ast_constant_preserves_surrogates() {
        use rustpython_compiler_core::SourceFileBuilder;
        use rustpython_wtf8::CodePoint;

        let mut surrogate = Wtf8Buf::new();
        surrogate.push(CodePoint::from_u32(0xd800).unwrap());
        let string = ConstantData::Str { value: surrogate };
        let original = ConstantData::Tuple {
            elements: vec![
                string.clone(),
                ConstantData::Frozenset {
                    elements: vec![ConstantData::Tuple {
                        elements: vec![
                            string,
                            ConstantData::Float {
                                value: f64::INFINITY,
                            },
                        ],
                    }],
                },
                ConstantData::Float {
                    value: f64::NEG_INFINITY,
                },
            ],
        };
        let source = SourceFileBuilder::new("annotation.py", "").finish();
        let mut locations = AstLocations::default();
        let id = locations.allocate(None).unwrap();
        locations.set_wtf8_constant(id, original.clone());
        let node_index = ast::AtomicNodeIndex::NONE;
        node_index.set(ast::NodeIndex::from(id));
        let expr = ast::Expr::Constant(ast::ExprConstant {
            node_index,
            range: Default::default(),
            value: crate::constant_data_to_ast_constant_value(original),
            kind: None,
            invalid_type: None,
        });
        assert_eq!(
            UnparseExpr::new(&expr, &source)
                .to_wtf8(Some(&locations))
                .as_bytes(),
            br"('\ud800', frozenset({('\ud800', inf)}), -1e309)"
        );
    }

    #[test]
    fn annotation_ast_constants_follow_cpython_repr_boundaries() {
        use crate::compile::{AstInput, CompileOpts, compile_ast_with_syntax_warning_handler};
        use ast::ConstantValue::{Complex, Ellipsis, Float, Frozenset, Tuple};
        use rustpython_compiler_core::{Mode, SourceFileBuilder, bytecode::ConstantData};

        let text = "from __future__ import annotations\nx: placeholder\n";
        let source = SourceFileBuilder::new("annotation.py", text).finish();
        let inf = f64::INFINITY;
        for (value, expected) in [
            (Float(inf), "1e309"),
            (Float(-inf), "-1e309"),
            (Float(-0.0), "-0.0"),
            (Float(f64::NAN), "nan"),
            (Ellipsis, "..."),
            (Tuple(vec![Ellipsis, Float(-inf)]), "(Ellipsis, -1e309)"),
            (Frozenset(vec![Float(-inf)]), "frozenset({-inf})"),
            (
                Tuple(vec![Frozenset(vec![Tuple(vec![
                    Ellipsis,
                    Complex {
                        real: -inf,
                        imag: inf,
                    },
                ])])]),
                "(frozenset({(Ellipsis, (-inf+infj))}),)",
            ),
        ] {
            let expr = ast::Expr::Constant(ast::ExprConstant {
                node_index: ast::AtomicNodeIndex::NONE,
                range: Default::default(),
                value,
                kind: None,
                invalid_type: None,
            });
            assert_eq!(UnparseExpr::new(&expr, &source).to_string(), expected);

            let mut syntax =
                ruff_python_parser::parse(text, ruff_python_parser::Mode::Module.into())
                    .unwrap()
                    .into_syntax();
            let ast::Mod::Module(module) = &mut syntax else {
                unreachable!();
            };
            let ast::Stmt::AnnAssign(stmt) = &mut module.body[1] else {
                unreachable!();
            };
            *stmt.annotation = expr;
            let code = compile_ast_with_syntax_warning_handler(
                AstInput {
                    ast: syntax,
                    source_file: source.clone(),
                    locations: None,
                },
                Mode::Exec,
                CompileOpts::default(),
                None,
            )
            .unwrap();
            assert!(
                code.constants.iter().any(|constant| matches!(
                    constant,
                    ConstantData::Str { value } if value.as_bytes() == expected.as_bytes()
                )),
                "missing annotation constant {expected:?}"
            );
        }
    }
}
