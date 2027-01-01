"""Sandbox mode smoke test.

Verifies basic functionality that works in both sandbox and normal mode:
- stdio (print, sys.stdout/stdin/stderr)
- builtin modules (math, json)
- in-memory IO (BytesIO, StringIO)
- FileIO type is importable; its host operations are blocked in sandbox mode
"""

import _io
import io
import json
import math
import sys

# FileIO is part of the public io API in every configuration. Probe the
# embedding capability without opening any real file: the opener must only
# run when host I/O is enabled, and it returns an invalid descriptor.
assert io.FileIO is _io.FileIO
assert issubclass(io.FileIO, io.RawIOBase)
assert io.FileIO.__new__(io.FileIO).closed

opener_calls = []


def invalid_opener(path, flags):
    opener_calls.append((path, flags))
    return -1


try:
    io.FileIO("__sandbox_fileio_probe__", "r", opener=invalid_opener)
except io.UnsupportedOperation:
    SANDBOX = True
    assert not opener_calls
except ValueError:
    SANDBOX = False
    assert len(opener_calls) == 1
else:
    raise AssertionError("invalid opener result was accepted")

if "--sandbox" in sys.argv:
    assert SANDBOX, "sandbox build unexpectedly has host descriptor access"

# stdio
print("1. print works")
assert sys.stdout.writable()
assert sys.stderr.writable()
assert sys.stdin.readable()
assert sys.stdout.fileno() == 1

# math
assert math.pi > 3.14
print("2. math works:", math.pi)

# json
d = json.loads('{"a": 1}')
assert d == {"a": 1}
print("3. json works:", d)

# BytesIO / StringIO
buf = _io.BytesIO(b"hello")
assert buf.read() == b"hello"
sio = _io.StringIO("world")
assert sio.read() == "world"
print("4. BytesIO/StringIO work")

# open() behavior depends on mode
if SANDBOX:
    for attempt in (
        lambda: open("__sandbox_fileio_probe__", "r"),
        lambda: io.FileIO("__sandbox_fileio_probe__", "r"),
        lambda: io.FileIO(0, "r", closefd=False),
    ):
        try:
            attempt()
        except io.UnsupportedOperation:
            pass
        else:
            raise AssertionError("sandbox should reject host I/O")
    print("5. open() and FileIO properly blocked (sandbox)")
else:
    print("5. open() available (host_env)")

# builtins
assert list(range(5)) == [0, 1, 2, 3, 4]
assert sorted([3, 1, 2]) == [1, 2, 3]
print("6. builtins work")

print("All smoke tests passed!", "(sandbox)" if SANDBOX else "(host_env)")
