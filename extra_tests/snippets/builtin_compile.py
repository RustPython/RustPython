import __future__

import ast
import dis

from testutils import assert_raises

# compile() basic mode acceptance
assert isinstance(
    compile("x = 1", "<test>", "exec"), type(compile("", "<test>", "exec"))
)
assert compile("1 + 1", "<test>", "eval") is not None
assert compile("1", "<test>", "single") is not None

# `optimize` accepts -1 (use config default), 0, 1, 2 only.
# Anything else raises ValueError with CPython's exact wording.
for ok in (-1, 0, 1, 2):
    compile("x = 1", "<test>", "exec", optimize=ok)


def _check_optimize_error(value):
    try:
        compile("x = 1", "<test>", "exec", optimize=value)
    except ValueError as e:
        assert str(e) == "compile(): invalid optimize value", repr(e)
    else:
        raise AssertionError(f"expected ValueError for optimize={value!r}")


for bad in (3, 4, 99, 255, 256, 1000, -2, -99, -128):
    _check_optimize_error(bad)

# Huge `optimize` values raise OverflowError during argument conversion,
# not ValueError. The exact wording differs from CPython here (Rust i32
# vs C int) — checking the type only, matching test_compile.py.
assert_raises(OverflowError, compile, "x = 1", "<test>", "exec", optimize=1 << 1000)

# A null character in `mode` is rejected before `flags` is converted, and
# after `filename` is.
assert_raises(ValueError, compile, "x = 1", "<test>", "ex\x00ec", {})
assert_raises(TypeError, compile, "x = 1", bytearray(b"<test>"), "ex\x00ec")


# Unrecognised `flags` bits raise ValueError. CPython uses British spelling
# ("unrecognised") so the message must match exactly.
def _check_flags_error(flags):
    try:
        compile("x = 1", "<test>", "exec", flags=flags)
    except ValueError as e:
        assert str(e) == "compile(): unrecognised flags", repr(e)
    else:
        raise AssertionError(f"expected ValueError for flags={flags!r}")


_check_flags_error(99999)
_check_flags_error(0x100)
_check_flags_error(0x800)
_check_flags_error(0x10000)


ns = {}
exec(
    "from __future__ import annotations\n"
    "inherited = compile('x: __debug__\\n', '<test>', 'exec')\n"
    "not_inherited = compile('x: __debug__\\n', '<test>', 'exec', dont_inherit=True)\n",
    ns,
)
assert ns["inherited"].co_flags & 0x1000000
assert not (ns["not_inherited"].co_flags & 0x1000000)


# future_check_features uses a UTF-8 byte limit for the diagnostic
# text, not for the source range. Exercise source and AST entry points.
def check_future_error_precision():
    prefix = "from __future__ import "
    cases = (
        ("a" * 100, "a" * 100),
        ("a" * 101, "a" * 100),
        ("é" * 51, "é" * 50),
        ("a" * 99 + "é", "a" * 99),
        ("ａ" * 101, "a" * 100),
    )
    for name, shown in cases:
        source = prefix + name
        tree = ast.parse(prefix + "annotations")
        alias = tree.body[0].names[0]
        alias.name = "a" * len(name) if name.startswith("ａ") else name
        alias.end_col_offset = len(source.encode())
        for input_value in (source, tree):
            for flags in (0, ast.PyCF_ONLY_AST, ast.PyCF_OPTIMIZED_AST):
                try:
                    compile(input_value, "<future>", "exec", flags=flags)
                except SyntaxError as exc:
                    assert exc.msg == f"future feature {shown} is not defined"
                    assert (exc.lineno, exc.offset) == (1, len(prefix) + 1)
                    assert (exc.end_lineno, exc.end_offset) == (
                        1,
                        len(source.encode()) + 1,
                    )
                else:
                    raise AssertionError("expected an invalid future feature")


check_future_error_precision()

barry_flag = __future__.barry_as_FLUFL.compiler_flag
barry_code = compile("x = 1", "<test>", "exec", flags=barry_flag)
compile("from __future__ import barry_as_FLUFL\nx = 1\n", "<test>", "exec")
assert barry_code.co_flags & barry_flag

n = ast.parse('x = "# type: int"\n', type_comments=True)
assert n.body[0].type_comment is None
n = ast.parse("x = '# type: int'\n", type_comments=True)
assert n.body[0].type_comment is None
n = ast.parse('x = "abc" # type: str\n', type_comments=True)
assert n.body[0].type_comment == "str"
n = ast.parse("x = 1 # type: ignore[excuse]\n", type_comments=True)
assert [(ti.lineno, ti.tag) for ti in n.type_ignores] == [(1, "[excuse]")]

# Multiline with headers own the comment on the suite colon, not the opening line.
tree = ast.parse(
    "with (\n    first as a,\n    second as b,\n): # type: pair\n    pass\n",
    type_comments=True,
)
assert tree.body[0].type_comment == "pair"
assert len(tree.body[0].items) == 2

# An inline suite's assignment comment belongs to the assignment alone.
tree = ast.parse("with manager: result = 1 # type: int\n", type_comments=True)
assert tree.body[0].type_comment is None
assert tree.body[0].body[0].type_comment == "int"


compile("() -> int", "<test>", "func_type", flags=ast.PyCF_ONLY_AST)
func_type_tree = compile(
    '("a,b", str) -> int', "<test>", "func_type", flags=ast.PyCF_ONLY_AST
)
assert len(func_type_tree.argtypes) == 2
assert func_type_tree.argtypes[0].value == "a,b"
func_type_tree = compile(
    "(int, *str, **Any) -> float",
    "<test>",
    "func_type",
    flags=ast.PyCF_ONLY_AST,
)
assert [arg.id for arg in func_type_tree.argtypes] == ["int", "str", "Any"]
assert_raises(
    SyntaxError,
    compile,
    "int -> str",
    "<test>",
    "func_type",
    flags=ast.PyCF_ONLY_AST,
)
assert_raises(
    SyntaxError,
    compile,
    "(x=1) -> str",
    "<test>",
    "func_type",
    flags=ast.PyCF_ONLY_AST,
)
assert_raises(
    SyntaxError,
    compile,
    "(int,) -> str",
    "<test>",
    "func_type",
    flags=ast.PyCF_ONLY_AST,
)
PY_CF_DONT_IMPLY_DEDENT = 0x0200
PY_CF_ALLOW_INCOMPLETE_INPUT = 0x4000
compile(b"# coding: latin-1\nx = '\xe9'\n", "<test>", "exec")
for _ast_flag in (0, ast.PyCF_ONLY_AST):
    _block = "if 1:\n pass"
    _both = PY_CF_DONT_IMPLY_DEDENT | PY_CF_ALLOW_INCOMPLETE_INPUT
    for _flags in (0, PY_CF_ALLOW_INCOMPLETE_INPUT):
        compile(_block, "<test>", "single", flags=_ast_flag | _flags)
    compile(_block + "\n", "<test>", "single", flags=_ast_flag | _both)
    with assert_raises(SyntaxError) as _raised:
        compile(_block, "<test>", "single", flags=_ast_flag | PY_CF_DONT_IMPLY_DEDENT)
    _exc = _raised.exception
    assert type(_exc) is SyntaxError
    assert (_exc.msg, _exc.lineno, _exc.offset, _exc.end_offset, _exc.text) == (
        "invalid syntax",
        2,
        0,
        0,
        " pass",
    )
    with assert_raises(_IncompleteInputError) as _raised:
        compile(_block, "<test>", "single", flags=_ast_flag | _both)
    _exc = _raised.exception
    assert (_exc.msg, _exc.lineno, _exc.offset, _exc.end_offset, _exc.text) == (
        "incomplete input",
        2,
        5,
        -1,
        " pass",
    )


# A compound single input needs a terminator before AST or code validation.
# A real or implied DEDENT can finish a block, but not an inline suite.
for _source, _line, _last_line in (
    ("def f(x, x): ...", 1, "def f(x, x): ..."),
    ("if (\n 1\n): pass", 3, "): pass"),
    ("if 1:\n pass\nelse: pass", 3, "else: pass"),
    ("if 1: 'é'", 1, "if 1: 'é'"),
):
    for _flags in (0, ast.PyCF_ONLY_AST):
        with assert_raises(SyntaxError) as _raised:
            compile(_source, "<test>", "single", flags=_flags)
        _exc = _raised.exception
        assert (_exc.msg, _exc.lineno, _exc.offset) == ("invalid syntax", _line, 0)
        assert (_exc.end_lineno, _exc.end_offset, _exc.text) == (_line, 0, _last_line)
        with assert_raises(_IncompleteInputError) as _raised:
            compile(
                _source, "<test>", "single", flags=_flags | PY_CF_ALLOW_INCOMPLETE_INPUT
            )
        _exc = _raised.exception
        assert (_exc.msg, _exc.lineno, _exc.offset) == (
            "incomplete input",
            _line,
            len(_last_line),
        )
        assert (_exc.end_lineno, _exc.end_offset, _exc.text) == (_line, -1, _last_line)

compile("if 1: pass\n# comment", "<test>", "single", flags=ast.PyCF_ONLY_AST)
compile("if 1:\n pass", "<test>", "single", flags=ast.PyCF_ONLY_AST)


def _expect_incomplete(source, mode):
    try:
        compile(source, "<test>", mode, flags=PY_CF_ALLOW_INCOMPLETE_INPUT)
    except _IncompleteInputError:
        return
    raise AssertionError(f"expected _IncompleteInputError for {source!r} {mode}")


def _expect_syntax(source, mode):
    try:
        compile(source, "<test>", mode, flags=PY_CF_ALLOW_INCOMPLETE_INPUT)
    except _IncompleteInputError:
        raise AssertionError(f"unexpected _IncompleteInputError for {source!r} {mode}")
    except SyntaxError:
        return
    raise AssertionError(f"expected SyntaxError for {source!r} {mode}")


# eval/single treat empty input as incomplete; exec accepts an empty module.
_expect_incomplete("", "eval")
_expect_incomplete("", "single")
_expect_incomplete("\n", "eval")
_expect_incomplete("\n", "single")
compile("", "<test>", "exec", flags=PY_CF_ALLOW_INCOMPLETE_INPUT)

# A plain string still open at EOF is incomplete, except in exec, which
# appends a newline and so sees an unescaped newline instead.
_expect_incomplete("'abc", "eval")
_expect_incomplete("'abc", "single")
_expect_syntax("'abc", "exec")
# A final `\` eats exec's implicit newline, so the string is still open at EOF.
_expect_incomplete("a = 'a\\", "exec")
_expect_incomplete("a = 'a\\", "single")
_expect_syntax("a = 'a\\", "eval")
_expect_incomplete("'''abc", "eval")
_expect_incomplete("'''abc", "exec")

# Single-quoted f/t-strings never set E_EOLS.
_expect_syntax("f'", "eval")
_expect_syntax("f'", "exec")
_expect_syntax("f'", "single")
_expect_syntax("f'{1+'", "eval")
# An unclosed `{` in the field is EOF (`E_EOF`), so it is incomplete.
_expect_incomplete("f'{", "eval")
_expect_incomplete("f'{1", "eval")
_expect_incomplete("f'''", "eval")
_expect_incomplete("f'''", "exec")

# exec turns a final `\` into a continuation then EOF; single/eval do not.
_expect_syntax("9+ \\", "eval")
_expect_syntax("9+ \\", "single")
_expect_incomplete("9+ \\", "exec")

# Non-tokenizer whitespace is a hard error, not blank input.
_expect_syntax("\xa0", "eval")
_expect_syntax("\xa0", "exec")
_expect_syntax("\x0b", "eval")

# A lambda default `=` is not an assignment statement.
_expect_incomplete("lambda x='abc", "eval")
# A Unicode identifier plus a quote is a plain string, not an f-string.
_expect_incomplete("éf'", "eval")
# Comment-only single input is invalid syntax, not an indent error.
try:
    compile("# a", "<test>", "single")
except IndentationError:
    raise AssertionError("comment-only single input should not be IndentationError")
except SyntaxError:
    pass
else:
    raise AssertionError("expected SyntaxError for comment-only single input")
_expect_incomplete("# a", "single")
_expect_incomplete(" #x", "single")

# The source is encoded before it is parsed, so a lone surrogate has to be
# reported rather than assumed away.
with assert_raises(UnicodeEncodeError):
    compile(chr(0xD800), "<test>", "eval")

# Initial indentation in eval input precedes later tokenizer errors, with the
# same locations whether compile returns bytecode or an AST.
for source, line, column in (
    (" 1", 1, 1),
    ("\n -1", 2, 1),
    ("\n\t-1", 2, 1),
    ("\n\f -1", 2, 2),
    ("\n  # comment\n  -1", 3, 2),
    ("\n    \\\n  -1", 3, 2),
    ("\n    \\\n    (\\\n\\ ", 3, 4),
):
    for flags in (0, ast.PyCF_ONLY_AST):
        try:
            compile(source, "<test>", "eval", flags=flags)
        except IndentationError as exc:
            assert exc.msg == "unexpected indent"
            assert (exc.lineno, exc.offset, exc.end_lineno, exc.end_offset) == (
                line,
                column,
                line,
                -1,
            )
        else:
            raise AssertionError("initial eval indentation was accepted")

assert eval(compile("(\n  1\n)", "<test>", "eval")) == 1

# Single input ends a one-line compound statement with its NEWLINE, so an
# indented line after it is unexpected indentation, as the tokenizer reports.
for source, column in (
    ("if x: a\n    ", 4),
    ("if x: a\n    b", 4),
    ("if x: a\n    b\n", 4),
    ("if x: a\n\t", 1),
    ("for i in y: a\n  ", 2),
):
    try:
        compile(source, "<test>", "single")
    except IndentationError as exc:
        assert exc.msg == "unexpected indent", (source, exc.msg)
        assert (exc.lineno, exc.offset, exc.end_lineno, exc.end_offset) == (
            2,
            column,
            2,
            -1,
        ), (source, exc.lineno, exc.offset, exc.end_lineno, exc.end_offset)
    else:
        raise AssertionError(f"{source!r} was accepted")
compile("if x: a\n    #c", "<test>", "single")
compile("if x: a\n    \n", "<test>", "single")

# Physical CR and CRLF are translated before lexing, even inside literals.
# Keep explicit backslash-r escapes distinct from physical line endings.
for ending in ("\r", "\r\n", "\n\r", "\r\r\n"):
    normalized = ending.replace("\r\n", "\n").replace("\r", "\n")
    for prefix in ("", "r", "b", "f"):
        source = prefix + '"""a' + ending + 'b"""'
        expected = "a" + normalized + "b"
        if prefix == "b":
            expected = expected.encode()
        assert eval(source) == expected
        assert eval(source.encode()) == expected
        assert eval(compile(source, "<newlines>", "eval")) == expected
        tree = ast.parse(source, mode="eval")
        assert eval(compile(tree, "<newlines>", "eval")) == expected
        namespace = {}
        exec("value = " + source, namespace)
        assert namespace["value"] == expected
    assert eval('t"""a' + ending + 'b"""').strings == ("a" + normalized + "b",)
    namespace = {}
    exec('def f():\r    """a' + ending + '    b"""\r    pass', namespace)
    assert namespace["f"].__doc__ == "a" + normalized + "b"
    assert eval('"a\\' + ending[:1] + 'b"') == "ab"
assert eval(r'"a\rb"') == "a\rb"
assert eval(r'r"a\rb"') == r"a\rb"

# Compiled docstrings strip ASCII indentation, not other whitespace.
for leading in ("\u2003", "\xa0", "\r", "\v"):
    doc = f"  {leading}first\n    second\n      third"
    code = f"def f():\n    {doc!r}"
    for compile_input in (code, ast.parse(code)):
        namespace = {}
        exec(compile(compile_input, "<docstring>", "exec"), namespace)
        assert namespace["f"].__doc__ == f"{leading}first\nsecond\n  third"

# Docstrings require UTF-8 after tab expansion, unless optimization strips them.
invalid_doc = " \t🙂\ud800\udc00"
for prefix in ("", "class C:\n    ", "def f():\n    "):
    source = prefix + repr(invalid_doc)
    for compile_input in (source, ast.parse(source)):
        for optimization in (0, 1):
            try:
                compile(compile_input, "<docstring>", "exec", optimize=optimization)
            except UnicodeEncodeError as exc:
                assert (exc.encoding, exc.start, exc.end, exc.reason) == (
                    "utf-8",
                    9,
                    11,
                    "surrogates not allowed",
                )
                assert exc.object == invalid_doc.expandtabs()
            else:
                raise AssertionError("invalid docstring was accepted")
        compile(compile_input, "<docstring>", "exec", optimize=2)

# Warnings and SyntaxError text must use the same source as the parser.
import warnings

for source in ('"""a\r\\q"""', '"""a\r\\q""" + )', "1\r+", '"a\rb"'):
    results = []
    for text in (source, source.replace("\r", "\n")):
        with warnings.catch_warnings(record=True) as captured:
            warnings.simplefilter("always")
            try:
                eval(text)
            except SyntaxError as exc:
                result = (exc.msg, exc.lineno, exc.offset, exc.text)
            else:
                result = None
            results.append((result, [(str(w.message), w.lineno) for w in captured]))
    assert results[0] == results[1], (source, results)

# A restricted expression position is diagnosed at its keyword rather than
# at the entire expression recovered by the parser.
for line, keyword in (
    ("return yield 42", "yield"),
    ("raise yield from values", "yield"),
    ("return café + yield 42", "yield"),
    ("consume(yield 42)", "yield"),
    ("return 1 + lambda x: x", "lambda"),
    ("return not lambda: None", "lambda"),
):
    source = f"def f():\n    {line}\n"
    start = line.index(keyword) + 5
    for flags in (0, ast.PyCF_ONLY_AST):
        try:
            compile(source, "<test>", "exec", flags=flags)
        except SyntaxError as exc:
            assert exc.msg == "invalid syntax", (source, exc)
            assert (exc.lineno, exc.offset, exc.end_lineno, exc.end_offset) == (
                2,
                start,
                2,
                start + len(keyword),
            ), (source, exc)
        else:
            raise AssertionError(source)

# Audit hooks see the caller's bytes, not the parser's translated buffer.
import sys

newline_audit_events = []
newline_audit_source = '"""audit\rsource"""'


def record_newline_compile(event, args):
    if event == "compile" and args[0] == newline_audit_source.encode():
        newline_audit_events.append(args[0])


sys.addaudithook(record_newline_compile)
assert eval(newline_audit_source) == "audit\nsource"
assert newline_audit_events == [newline_audit_source.encode()]


def test_parser_syntax_error_arguments():
    import ast
    import pickle

    cases = (
        ("def f(: pass", SyntaxError, ("invalid syntax", 1, 7, "def f(: pass\n", 1, 8)),
        ("x = (", SyntaxError, ("'(' was never closed", 1, 5, "x = (\n", 1, 0)),
        ("  x", IndentationError, ("unexpected indent", 1, 2, "  x\n", 1, -1)),
        (
            "if x:\n\tpass\n        pass\n",
            TabError,
            (
                "inconsistent use of tabs and spaces in indentation",
                3,
                1,
                "        pass\n",
                3,
                0,
            ),
        ),
    )
    filename = "<syntax-arguments>"
    for source, error_type, (message, *location) in cases:
        for flags in (0, ast.PyCF_ONLY_AST):
            try:
                compile(source, filename, "exec", flags=flags)
            except error_type as error:
                assert type(error) is error_type
                assert error.args == (message, (filename, *location)), error.args
                copy = pickle.loads(pickle.dumps(error))
                assert copy.args == error.args
                assert (
                    copy.lineno == error.lineno and copy.end_offset == error.end_offset
                )
            else:
                raise AssertionError(f"expected {error_type.__name__} for {source!r}")

    # In CPython the symbol table attaches attributes to an existing exception
    # without changing its arguments. A location tuple is parser-specific here.
    try:
        compile("def f(a, a): pass", filename, "exec")
    except SyntaxError as error:
        assert error.args == ("duplicate parameter 'a' in function definition",)
        assert error.filename == filename and error.lineno == 1
    else:
        raise AssertionError("expected a duplicate-parameter error")


test_parser_syntax_error_arguments()


def test_rejected_type_comment_payload_location():
    import ast

    filename = "<type-comment-location>"
    cases = (
        ("pass  # type: Foo", "invalid syntax", (1, 15, "pass  # type: Foo\n", 1, 18)),
        ("pass  # type:\n", "invalid syntax", (1, 14, "pass  # type:\n", 1, 14)),
        (
            "é; pass  # type: ä\r\n",
            "invalid syntax",
            (1, 18, "é; pass  # type: ä\n", 1, 19),
        ),
        (
            "def f(\n  *, # type: Foo\n  x\n):pass\n",
            "bare * has associated type comment",
            (2, 14, "  *, # type: Foo\n", 2, 17),
        ),
    )
    for source, message, location in cases:
        for flags in (
            ast.PyCF_TYPE_COMMENTS,
            ast.PyCF_TYPE_COMMENTS | ast.PyCF_ONLY_AST,
        ):
            try:
                compile(source, filename, "exec", flags=flags)
            except SyntaxError as error:
                assert error.args == (message, (filename, *location)), error.args
            else:
                raise AssertionError(f"expected a SyntaxError for {source!r}")

    # An empty payload can start at the synthetic NEWLINE in single mode.
    # The earlier comment token still makes this input invalid.
    try:
        compile("pass #type:   ", filename, "single", ast.PyCF_TYPE_COMMENTS)
    except SyntaxError as error:
        assert (error.lineno, error.offset, error.end_lineno, error.end_offset) == (
            1,
            15,
            1,
            15,
        )
    else:
        raise AssertionError("expected a SyntaxError for a type comment in single mode")

    # TYPE_IGNORE is filtered out before pegen sees the bare-star production.
    tree = ast.parse(
        "def f(\n  *, # type: ignore[label]\n  x\n):pass\n", type_comments=True
    )
    assert [(ignore.lineno, ignore.tag) for ignore in tree.type_ignores] == [
        (2, "[label]"),
    ]


test_rejected_type_comment_payload_location()


def test_codegen_syntax_error_arguments():
    import ast

    filename = "<codegen-arguments>"
    cases = (
        (
            "def f():\n try: pass\n except* ValueError:\n  with cm(): return\n",
            "'break', 'continue' and 'return' cannot appear in an except* block",
            (-1, 0, None, -1, 0),
        ),
        (
            "while True:\n try: pass\n except* ValueError:\n  with cm(): break\n",
            "'break', 'continue' and 'return' cannot appear in an except* block",
            (-1, 0, None, -1, 0),
        ),
        (
            "while True:\n try: pass\n except* ValueError:\n  with cm(): continue\n",
            "'break', 'continue' and 'return' cannot appear in an except* block",
            (-1, 0, None, -1, 0),
        ),
        ("break\n", "'break' outside loop", (1, 1, None, 1, 6)),
        ("é; return 2\n", "'return' outside function", (1, 5, None, 1, 13)),
        (
            'match x:\n case f"a": pass\n',
            "patterns may only match literals and attribute lookups",
            (2, 7, None, 2, 11),
        ),
        (
            'match x:\n case t"a": pass\n',
            "patterns may only match literals and attribute lookups",
            (2, 7, None, 2, 11),
        ),
    )
    for source, message, location in cases:
        for value in (source, ast.parse(source)):
            try:
                compile(value, filename, "exec")
            except SyntaxError as error:
                assert error.args == (message, (filename, *location)), error.args
                assert (
                    error.lineno,
                    error.offset,
                    error.text,
                    error.end_lineno,
                    error.end_offset,
                ) == location
            else:
                raise AssertionError(
                    f"expected code-generator SyntaxError for {source!r}"
                )

    for source, message in (
        ("await f()\n", "'await' outside function"),
        ("def f():\n nonlocal x\n", "no binding for nonlocal 'x' found"),
        ("from __future__ import braces\n", "not a chance"),
        (
            "x = 1\nfrom __future__ import annotations\n",
            "from __future__ imports must occur at the beginning of the file",
        ),
    ):
        try:
            compile(source, filename, "exec")
        except SyntaxError as error:
            assert error.args == (message,), error.args
            assert error.filename == filename and error.lineno >= 1
        else:
            raise AssertionError(
                f"expected an earlier compilation failure for {source!r}"
            )


test_codegen_syntax_error_arguments()


def test_empty_interpolated_literal_location():
    # A backslash-newline token decodes to nothing. It must not extend
    # the source location of the literal preceding a debug interpolation.
    for prefix in ("f", "t"):
        source = prefix + "'''" + "\\\n" + "{ x = !s}'''"
        tree = ast.parse(source, mode="eval")
        literal, interpolation = tree.body.values
        assert literal.value == " x = "
        assert (
            literal.lineno,
            literal.col_offset,
            literal.end_lineno,
            literal.end_col_offset,
        ) == (2, 1, 2, 6)
        assert interpolation.value.id == "x"
        if prefix == "f":
            for variant in (source, tree):
                code = compile(variant, "<string>", "eval")
                loads = [
                    instruction
                    for instruction in dis.get_instructions(code)
                    if instruction.opname == "LOAD_CONST"
                    and instruction.argval == " x = "
                ]
                assert len(loads) == 1
                assert tuple(loads[0].positions) == (2, 2, 1, 6)

        raw = ast.parse("r" + source, mode="eval").body.values[0]
        assert raw.value == "\\\n x = "
        assert raw.lineno == 1


test_empty_interpolated_literal_location()
