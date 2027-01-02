import ast
import copy

print(ast)

source = """
def foo():
    print('bar')
    pass
"""
n = ast.parse(source)
print(n)
print(n.body)
print(n.body[0].name)
assert n.body[0].name == "foo"
foo = n.body[0]
assert foo.lineno == 2
print(foo.body)
assert len(foo.body) == 2
print(foo.body[0])
print(foo.body[0].value.func.id)
assert foo.body[0].value.func.id == "print"
assert foo.body[0].lineno == 3
assert foo.body[1].lineno == 4

n = ast.parse("3 < 4 > 5\n")
assert n.body[0].value.left.value == 3
assert "Lt" in str(n.body[0].value.ops[0])
assert "Gt" in str(n.body[0].value.ops[1])
assert n.body[0].value.comparators[0].value == 4
assert n.body[0].value.comparators[1].value == 5


n = ast.parse("from ... import a\n")
print(n)
i = n.body[0]
assert i.level == 3
assert i.module is None
assert i.names[0].name == "a"
assert i.names[0].asname is None


# Regression: parsed AST identifier fields are interned, matching CPython.
name_literal = "x"
name = ast.parse("x").body[0].value
assert name.id is name_literal

name.extra = object()
replacement = copy.replace(name)
assert replacement.id is name.id
assert replacement.ctx is name.ctx
assert not hasattr(replacement, "extra")

function_name = "f"
function = ast.parse("def f(): pass").body[0]
assert function.name is function_name

async_function = ast.parse("async def f(): pass").body[0]
assert async_function.name is function_name


# Regression test for issue #4862:
# A cyclic AST fed to compile() used to overflow the Rust stack and SIGSEGV.
# After the fix, the recursion guard in ast_from_object raises RecursionError,
# matching CPython's behavior. Covers both Box<T> descents (UnaryOp, BinOp,
# Call, Attribute) and Vec<T> descents (List, Tuple).
import warnings


def _cyclic_cases():
    # Box<Expr> descents
    u = ast.UnaryOp(op=ast.Not(), operand=None, lineno=0, col_offset=0)
    u.operand = u
    yield "UnaryOp", u

    b = ast.BinOp(
        op=ast.Add(),
        left=None,
        right=ast.Constant(value=0, lineno=0, col_offset=0),
        lineno=0,
        col_offset=0,
    )
    b.left = b
    yield "BinOp", b

    c = ast.Call(func=None, args=[], keywords=[], lineno=0, col_offset=0)
    c.func = c
    yield "Call", c

    a = ast.Attribute(value=None, attr="x", ctx=ast.Load(), lineno=0, col_offset=0)
    a.value = a
    yield "Attribute", a

    # Vec<Expr> descents
    lst = ast.List(ctx=ast.Load(), lineno=0, col_offset=0)
    lst.elts = [lst]
    yield "List", lst

    tup = ast.Tuple(ctx=ast.Load(), lineno=0, col_offset=0)
    tup.elts = [tup]
    yield "Tuple", tup


with warnings.catch_warnings():
    warnings.simplefilter("ignore")
    for name, node in _cyclic_cases():
        try:
            compile(ast.Expression(node), "<cyclic>", "eval")
            raise AssertionError(f"cyclic {name} should raise RecursionError")
        except RecursionError:
            pass  # expected; matches CPython


# Python 3.15 rejects omitted required fields and unknown constructor keywords.
from testutils import assert_raises

with assert_raises(TypeError) as exc:
    ast.Name()
assert (
    str(exc.exception)
    == "ast.Name.__init__ missing 1 required positional argument: 'id'"
)

with assert_raises(TypeError) as exc:
    ast.BinOp()
assert str(exc.exception) == (
    "ast.BinOp.__init__ missing 3 required positional arguments: 'left', 'op', and 'right'"
)

with assert_raises(TypeError) as exc:
    ast.BinOp(op=ast.Add())
assert str(exc.exception) == (
    "ast.BinOp.__init__ missing 2 required positional arguments: 'left' and 'right'"
)

with assert_raises(TypeError) as exc:
    ast.Name(id="x", extra=True)
assert (
    str(exc.exception) == "ast.Name.__init__ got an unexpected keyword argument 'extra'"
)

with assert_raises(TypeError) as exc:
    ast.Name("x", id="y")
assert str(exc.exception) == "ast.Name got multiple values for argument 'id'"

# Constructor defaults and explicit placeholders still work.
assert ast.Name("x").ctx is ast.Name("y").ctx
assert isinstance(ast.Name("x").ctx, ast.Load)
assert ast.FunctionDef(name="f", args=ast.arguments()).returns is None
assert ast.Module().body == []
assert ast.Module().body is not ast.Module().body
assert ast.BinOp(left=None, op=None, right=None).left is None


class FieldsWithoutTypes(ast.AST):
    _fields = ("value",)


assert not hasattr(FieldsWithoutTypes(), "value")
assert FieldsWithoutTypes(value=1).value == 1


class IncompleteFieldTypes(ast.AST):
    _fields = ("value",)
    _field_types = {}


with assert_raises(TypeError) as exc:
    IncompleteFieldTypes()
assert (
    str(exc.exception)
    == "Field 'value' is missing from IncompleteFieldTypes._field_types"
)


for key in ("a'b", "line\nbreak"):
    with assert_raises(TypeError) as exc:
        ast.Name(id="x", **{key: 1})
    assert str(exc.exception) == (
        f"ast.Name.__init__ got an unexpected keyword argument {key!r}"
    )


# Explicit AST positions must survive normalized Rust navigation ranges.
import dis


def store_positions(tree):
    code = compile(tree, "<ast-columns>", "exec").co_consts[0]
    return [
        tuple(instruction.positions)
        for instruction in dis.get_instructions(code)
        if instruction.opname == "STORE_FAST"
    ]


# These two nodes have the same normalized navigation range but different
# semantic columns. Position metadata must therefore use node identity.
tree = ast.parse("def f():\n x = 1\n y = 2\n")
first, second = tree.body[0].body
for statement in (first, second):
    for node in ast.walk(statement):
        if hasattr(node, "lineno"):
            node.lineno = node.end_lineno = 2
first.targets[0].col_offset = first.targets[0].end_col_offset = 0
second.targets[0].col_offset = second.targets[0].end_col_offset = -1
assert store_positions(tree) == [(2, 2, 0, 0), (2, 2, None, None)]

# A zero-line return and a line-one constant can have the same normalized
# line but must still receive the separate statement position in codegen.
for statement_line, value_line in ((0, 1), (1, 0)):
    tree = ast.parse("def f(): return 10")
    statement = tree.body[0].body[0]
    statement.lineno = statement.end_lineno = statement_line
    statement.value.lineno = statement.value.end_lineno = value_line
    code = compile(tree, "<ast-return-lines>", "exec").co_consts[0]
    ret = next(
        ins for ins in dis.get_instructions(code) if ins.opname == "RETURN_VALUE"
    )
    assert tuple(ret.positions) == (
        statement_line,
        statement_line,
        statement.col_offset,
        statement.end_col_offset,
    )


def check_ast_string_field_diagnostic():
    class Text(str):
        pass

    class Data(bytes):
        pass

    sources = (
        ("x = 1", lambda tree: tree.body[0], "type_comment"),
        ("def f(x): pass", lambda tree: tree.body[0].args.args[0], "type_comment"),
        ("pass # type: ignore[tag]", lambda tree: tree.type_ignores[0], "tag"),
    )
    for source, get_node, field in sources:
        tree = ast.parse(source, type_comments=True)
        value = bytes((0xFC, 0xFD))
        setattr(get_node(tree), field, value)
        out = compile(tree, "<ast-string-field>", "exec", ast.PyCF_ONLY_AST)
        assert getattr(get_node(out), field) is value
        for value in (Text("tag"), Data(b"tag"), 42):
            tree = ast.parse(source, type_comments=True)
            setattr(get_node(tree), field, value)
            try:
                compile(tree, "<ast-string-field>", "exec", ast.PyCF_ONLY_AST)
            except TypeError as exc:
                assert str(exc) == "AST string must be of type str"
            else:
                raise AssertionError("expected a TypeError for the AST string field")


check_ast_string_field_diagnostic()


def set_location(node, line, col, end_col):
    node.lineno = node.end_lineno = line
    node.col_offset = col
    node.end_col_offset = end_col
    return node


# Interpolation.str is an ASDL constant even though a parser supplies a string.
# An AST round trip retains the original objects, including at equal locations.
def check_interpolation_objects():
    class StringSubclass(str):
        pass

    for flags in (ast.PyCF_ONLY_AST, ast.PyCF_OPTIMIZED_AST):
        tree = ast.parse('t"{a!r:>3}{b}{c!s}"', mode="eval")
        parts = [n for n in tree.body.values if isinstance(n, ast.Interpolation)]
        original_objects = (object(), StringSubclass("expression"), None)
        for part, original in zip(parts, original_objects, strict=True):
            part.str = original
            set_location(part, 1, 0, 1)
        result = compile(tree, "<interpolation>", "eval", flags=flags)
        output_parts = [
            n for n in result.body.values if isinstance(n, ast.Interpolation)
        ]
        for part, original in zip(output_parts, original_objects, strict=True):
            assert part.str is original
        assert output_parts[0].format_spec.values[0].value == ">3"
        assert [n.conversion for n in output_parts] == [ord("r"), -1, ord("s")]


check_interpolation_objects()


# Outbound conversion must not merge or drop explicitly supplied literal nodes.
values = [set_location(ast.Constant(value=s), 1, -1, -1) for s in ("a", "", "b")]
joined = set_location(ast.JoinedStr(values=values), 1, 0, 8)
result = compile(
    ast.Expression(body=joined),
    "<locations>",
    "eval",
    ast.PyCF_ONLY_AST | ast.PyCF_OPTIMIZED_AST,
    optimize=0,
)
assert [node.value for node in result.body.values] == ["a", "", "b"]
assert all(node.col_offset == node.end_col_offset == -1 for node in result.body.values)

# The replacement Pass derives from the statement, not its string value.
tree = ast.parse('def f():\n    "doc"\n')
set_location(tree.body[0].body[0], 2, -1, -1)
set_location(tree.body[0].body[0].value, 2, 4, 9)
result = compile(
    tree, "<locations>", "exec", ast.PyCF_ONLY_AST | ast.PyCF_OPTIMIZED_AST, optimize=2
)
replacement = result.body[0].body[0]
assert isinstance(replacement, ast.Pass)
assert (
    replacement.lineno,
    replacement.end_lineno,
    replacement.col_offset,
    replacement.end_col_offset,
) == (2, 2, -1, 3)

# The optimizer's generated format spec is an artificial Constant; the argument
# and the outer expression retain their own distinct source locations.
tree = ast.parse("'%3s' % (value,)", mode="eval")
set_location(tree.body, 1, -1, -1)
set_location(tree.body.right.elts[0], 1, 8, 13)
result = compile(
    tree, "<locations>", "eval", ast.PyCF_ONLY_AST | ast.PyCF_OPTIMIZED_AST, optimize=0
)
formatted = result.body.values[0]
assert (result.body.col_offset, result.body.end_col_offset) == (-1, -1)
assert (formatted.col_offset, formatted.end_col_offset) == (8, 13)
assert isinstance(formatted.format_spec, ast.Constant)
assert formatted.format_spec.value == ">3"
spec = formatted.format_spec
assert (spec.lineno, spec.end_lineno, spec.col_offset, spec.end_col_offset) == (
    -1,
    -1,
    -1,
    -1,
)

# Text parsing must run the same preprocessing as AST input, without
# changing how raw Ruff string parts are normalized on ordinary f-strings.
source = "'left %8s %% %.0r right' % (first, second)"
flags = ast.PyCF_OPTIMIZED_AST
for mode in ("eval", "exec", "single"):
    parsed = compile(source, "<format>", mode, flags, optimize=0)
    from_ast = compile(
        ast.parse(source, mode=mode), "<format>", mode, flags, optimize=0
    )
    assert ast.dump(parsed, include_attributes=True) == ast.dump(
        from_ast, include_attributes=True
    )
    expr = parsed.body if mode == "eval" else parsed.body[0].value
    assert isinstance(expr, ast.JoinedStr)
    assert [lit.value for lit in expr.values[::2]] == ["left ", " % ", " right"]
    assert [item.format_spec.value for item in expr.values[1::2]] == [">8", ".0"]
    for literal in expr.values[::2] + [item.format_spec for item in expr.values[1::2]]:
        assert isinstance(literal, ast.Constant)
        assert (
            literal.lineno,
            literal.end_lineno,
            literal.col_offset,
            literal.end_col_offset,
        ) == (-1, -1, -1, -1)
    plain = compile(source, "<format>", mode, ast.PyCF_ONLY_AST, optimize=0)
    assert isinstance(plain.body if mode == "eval" else plain.body[0].value, ast.BinOp)

# A Python-created integer receiver must not become a floating-point token
# when an attribute expression is emitted as a postponed annotation.
for receiver, expected in (
    (1, "1 .real"),
    (-1, "-1 .real"),
    (0, "0 .real"),
    (True, "True.real"),
    (1.0, "1.0.real"),
    (1j, "1j.real"),
):
    tree = ast.parse("from __future__ import annotations\nx: placeholder.real")
    annotation = tree.body[1].annotation
    annotation.value = ast.copy_location(ast.Constant(receiver), annotation.value)
    namespace = {}
    exec(compile(tree, "<ast attribute>", "exec"), namespace)
    annotation_text = namespace["__annotations__"]["x"]
    assert annotation_text == expected
    assert eval(annotation_text) == receiver.real


# CPython retains the original Unicode value of an AST Constant. The Ruff
# representation must not make a lone surrogate equal to U+FFFD.
for surrogate_value in (
    "\ud800",
    ("\ud800", "\ufffd"),
    frozenset(("\udfff", "\ufffd")),
    (frozenset(("\ud800", "\ufffd")),),
):
    tree = ast.fix_missing_locations(ast.Expression(ast.Constant(surrogate_value)))
    for optimization in (0, 1, 2):
        assert (
            eval(compile(tree, "<surrogate>", "eval", optimize=optimization))
            == surrogate_value
        )

surrogate_format = ast.parse(r"'\ud800%s' % ('tail',)", mode="eval")
assert (
    eval(compile(surrogate_format, "<surrogate>", "eval", optimize=1)) == "\ud800tail"
)

mapping_tree = ast.parse("match subject:\n    case {'a': x, 'b': y}: result = x, y")
mapping = mapping_tree.body[0].cases[0].pattern
mapping.keys[0].value = "\ud800"
mapping.keys[1].value = "\ufffd"
namespace = {"subject": {"\ud800": 3, "\ufffd": 5}}
exec(compile(mapping_tree, "<surrogate>", "exec"), namespace)
assert namespace["result"] == (3, 5)


usual = compile('f"a" f"b{value:>8}"', "<format>", "eval", flags, optimize=0).body
assert [type(item) for item in usual.values] == [ast.Constant, ast.FormattedValue]
assert usual.values[0].value == "ab"
assert isinstance(usual.values[1].format_spec, ast.JoinedStr)

# Parameter diagnostics preserve the complete ast.arg range through AST input,
# including annotations but excluding the * and ** prefixes.
for source, name, location in [
    ("def f(x, x): pass", "x", (1, 10, 1, 11)),
    ("def f(x: int, x: str): pass", "x", (1, 15, 1, 21)),
    ("def f(x, *, x): pass", "x", (1, 13, 1, 14)),
    ("def f(x, *x): pass", "x", (1, 11, 1, 12)),
    ("def f(x, **x): pass", "x", (1, 12, 1, 13)),
    ("class C:\n def f(__x,_C__x): pass", "_C__x", (2, 12, 2, 17)),
    ("def f(é, é): pass", "é", (1, 11, 1, 13)),
    ("lambda x,x: None", "x", (1, 10, 1, 11)),
]:
    for input_source in (source, ast.parse(source)):
        try:
            compile(input_source, "<parameter-locations>", "exec")
        except SyntaxError as error:
            assert error.msg == f"duplicate parameter '{name}' in function definition"
            assert (
                error.lineno,
                error.offset,
                error.end_lineno,
                error.end_offset,
            ) == location
        else:
            raise AssertionError("duplicate parameter accepted")

# Symbol-table and future-feature diagnostics store coordinates as attributes
# rather than a constructor tuple. In particular each absent coordinate is
# independent, and the line number itself remains signed.
for source, kind, index, message, changes in (
    (
        "from a import *",
        ast.ImportFrom,
        0,
        "lazy from ... import * is not allowed",
        {"is_lazy": 1},
    ),
    (
        "def f():\n import a",
        ast.Import,
        0,
        "lazy import not allowed inside functions",
        {"is_lazy": 1},
    ),
    (
        "def f():\n x=1\n global x",
        ast.Global,
        0,
        "name 'x' is assigned to before global declaration",
        {},
    ),
    ("def f():\n nonlocal x", ast.Nonlocal, 0, "no binding for nonlocal 'x' found", {}),
    (
        "nonlocal x",
        ast.Nonlocal,
        0,
        "nonlocal declaration not allowed at module level",
        {},
    ),
    (
        "def f():\n nonlocal x\n nonlocal x",
        ast.Nonlocal,
        0,
        "no binding for nonlocal 'x' found",
        {},
    ),
    ("__debug__=1", ast.Name, 0, "cannot assign to __debug__", {}),
    ("import a as __debug__", ast.alias, 0, "cannot assign to __debug__", {}),
    (
        "def f():\n from a import *",
        ast.alias,
        0,
        "import * only allowed at module level",
        {},
    ),
    (
        "def f(a,a): pass",
        ast.arg,
        1,
        "duplicate parameter 'a' in function definition",
        {},
    ),
    (
        "x=1\nfrom __future__ import annotations",
        ast.ImportFrom,
        0,
        "from __future__ imports must occur at the beginning of the file",
        {},
    ),
    (
        "from __future__ import annotations",
        ast.alias,
        0,
        "future feature not_a_feature is not defined",
        {"name": "not_a_feature"},
    ),
    (
        "from __future__ import annotations",
        ast.alias,
        0,
        "not a chance",
        {"name": "braces"},
    ),
    ("f(__debug__=1)", ast.keyword, 0, "cannot assign to __debug__", {}),
    ("def __debug__(): pass", ast.FunctionDef, 0, "cannot assign to __debug__", {}),
    ("class __debug__: pass", ast.ClassDef, 0, "cannot assign to __debug__", {}),
    (
        "async for x in y: pass",
        ast.AsyncFor,
        0,
        "'async for' outside async function",
        {},
    ),
    ("async with x: pass", ast.AsyncWith, 0, "'async with' outside async function", {}),
    ("await x", ast.Await, 0, "'await' outside function", {}),
    ("def f[T,T](): pass", ast.TypeVar, 1, "duplicate type parameter 'T'", {}),
    (
        "class C[__classdict__]: pass",
        ast.TypeVar,
        0,
        "reserved name '__classdict__' cannot be used for type parameter",
        {},
    ),
):
    for coords in (
        (0, 0, 0, 0),
        (0, 0, 1, 2),
        (-1, 0, -1, 0),
        (7, 2, 8, 4),
        (0, -1, 0, -1),
        (-1, -2, -1, -2),
    ):
        tree = ast.parse(source)
        node = [node for node in ast.walk(tree) if isinstance(node, kind)][index]
        for name, value in changes.items():
            setattr(node, name, value)
        node.lineno, node.col_offset, node.end_lineno, node.end_col_offset = coords
        line, col, end_line, end_col = coords
        # CPython compares future placement with its initial (-1, -1)
        # boundary; this earlier artificial coordinate is accepted.
        accepted = source == "x=1\nfrom __future__ import annotations" and coords == (
            -1,
            -2,
            -1,
            -2,
        )
        try:
            compile(tree, "<symtable AST>", "exec")
        except SyntaxError as error:
            assert not accepted, (source, coords, error)
            assert error.args == (message,), (source, error.args)
            assert (error.lineno, error.offset, error.end_lineno, error.end_offset) == (
                line,
                col + 1 if col >= -1 else None,
                end_line if end_line >= 0 else None,
                end_col + 1 if end_col >= -1 else None,
            ), (source, coords, error)
        else:
            assert accepted, (source, coords)


# Code generation diagnostics use the compiler's explicit AST coordinates,
# even if one node has moved independently of the rest of the source tree.
for source, indices, message in [
    (
        "f(x=1, x=2)",
        ("body", 0, "value", "keywords", 1),
        "keyword argument repeated: x",
    ),
    (
        "f(x=1, **kw, x=2)",
        ("body", 0, "value", "keywords", 2),
        "keyword argument repeated: x",
    ),
    (
        "match subject:\n case C(x=1, x=2): pass",
        ("body", 0, "cases", 0, "pattern", "kwd_patterns", 1),
        "attribute name repeated in class pattern: x",
    ),
    (
        "match subject:\n case {1: x, 1: y}: pass",
        ("body", 0, "cases", 0, "pattern"),
        "mapping pattern checks duplicate key (1)",
    ),
    (
        "match subject:\n case [*x, *y]: pass",
        ("body", 0, "cases", 0, "pattern"),
        "multiple starred names in sequence pattern",
    ),
    (
        "match subject:\n case (1 as x) | (2 as y): pass",
        ("body", 0, "cases", 0, "pattern"),
        "alternative patterns bind different names",
    ),
    (
        "match subject:\n case _ | 1: pass",
        ("body", 0, "cases", 0, "pattern", "patterns", 0),
        "wildcard makes remaining patterns unreachable",
    ),
    (
        "(*a, *b) = rhs",
        ("body", 0, "targets", 0),
        "multiple starred expressions in assignment",
    ),
    (
        "[*a, *b] = rhs",
        ("body", 0, "targets", 0),
        "multiple starred expressions in assignment",
    ),
    (
        "for (*a, *b) in rhs: pass",
        ("body", 0, "target"),
        "multiple starred expressions in assignment",
    ),
    (
        "(" + "a," * 256 + "*rest) = rhs",
        ("body", 0, "targets", 0),
        "too many expressions in star-unpacking assignment",
    ),
    (
        "*a = rhs",
        ("body", 0, "targets", 0),
        "starred assignment target must be in a list or tuple",
    ),
    ("x = *a", ("body", 0, "value"), "can't use starred expression here"),
    ("yield 1", ("body", 0, "value"), "'yield' outside function"),
    ("yield from seq", ("body", 0, "value"), "'yield from' outside function"),
    (
        "async def f():\n yield from seq",
        ("body", 0, "body", 0, "value"),
        "'yield from' inside async function",
    ),
    ("return 1", ("body", 0), "'return' outside function"),
    ("break", ("body", 0), "'break' outside loop"),
    ("continue", ("body", 0), "'continue' not properly in loop"),
    (
        "async def f():\n yield 1\n return 2",
        ("body", 0, "body", 1),
        "'return' with value in async generator",
    ),
    (
        "def f():\n try: pass\n except* ValueError: return 2",
        ("body", 0, "body", 0, "handlers", 0, "body", 0),
        "'break', 'continue' and 'return' cannot appear in an except* block",
    ),
]:
    for coords in ((41, 6, 42, 14), (0, 6, 0, 14), (-1, -1, -1, -1), (41, -1, 42, -1)):
        tree = node = ast.parse(source)
        for key in indices:
            node = node[key] if isinstance(key, int) else getattr(node, key)
        node.lineno, node.col_offset, node.end_lineno, node.end_col_offset = coords
        line, col, end_line, end_col = coords
        try:
            compile(tree, "<modified AST>", "exec")
        except SyntaxError as error:
            assert error.msg == message, error
            assert error.args[1] == (
                "<modified AST>",
                line,
                col + 1,
                None,
                end_line,
                end_col + 1,
            ), error
        else:
            raise AssertionError(f"accepted invalid AST from {source!r}")

# Validate normalized identifiers before AST optimization, in source order,
# including function-type fragments and dotted import components.
for source, mode, constant in [
    ("if False:\n x = Truᵉ", "exec", "True"),
    ("(Truᵉ) -> int", "func_type", "True"),
    ("(int) -> Falſe", "func_type", "False"),
    ("import a.Nºne", "exec", "None"),
    ("@Truᵉ\ndef Falſe(): pass", "exec", "True"),
    ("{1: Truᵉ, Falſe: 2}", "eval", "True"),
    ("f(Truᵉ=1, *Falſe)", "eval", "True"),
]:
    for optimize in (0, 1, 2):
        try:
            ast.parse(source, mode=mode, optimize=optimize)
        except ValueError as error:
            assert (
                str(error) == f"identifier field can't represent '{constant}' constant"
            )
        else:
            raise AssertionError((source, mode, optimize))

# Grouping parentheses remain part of the default's parser span, and an
# earlier variadic default takes precedence over a later ordinary default.
for source, offset in [
    ("type X[**P=(int)] = int", 17),
    ("type X[**P=(((int)))]=int", 21),
    ("type X[*Ts=int,T=int] = int", 15),
]:
    try:
        ast.parse(source, feature_version=(3, 12))
    except SyntaxError as error:
        assert (
            error.msg
            == "Type parameter defaults are only supported in Python 3.13 and greater"
        )
        assert (error.lineno, error.offset, error.end_lineno, error.end_offset) == (
            1,
            offset,
            1,
            offset + 1,
        )
    else:
        raise AssertionError(source)


# The type grammar's version checks occur when its rule completes, rather
# than when the first token is seen. They cannot mask an earlier invalid
# starred parameter annotation.
for source, version, message, location in [
    (
        "def f(*args: *A and B): pass\ntype X = int",
        (3, 11),
        "invalid syntax",
        (1, 17, 1, 20),
    ),
    (
        "def f(*args: *A and B): pass\ndef g[T](): pass",
        (3, 11),
        "invalid syntax",
        (1, 17, 1, 20),
    ),
    (
        "type X = int\ndef f(*args: *A and B): pass",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (1, 13, 1, 14),
    ),
    (
        "type X = (\n int\n)\ndef f(*args: *A and B): pass",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (3, 2, 3, 3),
    ),
    (
        "type X = int; y=1\ndef f(*args: *A and B): pass",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (1, 13, 1, 14),
    ),
    (
        "def f[T](*args: *A[B] and C): pass",
        (3, 11),
        "Type parameter lists are only supported in Python 3.12 and greater",
        (1, 8, 1, 9),
    ),
    (
        "def f[T: A[B]](*args: *A and B): pass",
        (3, 11),
        "Type parameter lists are only supported in Python 3.12 and greater",
        (1, 14, 1, 15),
    ),
    (
        "def f[T=int](*args: *A and B): pass",
        (3, 11),
        "Type parameter defaults are only supported in Python 3.13 and greater",
        (1, 12, 1, 13),
    ),
    (
        "def f[T=int](*args: *A and B): pass",
        (3, 12),
        "Type parameter defaults are only supported in Python 3.13 and greater",
        (1, 12, 1, 13),
    ),
    ("def f[T](*args: *A[B] and C): pass", (3, 12), "invalid syntax", (1, 23, 1, 26)),
    (
        "def f[T = int  # comment\n](): pass",
        (3, 12),
        "Type parameter defaults are only supported in Python 3.13 and greater",
        (2, 1, 2, 2),
    ),
    (
        "class C[T = int  # comment\n]: pass",
        (3, 12),
        "Type parameter defaults are only supported in Python 3.13 and greater",
        (2, 1, 2, 2),
    ),
    (
        "type X[T = int  # comment\n] = T",
        (3, 12),
        "Type parameter defaults are only supported in Python 3.13 and greater",
        (2, 1, 2, 2),
    ),
    (
        "def f[T=int # comment\n # another\n , U=str](): pass",
        (3, 11),
        "Type parameter defaults are only supported in Python 3.13 and greater",
        (3, 2, 3, 3),
    ),
    (
        "type X = int\ntype Y = str",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (1, 13, 1, 14),
    ),
    (
        "type X[T=int] = int\ntype Y[U] = str",
        (3, 11),
        "Type parameter defaults are only supported in Python 3.13 and greater",
        (1, 13, 1, 14),
    ),
    (
        "type X[T=int] = int\ntype Y[U=str] = str",
        (3, 12),
        "Type parameter defaults are only supported in Python 3.13 and greater",
        (1, 13, 1, 14),
    ),
    (
        "type X = int\ntype Y = str\ndef f(*args: *A and B): pass",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (1, 13, 1, 14),
    ),
    (
        "type X = int\r\npass",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (1, 13, 1, 14),
    ),
    (
        "type X = int",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (1, 13, 1, 14),
    ),
    (
        "type X[T]=int",
        (3, 11),
        "Type parameter lists are only supported in Python 3.12 and greater",
        (1, 9, 1, 10),
    ),
    (
        "type X = int   \npass",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (1, 16, 1, 17),
    ),
    (
        "type X = int # foo\npass",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (1, 14, 1, 20),
    ),
    (
        "type X = int  ; pass",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (1, 15, 1, 16),
    ),
    (
        "type X = (\n  int\n)\npass",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (3, 2, 3, 3),
    ),
    (
        "type Æ = str\npass",
        (3, 11),
        "Type statement is only supported in Python 3.12 and greater",
        (1, 13, 1, 14),
    ),
    (
        "def f[T=int ](*args: *A and B): pass",
        (3, 12),
        "Type parameter defaults are only supported in Python 3.13 and greater",
        (1, 13, 1, 14),
    ),
]:
    try:
        ast.parse(source, feature_version=version)
    except SyntaxError as error:
        assert error.msg == message, (source, error.msg)
        assert (
            error.lineno,
            error.offset,
            error.end_lineno,
            error.end_offset,
        ) == location, (source, error)
    else:
        raise AssertionError(source)


def match_values(tree):
    value, mapping = tree.body[0].cases
    return value.pattern.value, mapping.pattern.keys[0]


# Match-only folding also runs at optimization level zero when an optimized AST
# is requested. Both a source parse and an AST-object input produce constants.
for pattern, expected in [
    ("-1", -1),
    ("-0", 0),
    ("-9223372036854775808", -(1 << 63)),
    ("-0x10000000000000001", -((1 << 64) + 1)),
    ("9223372036854775808+1j", complex(1 << 63, 1)),
    ("-9223372036854775808-1j", complex(-(1 << 63), -1)),
    ("0x10000000000000001+2j", complex((1 << 64) + 1, 2)),
    ("-0.0-0j", complex(-0.0, -0.0)),
    ("-0j", complex(-0.0, -0.0)),
]:
    source = (
        f"match subject:\n"
        f"    case {pattern}: matched = 'value'\n"
        f"    case {{{pattern}: _}}: matched = 'mapping'\n"
    )
    plain = compile(source, "<match>", "exec", ast.PyCF_ONLY_AST, optimize=0)

    assert all(isinstance(n, (ast.UnaryOp, ast.BinOp)) for n in match_values(plain))
    source_result = compile(
        source, "<match>", "exec", ast.PyCF_OPTIMIZED_AST, optimize=0
    )
    object_result = compile(
        plain, "<match>", "exec", ast.PyCF_OPTIMIZED_AST, optimize=0
    )
    for result in (source_result, object_result):
        for orig, folded in zip(match_values(plain), match_values(result), strict=True):
            assert isinstance(folded, ast.Constant)
            assert type(folded.value) is type(expected)
            if isinstance(expected, complex):
                assert folded.value.real.hex() == expected.real.hex()
                assert folded.value.imag.hex() == expected.imag.hex()
            else:
                assert folded.value == expected
            coords = ("lineno", "col_offset", "end_lineno", "end_col_offset")
            assert all(getattr(folded, k) == getattr(orig, k) for k in coords)
        for subject, matched in ((expected, "value"), ({expected: 0}, "mapping")):
            namespace = {"subject": subject}
            exec(compile(result, "<match>", "exec", optimize=0), namespace)
            assert namespace["matched"] == matched

# A Python integer too large to convert to double does not turn into infinity
# in the optimized AST. Only the preceding unary sign can be folded.
huge = "1" + "0" * 310
source = f"match subject:\n    case -{huge}+1j: pass\n"
plain = compile(source, "<match>", "exec", ast.PyCF_ONLY_AST, optimize=0)
for input_tree in (source, plain):
    result = compile(input_tree, "<match>", "exec", ast.PyCF_OPTIMIZED_AST, optimize=0)
    value = result.body[0].cases[0].pattern.value
    assert isinstance(value, ast.BinOp)
    assert isinstance(value.left, ast.Constant)
    assert value.left.value == -int(huge)

# A FormattedValue represented internally by a singleton f-string must not
# acquire a second JoinedStr on an optimized AST round trip.
for fstring_source in ("f'{value}'", "f'{value=}'", "'x' f'{value!r:>8}y'"):
    original = ast.parse(fstring_source, mode="eval")
    formatted_value = next(
        part for part in original.body.values if isinstance(part, ast.FormattedValue)
    )
    for tree in (original, ast.Expression(body=formatted_value)):
        for optimization in (0, 1, 2):
            result = compile(
                tree, "<fstring>", "eval", ast.PyCF_OPTIMIZED_AST, optimize=optimization
            )
            assert ast.compare(tree, result, compare_attributes=True), ast.dump(result)
    # A real one-element JoinedStr must stay a JoinedStr.
    assert isinstance(original.body, ast.JoinedStr)


# AST input must preprocess the exact format spec, not Ruff's lowered copy.
for prefix in ("f", "t"):
    source = prefix + "'{42:{__debug__!s}}'"
    for optimization in (0, 1, 2):
        tree = ast.parse(source, mode="eval")
        direct = compile(
            source,
            "<format spec>",
            "eval",
            ast.PyCF_OPTIMIZED_AST,
            optimize=optimization,
        )
        roundtrip = compile(
            tree, "<format spec>", "eval", ast.PyCF_OPTIMIZED_AST, optimize=optimization
        )
        assert ast.compare(direct, roundtrip), ast.dump(roundtrip)
        fmt = "True" if optimization == 0 else "False"
        code = compile(tree, "<format spec>", "eval", optimize=optimization)
        if prefix == "t":
            assert eval(code).interpolations[0].format_spec == fmt
        else:
            try:
                eval(code)
            except ValueError as error:
                assert repr(fmt) in str(error)
            else:
                raise AssertionError("expected an invalid format specifier")


# Postponed annotations unparse AST constants, not their source spelling.
annotation_tree = ast.parse("from __future__ import annotations\nx: placeholder")
annotation = annotation_tree.body[1]
annotation.annotation = ast.copy_location(
    ast.Constant((Ellipsis, -float("inf"), frozenset({-float("inf")}))),
    annotation.annotation,
)
annotation_ns = {}
exec(compile(annotation_tree, "<annotation>", "exec"), annotation_ns)
assert annotation_ns["__annotations__"]["x"] == "(Ellipsis, -1e309, frozenset({-inf}))"


# Constant.kind is an ASDL string: CPython accepts exact str or bytes, keeps
# the original object in AST output, and doesn't use it to generate bytecode.
class ConstantKindText(str):
    pass


class ConstantKindBytes(bytes):
    pass


kind_text = "-".join(("input", "kind"))
kind_bytes = kind_text.encode()
for metadata in (kind_text, kind_bytes, b"", None):
    tree = ast.fix_missing_locations(ast.Expression(ast.Constant(42, kind=metadata)))
    compile(tree, "<kind>", "eval")
    for flags in (ast.PyCF_ONLY_AST, ast.PyCF_OPTIMIZED_AST):
        result = compile(tree, "<kind>", "eval", flags, optimize=1)
        assert result.body.kind is metadata

for metadata in (17, ConstantKindText(kind_text), ConstantKindBytes(kind_bytes)):
    tree = ast.fix_missing_locations(ast.Expression(ast.Constant(42, kind=metadata)))
    for flags in (0, ast.PyCF_ONLY_AST, ast.PyCF_OPTIMIZED_AST):
        try:
            compile(tree, "<kind>", "eval", flags, optimize=1)
        except TypeError as error:
            assert str(error) == "AST string must be of type str"
        else:
            raise AssertionError(metadata)

# Identical source coordinates must not mix up original metadata.
tree = ast.fix_missing_locations(
    ast.Expression(
        ast.Tuple(
            [ast.Constant(1, kind=kind_bytes), ast.Constant(2, kind=kind_text)],
            ast.Load(),
        )
    )
)
# Keep this as a tuple of distinct nodes without optimization folding the tuple.
result = compile(tree, "<kind>", "eval", ast.PyCF_ONLY_AST)
assert result.body.elts[0].kind is kind_bytes
assert result.body.elts[1].kind is kind_text
assert ast.parse("u'value'", mode="eval").body.kind == "u"

# Ruff normalizes U and u; CPython only stores the lowercase prefix in kind.
for expression, expected_kind, expected_annotation in (
    ('U"a"', None, "'a'"),
    ('U"a" u"b"', None, "'ab'"),
    ('u"a" U"b"', "u", "u'ab'"),
    ('"" u"a"', None, "'a'"),
):
    assert ast.parse(expression, mode="eval").body.kind == expected_kind
    namespace = {}
    exec(f"from __future__ import annotations\ndef f(x: {expression}): pass", namespace)
    assert namespace["f"].__annotations__["x"] == expected_annotation

for prefix, expected_kind in (("U", None), ("u", "u")):
    joined = ast.parse(f'{prefix}"a" f"{{x}}"', mode="eval").body
    assert joined.values[0].kind == expected_kind


# Mapping-pattern singleton keys must be genuine constants, not placeholders
# for objects that could not be represented as AST constants.
for key in (None, True, False, [], frozendict(), ([],)):
    tree = ast.parse(
        "match value:\n    case {0: captured}:\n        result = captured\n"
    )
    tree.body[0].cases[0].pattern.keys[0].value = key
    if key is None or isinstance(key, bool):
        ns = {"value": {key: "matched"}}
        exec(compile(tree, "<mapping pattern>", "exec"), ns)
        assert ns["result"] == "matched"
    else:
        try:
            compile(tree, "<mapping pattern>", "exec")
        except TypeError as error:
            assert "invalid type in Constant" in str(error), error
        else:
            raise AssertionError(f"accepted invalid mapping key {key!r}")


# Dictionary unpack operands require expression precedence, independently of
# the enclosing expression, so postponed annotations must keep these parens.
namespace = {"left": {"l": 1}, "right": {"r": 2}, "choose": False}
exec(
    "from __future__ import annotations\n"
    "def f(x: {**(left if choose else right)}, y: {**(left or right)}): pass\n",
    namespace,
)
annotations = namespace["f"].__annotations__
assert eval(annotations["x"], namespace) == {"r": 2}
assert eval(annotations["y"], namespace) == {"l": 1}


# A comprehension round trip uses the ASDL int, not the original Python object.
class IntFlag(int):
    pass


for expression, expected in (("[x for x in xs]", 0), ("[x async for x in xs]", 1)):
    node = ast.parse(expression, mode="eval").body.generators[0]
    assert type(node.is_async) is int
    assert node.is_async == expected

for flags in (ast.PyCF_ONLY_AST, ast.PyCF_ONLY_AST | ast.PyCF_OPTIMIZED_AST):
    for value in (
        False,
        True,
        IntFlag(0),
        IntFlag(1),
        IntFlag(-2),
        IntFlag(2),
        -17,
        17,
    ):
        tree = ast.parse("[x for x in xs]", mode="eval")
        tree.body.generators[0].is_async = value
        result = compile(tree, "<test>", "eval", flags, optimize=1)
        is_async = result.body.generators[0].is_async
        assert type(is_async) is int, (flags, value, type(is_async))
        assert is_async == int(value), (flags, value, is_async)


# A class that inherits a native payload from another base is not an AST node
# that can be copied. It is refused at the latest when it is copied.
def copy_int_ast():
    class IntAst(int, ast.AST):
        pass

    IntAst.__deepcopy__(int.__new__(IntAst, 7), {})


assert_raises(TypeError, copy_int_ast)


def assert_ast_validation_error(tree, mode, expected):
    try:
        compile(tree, "<validation order>", mode)
    except ValueError as error:
        assert str(error) == expected, error
    else:
        raise AssertionError("expected an AST validation error")


# The validator walks all Dict keys before it checks any value. The value
# list is checked in its original order, including any missing AST nodes.
for first_value in (ast.Name(id="False", ctx=ast.Load()), None):
    tree = ast.parse("{a: x, b: y}", mode="eval")
    tree.body.keys[1].ctx = ast.Store()
    tree.body.values[0] = first_value
    ast.fix_missing_locations(tree)
    assert_ast_validation_error(
        tree, "eval", "expression must have Load context but has Store instead"
    )

# A later null slot must not hide an earlier invalid statement, whether the
# list is the module body, a nested body, or an optional continuation suite.
for source, suite_name in (
    ("x = 1", None),
    ("def f(): x = 1", "body"),
    ("for a in b: pass\nelse: x = 1", "orelse"),
    ("while a: pass\nelse: x = 1", "orelse"),
    ("if a: pass\nelse: x = 1", "orelse"),
    ("try: pass\nfinally: x = 1", "finalbody"),
):
    tree = ast.parse(source)
    suite = tree.body if suite_name is None else getattr(tree.body[0], suite_name)
    suite[0].targets[0].ctx = ast.Load()
    suite.append(None)
    assert_ast_validation_error(
        tree, "exec", "expression must have Store context but has Load instead"
    )
    suite.reverse()
    assert_ast_validation_error(tree, "exec", "None disallowed in statement list")


# CPython validates positions on ordinary arguments, not on *args, **kwargs,
# keyword products, or import aliases. All still require integer coordinates.
def check_ast_product_position_validation():
    for source, select, validated in (
        ("def f(x, /): pass", lambda t: t.body[0].args.posonlyargs[0], True),
        ("def f(x): pass", lambda t: t.body[0].args.args[0], True),
        ("def f(*, x): pass", lambda t: t.body[0].args.kwonlyargs[0], True),
        ("def f(*xs): pass", lambda t: t.body[0].args.vararg, False),
        ("def f(**kw): pass", lambda t: t.body[0].args.kwarg, False),
        ("f(x=1)", lambda t: t.body[0].value.keywords[0], False),
        ("class C(metaclass=type): pass", lambda t: t.body[0].keywords[0], False),
        ("import sys as s", lambda t: t.body[0].names[0], False),
        ("from sys import version as v", lambda t: t.body[0].names[0], False),
    ):
        for positions, diagnostic in (
            ((4, 0, 2, 0), "AST node line range (4, 2) is not valid"),
            ((1, 8, 1, 2), "line 1, column 8-2 is not a valid range"),
            (
                (1, -2, 1, 1),
                "AST node column range (-2, 1) for line range (1, 1) is not valid",
            ),
        ):
            tree = ast.parse(source)
            node = select(tree)
            node.lineno, node.col_offset, node.end_lineno, node.end_col_offset = (
                positions
            )
            try:
                compile(tree, "products.py", "exec")
            except ValueError as exc:
                assert validated and str(exc) == diagnostic, (source, exc)
            else:
                assert not validated, (source, positions)
        tree = ast.parse(source)
        select(tree).lineno = "not an integer"
        try:
            compile(tree, "products.py", "exec")
        except (TypeError, ValueError):
            pass
        else:
            raise AssertionError("AST coordinate must be an integer")


check_ast_product_position_validation()


# symtable_visit_stmt checks every alias of a lazy ImportFrom AST.
# The grammar only permits a standalone star, but compile() also accepts ASTs.
def check_lazy_import_star_aliases():
    for source, diagnostic in (
        ("from a import x, y, z", "lazy from ... import * is not allowed"),
        (
            "def f():\n    from a import x, y, z",
            "lazy from ... import not allowed inside functions",
        ),
        (
            "class C:\n    from a import x, y, z",
            "lazy from ... import not allowed inside classes",
        ),
        (
            "try:\n    from a import x, y, z\nexcept: pass",
            "lazy from ... import not allowed inside try/except blocks",
        ),
    ):
        for index in range(3):
            for asname in (None, "renamed"):
                tree = ast.parse(source)
                node = next(n for n in ast.walk(tree) if isinstance(n, ast.ImportFrom))
                node.is_lazy = 1
                node.names[index].name = "*"
                node.names[index].asname = asname
                try:
                    compile(tree, "<lazy import>", "exec")
                except SyntaxError as exc:
                    assert exc.msg == diagnostic, (source, index, asname, exc)
                    assert (exc.lineno, exc.offset, exc.end_lineno, exc.end_offset) == (
                        node.lineno,
                        node.col_offset + 1,
                        node.end_lineno,
                        node.end_col_offset + 1,
                    )
                else:
                    raise AssertionError("lazy star alias must raise SyntaxError")


check_lazy_import_star_aliases()


def check_finally_scope_identity():
    # Python AST locations need not reflect the order of nested scopes.
    # Early returns re-emit the finally suite using its own symbol tables.
    for handler in ("except ValueError:", "except* ValueError:"):
        source = f"""
def f(flag):
    seen = []
    try:
        if flag:
            return (lambda z: z)(1), seen
        else:
            return (lambda a: a)(2), seen
    {handler}
        seen.append("handler")
    finally:
        g = lambda a, b: a + b
        seen.extend([g(x, 2) for x in (1, 2)])
        try:
            h = lambda x: x
            seen.append(h(5))
        finally:
            k = lambda x, y: x * y
            seen.append(k(2, 3))
"""
        for flatten in (False, True):
            tree = ast.parse(source)
            if flatten:
                for node in ast.walk(tree):
                    if hasattr(node, "lineno"):
                        node.lineno = node.end_lineno = 1
                        node.col_offset = 0
                        node.end_col_offset = 10
            namespace = {}
            exec(compile(tree, "<finally scopes>", "exec"), namespace)
            assert namespace["f"](True) == (1, [3, 4, 5, 6])
            assert namespace["f"](False) == (2, [3, 4, 5, 6])


check_finally_scope_identity()


def check_signed_scope_firstlineno():
    import dis
    import marshal
    import types

    source = """
def f[T](x: T) -> T:
    return x

class C[T]:
    value: T
    def f(self):
        return self.value

type Alias[T: int = int] = list[T]
g = lambda: (yield 1)
"""

    def child_codes(code):
        for const in code.co_consts:
            if isinstance(const, types.CodeType):
                yield const
                yield from child_codes(const)

    for line in (-3, -1, 0, 5):
        tree = ast.parse(source)
        for node in ast.walk(tree):
            if hasattr(node, "lineno"):
                node.lineno = node.end_lineno = line
                node.col_offset = 0
                node.end_col_offset = 20

        code = compile(tree, "<signed scope>", "exec")
        assert code.co_firstlineno == 1
        restored = marshal.loads(marshal.dumps(code))

        def inspect_scope(code):
            assert code.co_firstlineno == line, (code.co_name, code.co_firstlineno)
            resume = next(i for i in dis.get_instructions(code) if i.opname == "RESUME")
            expected = (None, None, None, None) if line == -1 else (line, line, 0, 0)
            assert tuple(resume.positions) == expected, (code.co_name, resume.positions)
            return code.co_name, list(code.co_positions()), list(code.co_lines())

        assert [inspect_scope(c) for c in child_codes(code)] == [
            inspect_scope(c) for c in child_codes(restored)
        ]
        assert any(c.co_name == "C" for c in child_codes(code))


check_signed_scope_firstlineno()
