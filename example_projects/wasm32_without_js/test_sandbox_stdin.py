"""Exercise inherited stdin in a frozen WASIp1 build without host_env."""

from __future__ import annotations

import argparse
import subprocess
import tempfile
import textwrap
from pathlib import Path

CASES = (
    (
        b"abcd\nef\n",
        r"""
        raw = sys.stdin.buffer.raw
        assert raw.readinto(bytearray()) == 0
        assert raw.read(0) == b""
        assert sys.stdin.readline(0) == ""
        assert sys.stdin.readline(2) == "ab"
        assert sys.stdin.readline() == "cd\n"
        assert sys.stdin.readline() == "ef\n"
        assert sys.stdin.readline() == ""
        """,
    ),
    (
        "안녕🌍\n끝\r\n".encode(),
        r"""
        assert sys.stdin.read(0) == ""
        assert sys.stdin.read(2) == "안녕"
        assert sys.stdin.readline(1) == "🌍"
        assert next(sys.stdin) == "\n"
        assert sys.stdin.read() == "끝\r\n"
        assert sys.stdin.read() == ""
        """,
    ),
    (
        b"a\xffb\n",
        r"""
        assert sys.stdin.encoding == "utf-8"
        assert sys.stdin.errors == "surrogateescape"
        assert sys.stdin.read() == "a\udcffb\n"
        """,
    ),
    (
        b"one\ntwo\n",
        r"""
        assert sys.stdin.name == "<stdin>"
        assert sys.stdin.fileno() == 0
        assert sys.stdin.mode == "r"
        assert sys.stdin.readable() and not sys.stdin.writable()
        assert not sys.stdin.seekable()
        # Wasmer may expose piped stdin as a character device. The text
        # stream must preserve the runtime's terminal status.
        assert sys.stdin.isatty() == sys.stdin.buffer.raw.isatty()
        assert list(sys.stdin) == ["one\n", "two\n"]
        sys.stdin.close()
        sys.stdin.close()
        assert sys.stdin.closed
        try:
            sys.stdin.read()
        except ValueError:
            pass
        else:
            raise AssertionError("expected closed stdin to reject reads")
        """,
    ),
)


CAPABILITY_CHECK = """
import sys
import io
import _io
assert io.FileIO is _io.FileIO
assert issubclass(io.FileIO, io.RawIOBase)
assert io.FileIO.__new__(io.FileIO).closed
def forbidden_opener(*args):
    raise AssertionError("sandbox dispatched the opener")
for attempt in (
    lambda: io.FileIO(0, "r", closefd=False),
    lambda: io.FileIO("__sandbox_fileio_probe__", "w"),
    lambda: io.FileIO("__sandbox_fileio_probe__", "r", opener=forbidden_opener),
    lambda: open("__sandbox_fileio_probe__", "w"),
):
    try:
        attempt()
    except io.UnsupportedOperation:
        pass
    else:
        raise AssertionError("sandbox accepted host descriptor access")
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wasmer", required=True, type=Path)
    parser.add_argument("--wasi-module", required=True, type=Path)
    args = parser.parse_args()
    command = [
        str(args.wasmer.resolve()),
        "run",
        str(args.wasi_module.resolve()),
        "--",
        "-S",
    ]
    with tempfile.TemporaryDirectory() as cwd:
        for stdin, script in CASES:
            source = (
                CAPABILITY_CHECK
                + textwrap.dedent(script)
                + "\nprint('stdout')\nsys.stderr.write('stderr\\n')\nraise SystemExit(7)"
            )
            result = subprocess.run(
                [*command, "-c", source],
                cwd=cwd,
                input=stdin,
                capture_output=True,
                timeout=90,
            )
            assert (result.returncode, result.stdout, result.stderr) == (
                7,
                b"stdout\n",
                b"stderr\n",
            ), result
            assert not (Path(cwd) / "__sandbox_fileio_probe__").exists()
        # A WASI runtime can report piped stdin as a terminal. Even then
        # the restricted build must start the basic REPL without importing os.
        result = subprocess.run(
            [
                *command,
                "-i",
                "-c",
                CAPABILITY_CHECK + "\nprint('script')",
            ],
            cwd=cwd,
            input=b"print('interactive')\nraise SystemExit(7)\n",
            capture_output=True,
            timeout=90,
        )
        assert result.returncode == 7, result
        assert result.stdout.replace(b">>> ", b"").splitlines() == [
            b"script",
            b"interactive",
        ], result
        assert b"Traceback" not in result.stderr, result
        assert not (Path(cwd) / "__sandbox_fileio_probe__").exists()
    print(f"{len(CASES)} restricted WASI stdin cases and the basic REPL passed")


if __name__ == "__main__":
    main()
