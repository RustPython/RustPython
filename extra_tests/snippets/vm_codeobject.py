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


def _reject(co_code, match=None):
    try:
        f.__code__.replace(co_code=co_code)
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
        match="COPY at offset 2 needs 100 stack items, has 0",
    )

    # SWAP 0 is not a legal stack index
    _reject(_instr("NOP") + _instr("SWAP", 0))

    # CALL with more args than the stack holds
    _reject(_instr("NOP") + _instr("CALL", 5) + _caches("CALL"))

# Unchanged replace still works
g = types.FunctionType(f.__code__.replace(), f.__globals__)
assert g() == 1

# marshal round-trip still works
loaded = marshal.loads(marshal.dumps(f.__code__))
h = types.FunctionType(loaded, f.__globals__)
assert h() == 1
