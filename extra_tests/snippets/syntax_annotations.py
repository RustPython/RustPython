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
