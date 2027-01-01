import ast
from typing import get_type_hints

from testutils import assert_raises

# Starred vararg annotations accept a bitwise-or operand, not an ungrouped
# conditional, comparison, boolean expression, or lambda.
for operand, first_invalid in (
    ("Ts if flag else Other", "if"),
    ("Ts and Other if flag else Third", "and"),
    ("not Ts", "not"),
    ("lambda: Ts", "lambda"),
    ("(Ts if flag else Other) == Third", "=="),
    ("F[*Ts] < Other", "<"),
    ("f'{{{Ts if flag else Other}}}' is Third", "is"),
):
    text = f"def f(*args: *{operand}): pass"
    start = text.rfind(first_invalid) + 1
    for flags in (0, ast.PyCF_ONLY_AST):
        try:
            compile(text, "<test>", "exec", flags=flags)
        except SyntaxError as error:
            assert error.msg == "invalid syntax", error.msg
            assert (error.lineno, error.offset, error.end_lineno, error.end_offset) == (
                1, start, 1, start + len(first_invalid)
            ), error
        else:
            raise AssertionError(text)

# A non-vararg annotation does not consume the leading star at all.
for text in (
    "def f(x: *Ts if flag else Other): pass",
    "def f(**kwargs: *Ts if flag else Other): pass",
    "def f[T](*args: *Ts if flag else Other): pass",
):
    invalid = "if" if "[T]" in text else "*"
    start = text.rfind(invalid) + 1
    for flags in (0, ast.PyCF_ONLY_AST):
        try:
            compile(text, "<test>", "exec", flags=flags)
        except SyntaxError as error:
            assert error.msg == "invalid syntax", error.msg
            assert (error.offset, error.end_offset) == (start, start + len(invalid)), error
        else:
            raise AssertionError(text)

# Parenthesizing the operand makes lower-precedence expressions valid.
starred = ast.parse("def f(*args: *(Ts if flag else Other)): pass")
operand = starred.body[0].args.vararg.annotation.value
assert isinstance(operand, ast.IfExp)

# Future f-string annotations canonicalize fields, not their literal padding.
for formatted, expected in (
    ("f'{ value }'", "f'{value}'"),
    ("f'{ value = }'", "f' value = {value!r}'"),
    ("f'{ value : >8}'", "f'{value: >8}'"),
    ("f'{ {1, 2} }'", "f'{ {1, 2}}'"),
):
    formatted_code = compile(
        "from __future__ import annotations\nx: " + formatted, "<test>", "exec"
    )
    assert expected in formatted_code.co_consts


def func(s: str) -> int:
    return int(s)

hints = get_type_hints(func)

# The order of type hints matters for certain functions
# e.g. functools.singledispatch
assert list(hints.items()) == [('s', str), ('return', int)]


# Template format specs use canonical expression text inside future annotations.
for template, expected in (
    ("t'{value:04}'", "t'{value:04}'"),
    ("t'{value:{(width)}}'", "t'{value:{width}}'"),
    ("t'{(value):{(width)!r}}'", "t'{(value):{width!r}}'"),
):
    annotation_code = compile(
        "from __future__ import annotations\nx: " + template, "<test>", "exec"
    )
    assert expected in annotation_code.co_consts


# The source spelling distinguishes a lone surrogate from an actual U+FFFD.
for expression, expected in (
    (r"'\ud800'", r"'\ud800'"),
    (r"'\udc00' '\ufffd'", r"'\udc00�'"),
    (r"tuple['\ufffd', '\udfff']", r"tuple['�', '\udfff']"),
    (r"r'\ud800'", r"'\\ud800'"),
):
    namespace = {}
    exec(
        f"from __future__ import annotations\ndef annotated(x: {expression}): pass",
        namespace,
    )
    assert namespace["annotated"].__annotations__["x"] == expected


# Conditional annotations belong to the inner class, not an enclosing scope.
for future in ("", "from __future__ import annotations\n"):
    namespace = {}
    exec(
        future
        + """
class Outer:
    class Inner:
        if True:
            included: int
        if False:
            omitted: str
""",
        namespace,
    )
    assert get_type_hints(namespace["Outer"].Inner) == {"included": int}

with assert_raises(SyntaxError):
    compile(
        "class C:\n    if True: x: int\n    global __conditional_annotations__",
        "<test>",
        "exec",
    )


# The Unicode body must preserve surrogates until its final repr, including
# decoded literal text inside format specs and adjacent literal fragments.
for expression, expected in (
    (r"f'{{\udfff}}{x:>\ud801}'", r"f'{{\udfff}}{x:>\ud801}'"),
    (r"t'{{\udfff}}{x:>\ud801}'", r"t'{{\udfff}}{x:>\ud801}'"),
    (r"f'{x=:\udfff{width}}' '\ufffd'", r"f'x={x:\udfff{width}}�'"),
    (r"f'{x}' '\ud800'", r"f'{x}\ud800'"),
    (r"t'{x}' t'\ud800'", r"t'{x}\ud800'"),
    (r"rf'\ud800{x}'", r"f'\\ud800{x}'"),
    (r"rt'\ud800{x}'", r"t'\\ud800{x}'"),
):
    namespace = {}
    exec(
        f"from __future__ import annotations\ndef annotated(x: {expression}): pass",
        namespace,
    )
    assert namespace["annotated"].__annotations__["x"] == expected

# Recovering the source token must collapse doubled braces only once.
braces = f"{{\ud800}}"
template_braces = t"{{\ud800}}"
assert braces == "{\ud800}"
assert template_braces.strings == ("{\ud800}",)

# A synthetic Constant's kind is written verbatim before its value's repr.
# Ellipsis returns before the kind is used, and bytes use their string form.
for value, kind, expected in (
    ("hello", "TAG", "TAG'hello'"),
    (3, b"tag", "b'tag'3"),
    (3, "\ud800", "\ud8003"),
    (3, "\ufffd", "\ufffd3"),
    (Ellipsis, "tag", "..."),
):
    tree = ast.parse("from __future__ import annotations\ndef annotated(x: marker): pass")
    tree.body[1].args.args[0].annotation = ast.Constant(value, kind=kind)
    namespace = {}
    exec(compile(ast.fix_missing_locations(tree), "<test>", "exec"), namespace)
    assert namespace["annotated"].__annotations__["x"] == expected

# Nested writers (lambda arguments and formatted values) use the same metadata.
for form, expected in (
    ("lambda x=marker: marker", "lambda x=\ud8003: \ud8003"),
    ("f'{marker}'", r"f'{\ud8003}'"),
    ("f'{{{marker!r:>{marker}}}}'", r"f'{{{\ud8003!r:>{\ud8003}}}}'"),
    ("list[marker, marker]", "list[\ud8003, \ud8003]"),
):
    class ReplaceAnnotationConstants(ast.NodeTransformer):
        def visit_Name(self, node):
            if node.id == "marker":
                return ast.copy_location(ast.Constant(3, kind="\ud800"), node)
            return node

    tree = ast.parse(f"from __future__ import annotations\ndef annotated(x: {form}): pass")
    tree = ReplaceAnnotationConstants().visit(tree)
    namespace = {}
    exec(compile(tree, "<test>", "exec"), namespace)
    assert namespace["annotated"].__annotations__["x"] == expected


# Synthetic TemplateStr values keep their literal text and Interpolation.str.
tree = ast.parse("from __future__ import annotations\ndef annotated(x: marker): pass")
tree.body[1].args.args[0].annotation = ast.TemplateStr(values=[
    ast.Constant("{literal}\ud800"),
    ast.Interpolation(
        value=ast.Name(id="ignored", ctx=ast.Load()),
        str="item +  1",
        conversion=ord("r"),
        format_spec=ast.JoinedStr(values=[
            ast.Constant(">"),
            ast.FormattedValue(
                value=ast.Name(id="width", ctx=ast.Load()),
                conversion=-1,
            ),
        ]),
    ),
])
namespace = {}
exec(compile(ast.fix_missing_locations(tree), "<test>", "exec"), namespace)
assert namespace["annotated"].__annotations__["x"] == (
    r"t'{{literal}}\ud800{item +  1!r:>{width}}'"
)


# Keep synthetic Interpolation.str's code points in both compiler paths.
for expression, expected in (
    ("\ud800", r"t'{\ud800}'"),
    ("{\udfff", r"t'{ {\udfff}'"),
    ("\ufffd", "t'{\ufffd}'"),
):
    tree = ast.parse("from __future__ import annotations\ndef annotated(x: marker): pass")
    template = ast.parse("t'{value}'", mode="eval")
    template.body.values[0].str = expression
    tree.body[1].args.args[0].annotation = template.body
    namespace = {}
    exec(compile(tree, "<test>", "exec"), namespace)
    assert namespace["annotated"].__annotations__["x"] == expected
    instance = eval(compile(template, "<test>", "eval"), {"value": 42})
    assert instance.interpolations[0].expression == expression


# A source binding is looked up in the namespace, not in the hidden cell
# holding that namespace. Deleting the binding restores the usual global fallback.
for declaration in ("class C:", "class C[T]:"):
    source = declaration + "\n    __classdict__ = 'local'\n    value: __classdict__"
    namespace = {"__classdict__": "global"}
    exec(source, namespace)
    assert namespace["C"].__annotations__["value"] == "local"

    source = source.replace("    value:", "    del __classdict__\n    value:")
    exec(source, namespace)
    assert namespace["C"].__annotations__["value"] == "global"

    namespace = {}
    exec(source, namespace)
    with assert_raises(NameError):
        namespace["C"].__annotations__

    # An explicit global bypasses the class dictionary; the same evaluator
    # may still use the cell to resolve a different, class-local name.
    for branch in ("    ", "        "):
        source = declaration + "\n    global __classdict__\n    tag = 'local'\n"
        if branch == "        ":
            source += "    if True:\n"
        source += branch + "value: (__classdict__, tag)"
        namespace = {"__classdict__": "global"}
        exec(source, namespace)
        assert namespace["C"].__annotations__["value"] == ("global", "local")

        namespace = {}
        exec(source, namespace)
        with assert_raises(NameError):
            namespace["C"].__annotations__


# Source-level reads and writes in the class body must not use
# either of the compiler's private annotation cells.
for private_name in ("__classdict__", "__conditional_annotations__"):
    namespace = {private_name: "global", "enabled": True}
    source = f"""\
class C[T]:
    if enabled:
        value: int
    {private_name} = "local"
    before = {private_name}
    del {private_name}
    after = {private_name}
"""
    exec(source, namespace)
    cls = namespace["C"]
    assert (cls.before, cls.after, cls.__annotations__) == (
        "local",
        "global",
        {"value": int},
    )

# Synthetic AST constants carry their original WTF-8 value separately from
# Ruff's UTF-8 representation. Annotation unparsing must use the original,
# including strings nested inside tuples or frozensets and formatted fields.
for value in (
    "\ud800", "\udfff", "A\ud800\ufffdB", "\ufffd", "a'\ud800\"b",
    ("\ud800",), (("x", "\udfff"),), frozenset({"\ud800"}),
    (frozenset({"\udfff"}), "\ufffd"), b"abc", 123, Ellipsis,
):
    for kind in (None, "u", "tag", b"x"):
        tree = ast.parse("from __future__ import annotations\nx: placeholder")
        tree.body[1].annotation = ast.copy_location(
            ast.Constant(value=value, kind=kind), tree.body[1].annotation
        )
        namespace = {}
        exec(compile(tree, "<test>", "exec"), namespace)
        expected = (
            "..." if value is Ellipsis else
            (str(kind) if kind is not None else "") + repr(value)
        )
        assert namespace["__annotations__"]["x"] == expected

for form in ("lambda x=marker: marker", "f'{marker}'", "list[marker, marker]"):
    class ReplaceSurrogateConstant(ast.NodeTransformer):
        def visit_Name(self, node):
            if node.id == "marker":
                return ast.copy_location(ast.Constant("\ud800"), node)
            return node

    tree = ast.parse(f"from __future__ import annotations\nx: {form}")
    tree = ReplaceSurrogateConstant().visit(tree)
    namespace = {}
    exec(compile(tree, "<test>", "exec"), namespace)
    if form.startswith("lambda"):
        expected = r"lambda x='\ud800': '\ud800'"
    elif form.startswith("f"):
        expected = r'''f"{'\\ud800'}"'''
    else:
        expected = r"list['\ud800', '\ud800']"
    assert namespace["__annotations__"]["x"] == expected


# Explicit references to the implicit class cells must pass through an
# intermediate method, just like any other closure binding.
def test_class_implicit_cells_in_nested_function():
    __classdict__ = 'outer'
    __conditional_annotations__ = 'outer'

    class C:
        marker = 42

        def method(self):
            def nested():
                return __classdict__, __conditional_annotations__

            return nested

    nested = C().method()
    classdict, annotations = nested()
    assert classdict['marker'] == 42
    assert annotations == set()
    assert type(classdict) is dict and type(annotations) is set
    expected = ('__classdict__', '__conditional_annotations__')
    assert C.method.__code__.co_freevars == nested.__code__.co_freevars == expected


test_class_implicit_cells_in_nested_function()
