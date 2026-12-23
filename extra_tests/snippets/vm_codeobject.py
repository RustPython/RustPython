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
