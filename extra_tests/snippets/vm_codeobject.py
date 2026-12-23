import marshal
import opcode
import sys
import types


def f():
    return 1


def _instr(opname, arg=0):
    return bytes((opcode.opmap[opname], arg))


def _caches(opname):
    n = opcode._inline_cache_entries.get(opname, 0)
    return bytes(n * 2)


def _reject(co_code, match=None, **changes):
    try:
        f.__code__.replace(co_code=co_code, **changes)
    except ValueError as exc:
        if match is not None:
            text = str(exc)
            assert match in text, text
        return
    raise AssertionError("expected ValueError")


def _code(*instrs):
    """Assemble opcode names and (name, arg) pairs, with inline caches."""
    units = b""
    for instr in instrs:
        opname, arg = instr if isinstance(instr, tuple) else (instr, 0)
        units += _instr(opname, arg) + _caches(opname)
    return units


def _run(*instrs, **changes):
    """Run bytecode that is accepted although it cannot work."""
    code = f.__code__.replace(co_code=_code(*instrs), **changes)
    return types.FunctionType(code, globals())()


def _system_error(*instrs, match="invalid bytecode", **changes):
    changes.setdefault("co_stacksize", 10)
    changes.setdefault("co_consts", (1, "a"))
    try:
        _run(*instrs, **changes)
    except SystemError as exc:
        assert match in str(exc), exc
        return
    raise AssertionError("expected SystemError")


# Only RustPython verifies bytecode when a code object is created
if sys.implementation.name == "rustpython":
    # Issue #10014: COPY 100 on an empty stack
    _reject(
        _instr("NOP") + _instr("COPY", 100),
        match="invalid bytecode: stack underflow at offset 2",
    )

    # SWAP 0 is not a legal stack index
    _reject(_instr("NOP") + _instr("SWAP", 0))

    # CALL with more args than the stack holds
    _reject(_instr("NOP") + _instr("CALL", 5) + _caches("CALL"))

    # There must be an instruction to start from
    _reject(b"", match="invalid bytecode: empty instruction stream")

    # Operator 99 does not exist
    _reject(
        _instr("LOAD_SMALL_INT", 1) * 2
        + _instr("BINARY_OP", 99)
        + _caches("BINARY_OP")
        + _instr("RETURN_VALUE"),
        match="invalid bytecode: oparg out of range at offset 4",
        co_stacksize=2,
    )

    # start + size of the first entry overflows, and the second entry targets
    # an offset past the end
    _reject(
        f.__code__.co_code,
        match="invalid bytecode: malformed exception table",
        co_exceptiontable=bytes([0x81, 0x43, *[0x7F] * 4, 0x3F, 0, 0])
        + bytes([0x80, 1, 0x41, 0x23, 0]),
    )

    ONE = ("LOAD_CONST", 0)
    STR = ("LOAD_CONST", 1)
    END = "RETURN_VALUE"
    ROOM = {"co_stacksize": 10, "co_consts": (1, "a")}
    LOCALS = {**ROOM, "co_varnames": ("x", "y"), "co_nlocals": 2}

    # Operands that may be NULL
    _reject(_code("PUSH_NULL", END), match="operand may be NULL at offset 2", **ROOM)
    _reject(_code("PUSH_NULL", ("BUILD_LIST", 1), END), match="NULL", **ROOM)
    _reject(_code("PUSH_NULL", ONE, ONE, ("CALL", 1), END), match="NULL", **ROOM)
    _reject(_code(ONE, ("STORE_FAST_LOAD_FAST", 0x01), END), match="NULL", **LOCALS)
    _reject(_code(("LOAD_FAST_AND_CLEAR", 0), END), match="NULL", **LOCALS)

    # Collections that are updated without a type check
    for opname, operands in (
        ("LIST_APPEND", 1),
        ("LIST_EXTEND", 1),
        ("SET_UPDATE", 1),
        ("MAP_ADD", 2),
    ):
        _reject(
            _code(ONE, *[ONE] * operands, (opname, 1), END),
            match="operand type cannot be proved",
            **ROOM,
        )
    _reject(
        _code(ONE, "PUSH_NULL", ONE, ONE, ONE, ("DICT_MERGE", 1), END),
        match="operand type cannot be proved",
        **ROOM,
    )
    _reject(
        _code(ONE, ONE, ("SET_FUNCTION_ATTRIBUTE", 1), END),
        match="operand type cannot be proved",
        **ROOM,
    )

    # Locals that a stack entry borrows from
    STORE = (ONE, ("STORE_FAST", 0))
    BORROW = ("LOAD_FAST_BORROW", 0)
    for release in (STORE, [("DELETE_FAST", 0)], [("MAKE_CELL", 0)]):
        _reject(
            _code(*STORE, BORROW, *release, END),
            match="released while borrowed",
            **LOCALS,
        )

    # Indices and counts
    _reject(_code(("LOAD_CONST", 2), END), match="constant index", **ROOM)
    _reject(_code(("LOAD_NAME", 0), END), match="name index", **ROOM)
    _reject(_code(("LOAD_FAST", 2), END), match="local variable index", **LOCALS)
    _reject(_code(("LOAD_DEREF", 2), END), match="local variable index", **LOCALS)
    _reject(_code(("COPY_FREE_VARS", 1), ONE, END), match="free variable", **ROOM)
    _reject(_code(ONE, END), match="co_varnames", **{**LOCALS, "co_argcount": 3})
    _reject(_code(ONE, END), match="too many", **{**ROOM, "co_stacksize": 1 << 28})

    # A frame that is not a generator cannot yield
    _reject(_code(ONE, ("YIELD_VALUE", 0), END), match="yield", **ROOM)

    # An inline cache that holds an instruction
    _reject(
        _instr("LOAD_CONST") + _instr("TO_BOOL") + _instr("NOP") * 3 + _instr(END),
        match="inline cache",
        **ROOM,
    )

    # Operand types that are known only at run time
    _system_error(ONE, ("BUILD_STRING", 1), END)
    _system_error(ONE, ONE, ONE, ("DICT_UPDATE", 1), END)
    _system_error(ONE, ONE, "FORMAT_WITH_SPEC", END)
    _system_error(ONE, ONE, ("END_ASYNC_FOR", 3), ONE, END)
    _system_error(ONE, ONE, ONE, ("MATCH_CLASS", 0), END)
    _system_error(("BUILD_MAP", 0), ONE, "MATCH_KEYS", END)
    _system_error(ONE, "MAKE_FUNCTION", END)
    _system_error(STR, "PUSH_NULL", ONE, ("CALL_KW", 0), END)
    _system_error(
        STR,
        "PUSH_NULL",
        ("LOAD_CONST", 2),
        ("CALL_KW", 0),
        END,
        co_consts=(1, "a", ("b",)),
    )
    # Keyword names that are not strings
    for func in (dict, lambda **kwargs: kwargs):
        _system_error(
            ("LOAD_CONST", 0),
            "PUSH_NULL",
            ("LOAD_CONST", 0),
            ("LOAD_CONST", 1),
            ("CALL_KW", 1),
            END,
            match="keyword names",
            co_consts=(func, (1,)),
        )
    for instrs in (
        [("LOAD_DEREF", 0), END],
        [ONE, ("STORE_DEREF", 0), ONE, END],
        [("DELETE_DEREF", 0), ONE, END],
        [("BUILD_MAP", 0), ("LOAD_FROM_DICT_OR_DEREF", 0), END],
    ):
        # The local is unbound, then it holds something other than a cell
        _system_error(*instrs, **LOCALS)
        _system_error(ONE, ("STORE_FAST", 0), *instrs, **LOCALS)

    # A function may get more defaults than it has parameters
    def three_defaults(x):
        return x

    three_defaults.__defaults__ = (1, 2, 3)
    assert three_defaults() == 3

# Unchanged replace still works
g = types.FunctionType(f.__code__.replace(), f.__globals__)
assert g() == 1

# marshal round-trip still works
loaded = marshal.loads(marshal.dumps(f.__code__))
h = types.FunctionType(loaded, f.__globals__)
assert h() == 1


# Locations follow a replaced co_code: 64 code units on the first line, then the
# original instructions with their own lines
def _pad(func):
    code = func.__code__
    return types.FunctionType(
        code.replace(
            co_code=_instr("NOP") * 64 + code.co_code,
            co_linetable=b"\xef\x00" * 8 + code.co_linetable,
        ),
        func.__globals__,
    )


def _raises():
    raise ValueError


try:
    _pad(_raises)()
except ValueError as exc:
    tb = exc.__traceback__.tb_next
    assert tb is not None
    assert tb.tb_lineno == _raises.__code__.co_firstlineno + 1, tb.tb_lineno
else:
    raise AssertionError("expected ValueError")


async def _coro():
    pass


def _make_coro():
    return _coro()


_origin_depth = sys.get_coroutine_origin_tracking_depth()
sys.set_coroutine_origin_tracking_depth(1)
try:
    coro = _pad(_make_coro)()
finally:
    sys.set_coroutine_origin_tracking_depth(_origin_depth)
coro.close()
_line = _make_coro.__code__.co_firstlineno + 1
assert coro.cr_origin == ((__file__, _line, "_make_coro"),), coro.cr_origin
