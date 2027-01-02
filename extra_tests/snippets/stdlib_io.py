import codecs
import errno
import gc
import io
import os
import sys
import threading
from contextlib import contextmanager
from io import (
    BufferedIOBase,
    BufferedRandom,
    BufferedReader,
    BufferedRWPair,
    BufferedWriter,
    BytesIO,
    FileIO,
    IncrementalNewlineDecoder,
    RawIOBase,
    StringIO,
    TextIOWrapper,
)
from tempfile import TemporaryDirectory

from testutils import assert_raises


def test_iobase_optional_closed_and_unsupported():
    for error in (AttributeError, ValueError):

        class Stream(io.IOBase):
            @property
            def closed(self):
                raise error("closed callback")

        stream = Stream()
        if error is AttributeError:
            assert iter(stream) is stream
            assert stream.__enter__() is stream
            assert stream._checkClosed() is None
            assert not stream.isatty()
        else:
            for operation in (
                lambda: iter(stream),
                stream.__enter__,
                stream._checkClosed,
                stream.isatty,
            ):
                with assert_raises(ValueError) as caught:
                    operation()
                assert str(caught.exception) == "closed callback"

    for cls in (io.IOBase, io.RawIOBase, io.BufferedIOBase, io.TextIOBase):
        stream = cls()
        with assert_raises(io.UnsupportedOperation) as caught:
            stream.fileno()
        assert str(caught.exception) == "fileno"

    text = io.TextIOBase()
    assert_raises(TypeError, text.write, b"x")
    with assert_raises(ValueError) as caught:
        text.write("a\0b")
    assert type(caught.exception) is ValueError
    assert str(caught.exception) == "embedded null character"
    assert_raises(UnicodeEncodeError, text.write, "\ud800")
    with assert_raises(io.UnsupportedOperation) as caught:
        text.write("text")
    assert str(caught.exception) == "write"


def test_iobase_finalization_checks_closed():
    for state in (True, False, AttributeError, ValueError):
        events = []

        class Stream(RawIOBase):
            @property
            def closed(self):
                if isinstance(state, type):
                    raise state("closed callback")
                return state

            def close(self):
                events.append(self._finalizing)

        stream = Stream()
        del stream
        gc.collect()
        assert events == ([True] if state is False else [])

    errors = []
    error = OSError("close failed")

    class Broken(RawIOBase):
        def close(self):
            assert self._finalizing is True
            raise error

    original_hook = sys.unraisablehook
    try:
        sys.unraisablehook = lambda event: errors.append(event.exc_value)
        stream = Broken()
        del stream
        gc.collect()
        assert errors == [error]
        error.__traceback__ = None
    finally:
        sys.unraisablehook = original_hook


test_iobase_optional_closed_and_unsupported()
test_iobase_finalization_checks_closed()


def test_textio_late_error_handler():
    # A regular build looks up a handler only when needed; the development-mode
    # check is covered by test_io.test_general.
    if sys.flags.dev_mode or hasattr(sys, "gettotalrefcount"):
        return

    handler = "rustpython_test_textio_late_handler"
    with TextIOWrapper(BytesIO(b"a\xff"), encoding="ascii", errors=handler) as stream:
        assert stream.errors == handler
        with assert_raises(LookupError):
            stream.read()

    data = BytesIO()
    with TextIOWrapper(data, encoding="ascii", errors=handler) as stream:
        assert stream.write("a") == 1
        codecs.register_error(handler, lambda exc: ("?", exc.end))
        assert stream.write("\xe9") == 1
        stream.flush()
        assert data.getvalue() == b"a?"


test_textio_late_error_handler()


# The limit counts from the current position, not from the start of the chunk.
text = TextIOWrapper(BytesIO(b"aaa\nb\nccccc\n"))
assert [text.readline(3) for _ in range(7)] == [
    "aaa",
    "\n",
    "b\n",
    "ccc",
    "cc\n",
    "",
    "",
]

# Overwriting replaces characters, even when their encoded widths differ.
for initial, replacement in (
    ("abc", "é"),
    ("ébc", "a"),
    ("а😀в", "XY"),
    ("a\ud800c", "\udfffé"),
):
    stream = StringIO("prefix:" + initial)
    stream.seek(7)
    assert stream.write(replacement) == len(replacement)
    assert stream.getvalue() == "prefix:" + replacement + initial[len(replacement) :]
    assert stream.tell() == 7 + len(replacement)
    assert stream.read() == initial[len(replacement) :]
    assert stream.tell() == 7 + len(initial)

# tell() must not look past the input that seek() restored.
text = TextIOWrapper(BytesIO("\ra\u20aca\n\U0001f600a".encode("utf-16")), "utf-16")
text._CHUNK_SIZE = 3
assert text.read(1) == "\n"
text.seek(text.tell())
assert text.read(1) == "a"
line_start = text.tell()
assert text.readline() == "\u20aca\n"
line_end = text.tell()
text.seek(line_start)
assert text.readline() == "\u20aca\n"
text.seek(line_end)
assert text.read() == "\U0001f600a"

# Truncation keeps the character position, then pads in characters on writing.
stream = StringIO("é😀abc")
stream.seek(4)
stream.truncate(1)
assert stream.tell() == 4
assert stream.read() == ""
assert stream.tell() == 4
assert stream.write("") == 0
assert stream.getvalue() == "é"
state = stream.__getstate__()
stream = StringIO()
stream.__setstate__(state)
assert stream.tell() == 4
stream.write("Ж")
assert stream.getvalue() == "é\0\0\0Ж"
assert stream.tell() == 5


def test_stringio_write_buffer_overflow():
    for position, message in (
        (sys.maxsize, "new position too large"),
        (sys.maxsize - 1, "new buffer size too large"),
        (sys.maxsize // 2, "new buffer size too large"),
    ):
        stream = StringIO("é", newline=None)
        stream.seek(position)
        # The translated CRLF adds one code point and observes the newline,
        # but an overflow must not change the buffer or stream position.
        with assert_raises(OverflowError) as exc:
            stream.write("\r\n")
        assert str(exc.exception) == message
        assert stream.tell() == position
        assert stream.getvalue() == "é"
        assert stream.newlines == "\r\n"
        assert stream.write("") == 0
        stream.seek(0)
        assert stream.write("😀") == 1
        assert stream.getvalue() == "😀"


test_stringio_write_buffer_overflow()


def test_bytesio_init_and_writelines_use_native_write():
    class Stream(BytesIO):
        def write(self, data):
            raise AssertionError("native BytesIO operations must not dispatch to write")

    class Buffer:
        def __buffer__(self, flags):
            seen.append((stream.getvalue(), stream.tell()))
            return memoryview(b"new")

    stream = Stream(b"old")
    stream.seek(2)
    seen = []
    with stream.getbuffer():
        with assert_raises(BufferError):
            stream.__init__(Buffer())
        assert seen == []
        assert (stream.getvalue(), stream.tell()) == (b"old", 2)

    stream.__init__(Buffer())
    assert seen == [(b"", 0)]
    assert (stream.getvalue(), stream.tell()) == (b"new", 0)

    with assert_raises(TypeError):
        stream.__init__(123)
    assert (stream.getvalue(), stream.tell()) == (b"", 0)
    stream.writelines((b"a", Buffer()))
    assert seen[-1] == (b"a", 1)
    assert stream.getvalue() == b"anew"

    stream.close()
    stream.__init__(None)
    assert stream.closed
    with assert_raises(ValueError):
        stream.__init__(bytearray(b"new"))
    assert stream.closed
    stream.__init__(b"new")
    assert (stream.getvalue(), stream.tell()) == (b"new", 0)


test_bytesio_init_and_writelines_use_native_write()


def test_bytesio_buffer_exporter():
    import _io
    import weakref

    stream = BytesIO(b"abcd")
    first = stream.getbuffer()
    second = stream.getbuffer()
    exporter = first.obj
    assert type(exporter) is _io._BytesIOBuffer
    assert exporter is not stream
    assert second.obj is not exporter
    with first[1:] as sliced:
        assert sliced.obj is exporter
    del sliced
    assert bytes(exporter) == b"abcd"

    # An independently acquired view retains the source's export count.
    with memoryview(exporter) as another:
        assert another.obj is exporter
        first.release()
        second.release()
        another[0] = ord("z")
        with assert_raises(BufferError) as caught:
            stream.close()
        assert (
            str(caught.exception)
            == "Existing exports of data: object cannot be re-sized"
        )
        assert not stream.closed

    # A retained exporter can acquire the owner's current storage after the
    # previous views are released, including after the stream has resized.
    stream.seek(0)
    assert stream.write(b"longer") == 6
    with memoryview(exporter) as another, stream.getbuffer() as other:
        assert bytes(another) == b"longer"
        stream.seek(0)
        # Distinct exporters can reference the same underlying buffer.
        assert stream.readinto(other[1:]) == 5
        assert bytes(another) == b"llonge"
        another[1:] = other[:-1]
        assert bytes(another) == b"lllong"
        assert another == other

    ref = weakref.ref(stream)
    del stream
    gc.collect()
    assert ref() is not None
    with memoryview(exporter) as another:
        assert bytes(another) == b"lllong"
    del another, other, first, second, exporter
    gc.collect()
    assert ref() is None

    # Both in-memory stream types can have cycles in their instance dict.
    for cls in (BytesIO, StringIO):
        stream = cls()
        assert gc.is_tracked(stream)
        stream.cycle = stream
        ref = weakref.ref(stream)
        del stream
        gc.collect()
        assert ref() is None

    # The exporter also participates in GC after all views are released.
    stream = BytesIO(b"cycle")
    with stream.getbuffer() as view:
        stream.exporter = view.obj
    del view
    ref = weakref.ref(stream)
    del stream
    gc.collect()
    assert ref() is None


test_bytesio_buffer_exporter()


def test_bytesio_storage_allocation_and_reuse():
    # The logical size can be smaller than the retained native allocation.
    # A full read reuses the backing bytes only once both sizes agree.
    initial = bytes(range(8))
    for mode in ("chunks", "truncate", "init", "setstate", "export"):
        stream = BytesIO(initial if mode != "chunks" else b"")
        if mode == "chunks":
            stream.write(b"ab")
            stream.write(b"c")
            expected = b"abc"
        elif mode == "truncate":
            stream.truncate(5)
            stream.write(b"12345")
            expected = b"12345"
        elif mode == "init":
            stream.__init__()
            stream.write(b"abc")
            expected = b"abc"
        elif mode == "setstate":
            stream.__setstate__((b"abc", 0, None))
            expected = b"abc"
        else:
            stream.truncate(5)
            view = stream.getbuffer()
            assert bytes(view) == initial[:5]
            view.release()
            expected = initial[:5]
        for read in ("read", "read1", "readline"):
            stream.seek(0)
            result = getattr(stream, read)()
            assert result == expected
            assert stream.getvalue() is result, mode
        assert initial == bytes(range(8))

    # Reset and moderate shrink preserve the original bytes reference until
    # an operation actually needs a writable or exact-length allocation.
    stream = BytesIO(initial)
    count = sys.getrefcount(initial)
    stream.__init__()
    assert sys.getrefcount(initial) == count
    assert stream.getvalue() == b""
    stream.__init__(initial)
    stream.truncate(5)
    assert sys.getrefcount(initial) == count
    assert stream.getvalue() == initial[:5]


test_bytesio_storage_allocation_and_reuse()


def test_bytesio_readinto_overlapping_exports():
    class Buffer:
        def __init__(self, stream, view):
            self.stream = stream
            self.view = view
            self.release_position = None

        def __buffer__(self, flags):
            return self.view

        def __release_buffer__(self, view):
            self.release_position = self.stream.tell()

    initial = b"01234567"
    for position in (*range(len(initial) + 2), sys.maxsize):
        for start in range(len(initial) + 1):
            for end in range(start, len(initial) + 1):
                for wrapped in (False, True):
                    stream = BytesIO(initial)
                    stream.seek(position)
                    with stream.getbuffer() as view, view[start:end] as target:
                        expected = bytearray(initial)
                        part = initial[position : position + len(target)]
                        expected[start : start + len(part)] = part
                        dest = Buffer(stream, target) if wrapped else target
                        assert stream.readinto(dest) == len(part)
                        assert stream.tell() == position + len(part)
                        assert bytes(view) == expected
                        if wrapped:
                            assert dest.release_position == position + len(part)

    # Casts preserve offsets in bytes rather than element counts.
    stream = BytesIO(initial)
    with stream.getbuffer() as view, view[2:6].cast("H") as target:
        assert stream.readinto(target) == 4
        assert bytes(view) == b"01012367"


test_bytesio_readinto_overlapping_exports()


def test_bytesio_readinto_overlapping_exports_memory():
    # Only Linux provides VmSize through /proc; use a child so the address
    # space limit cannot affect unrelated tests.
    if sys.platform != "linux" or not os.path.isfile("/proc/self/status"):
        return

    import subprocess

    subprocess.run(
        [
            sys.executable,
            "-B",
            "-c",
            """
import resource
from io import BytesIO

size = 32 * 1024 * 1024
with BytesIO(b'x' * size) as stream, stream.getbuffer() as view:
    with open('/proc/self/status') as status:
        vm_size = int(next(line.split()[1] for line in status
                           if line.startswith('VmSize:'))) * 1024
    soft, hard = resource.getrlimit(resource.RLIMIT_AS)
    limit = vm_size + 8 * 1024 * 1024
    if soft != resource.RLIM_INFINITY:
        limit = min(limit, soft)
    resource.setrlimit(resource.RLIMIT_AS, (limit, hard))
    try:
        for remaining in (0, 1, 1024, size):
            stream.seek(size - remaining)
            assert stream.readinto(view) == remaining
            assert stream.tell() == size
    finally:
        resource.setrlimit(resource.RLIMIT_AS, (soft, hard))
""",
        ],
        timeout=30,
        check=True,
    )


test_bytesio_readinto_overlapping_exports_memory()


def test_buffered_stream_raw_cycles():
    import weakref

    class Raw(BytesIO):
        pass

    for cls in (BufferedReader, BufferedWriter, BufferedRandom, BufferedRWPair):
        # A buffered stream can be reachable from either of its raw streams.
        for kind in (
            ("reader", "writer", "shared") if cls is BufferedRWPair else ("reader",)
        ):
            reader = Raw(b"abc")
            writer = reader if kind == "shared" else Raw()
            stream = cls(reader, writer) if cls is BufferedRWPair else cls(reader)
            assert gc.is_tracked(stream)
            owner = writer if kind == "writer" else reader
            owner.cycle = stream
            ref = weakref.ref(stream)
            owner_ref = weakref.ref(owner)
            # An externally reachable stream keeps its raw owner alive.
            del owner, reader, writer
            gc.collect()
            assert owner_ref() is not None
            del stream
            gc.collect()
            assert ref() is None
            assert owner_ref() is None


test_buffered_stream_raw_cycles()


def test_memory_stream_state_snapshot():
    for stream in (StringIO(), BytesIO()):
        assert stream.__getstate__()[-1] is None
        attrs = stream.__dict__
        snapshot = stream.__getstate__()[-1]
        assert snapshot == {}
        assert snapshot is not attrs

        stream.nested = []
        snapshot = stream.__getstate__()[-1]
        assert snapshot["nested"] is stream.nested
        snapshot["other"] = 1
        assert "other" not in attrs


def test_stringio_restore_state():
    stream = StringIO()
    attrs = {"keep": 1}
    stream.__setstate__((None, None, 2, attrs, "future extension"))
    assert stream.getvalue() == ""
    assert stream.tell() == 2
    assert stream.__dict__ is attrs

    stream.__setstate__(("a\r\nb\r", None, 3, {"added": 2}))
    assert stream.getvalue() == "a\r\nb\r"
    assert stream.tell() == 3
    assert stream.newlines == ("\r", "\r\n")
    assert stream.__dict__ is attrs
    assert attrs == {"keep": 1, "added": 2}

    class IndexOnly:
        def __index__(self):
            raise AssertionError("restore must not call __index__")

    for position, error_type in ((-1, ValueError), (IndexOnly(), TypeError)):
        with assert_raises(error_type):
            stream.__setstate__(("new\r", None, position, {"ignored": True}))
        assert stream.__getstate__() == ("new\r", None, 0, attrs)
        assert stream.newlines == "\r"

    stream.close()
    with assert_raises(ValueError) as error:
        stream.__setstate__([])
    assert str(error.exception) == "I/O operation on closed file"


test_memory_stream_state_snapshot()
test_stringio_restore_state()


def test_buffered_and_text_reduction_uses_object():
    import copyreg

    stream_types = (BufferedReader, BufferedWriter, BufferedRandom, TextIOWrapper)
    for base in (*stream_types, BufferedRWPair):
        assert base.__new__ is object.__new__
        assert base.__reduce_ex__ is object.__reduce_ex__
        assert type(object.__new__(base)) is base

        class State(base):
            def __getstate__(self):
                return ("state",)

            def __getnewargs_ex__(self):
                return ("newarg",), {"keyword": "value"}

        stream = object.__new__(State)
        for protocol in (-1, 0, 1):
            assert stream.__reduce_ex__(protocol) == (
                copyreg._reconstructor,
                (State, object, None),
                ("state",),
            )
        for protocol in (2, 3, 4, 5, 6):
            assert stream.__reduce_ex__(protocol) == (
                copyreg.__newobj_ex__,
                (State, ("newarg",), {"keyword": "value"}),
                ("state",),
                None,
                None,
            )

        class Override(base):
            def __reduce__(self):
                return (str, ("custom",))

        stream = object.__new__(Override)
        for protocol in (-1, 0, 1, 2, 5):
            assert stream.__reduce_ex__(protocol) == (str, ("custom",))
        with assert_raises(OverflowError):
            stream.__reduce_ex__(1 << 40)

    for base in stream_types:
        stream = base(BytesIO())
        for protocol in (-1, 0, 1, 2, 5):
            with assert_raises(TypeError) as error:
                stream.__reduce_ex__(protocol)
            assert str(error.exception) == f"cannot pickle '{base.__name__}' instances"

    pair = BufferedRWPair(BytesIO(), BytesIO())
    for protocol in (-1, 0, 1):
        assert pair.__reduce_ex__(protocol) == (
            copyreg._reconstructor,
            (BufferedRWPair, object, None),
        )
    for protocol in (2, 5):
        assert_raises(TypeError, pair.__reduce_ex__, protocol)


test_buffered_and_text_reduction_uses_object()


# Test that IOBase.isatty() raises ValueError when called on a closed file.
# Minimal subclass that inherits IOBase.isatty() without overriding it.
class MinimalRaw(RawIOBase):
    def readinto(self, b):
        return 0


f = MinimalRaw()
assert not f.closed
assert not f.isatty()  # open file: should return False

f.close()
assert f.closed

with assert_raises(ValueError):
    f.isatty()


# A callback may return an index object. Distinguish errors it raises from a
# successful conversion whose integer does not fit in a Py_ssize_t.
class ReadWriteCount:
    def __index__(self):
        return sys.maxsize + 1


class CallbackOverflow:
    def __index__(self):
        raise OverflowError("callback overflow")


class CountRaw(RawIOBase):
    def readable(self):
        return True

    def writable(self):
        return True

    def readinto(self, buffer):
        return self.result

    def write(self, data):
        return self.result


for count, conversion_error, message in (
    (
        ReadWriteCount(),
        ValueError,
        "cannot fit 'ReadWriteCount' into an index-sized integer",
    ),
    (CallbackOverflow(), OverflowError, "callback overflow"),
):
    raw = CountRaw()
    raw.result = count
    with assert_raises(conversion_error) as err:
        raw.read(1)
    assert str(err.exception) == message

    with BufferedReader(CountRaw(), 1) as reader:
        reader.raw.result = count
        with assert_raises(OSError) as err:
            reader.read(1)
        assert str(err.exception) == "raw readinto() failed"
        cause = err.exception.__cause__
        assert type(cause) is conversion_error
        assert str(cause) == message
        assert err.exception.__context__ is cause

    with io.BufferedWriter(CountRaw(), 2) as writer:
        writer.raw.result = count
        writer.write(b"x")
        try:
            with assert_raises(OSError) as err:
                writer.flush()
            assert str(err.exception) == (
                "raw write() returned invalid length -1 (should have been between 0 and 1)"
            )
            assert err.exception.__cause__ is None
        finally:
            writer.raw.result = 1


class Gh6588:
    def __init__(self):
        self.textio = None
        self.closed = False

    def writable(self):
        return True

    def readable(self):
        return False

    def seekable(self):
        return False

    def write(self, data):
        self.textio.reconfigure(encoding="utf-8")
        return len(data)


raw = Gh6588()
textio = TextIOWrapper(raw, encoding="utf-8", write_through=True)
raw.textio = textio
with assert_raises(AttributeError):
    textio.writelines(["x"])


def test_textio_reconfigure():
    import struct
    from io import UnsupportedOperation

    # reconfigure distinguishes an explicitly supplied value from omission.
    with TextIOWrapper(BytesIO(), encoding="ascii", errors="replace") as stream:
        stream.reconfigure(encoding="ascii")
        assert stream.errors == "strict"
        with assert_raises(UnicodeEncodeError):
            stream.write("é")

    for options in ({"encoding": "ascii"}, {"errors": "replace"}, {"newline": None}):
        with TextIOWrapper(
            BytesIO(b"abc"), encoding="ascii", errors="replace"
        ) as stream:
            assert stream.read(1) == "a"
            with assert_raises(UnsupportedOperation):
                stream.reconfigure(**options)
            stream.reconfigure(encoding=None, errors=None, line_buffering=True)
            assert stream.line_buffering is True
            assert stream.read() == "bc"
            stream.reconfigure(**options)

    class RecordingFlush(TextIOWrapper):
        flush_count = 0

        def flush(self):
            self.flush_count += 1
            return super().flush()

    with RecordingFlush(BytesIO(), encoding="ascii") as stream:
        stream.reconfigure()
        assert stream.flush_count == 1

    class FlushError(Exception):
        pass

    class FailingFlush(RecordingFlush):
        fail = True

        def flush(self):
            if self.fail:
                raise FlushError
            return super().flush()

    for name in ("encoding", "errors"):
        options = {name: "\udcfe"}
        with RecordingFlush(BytesIO(b"abc"), encoding="ascii") as stream:
            assert stream.read(1) == "a"
            with assert_raises(UnsupportedOperation):
                stream.reconfigure(**options)
            assert stream.flush_count == 0

        stream = FailingFlush(BytesIO(), encoding="ascii")
        try:
            with assert_raises(FlushError):
                stream.reconfigure(**options)
        finally:
            stream.fail = False
            stream.close()

    with RecordingFlush(BytesIO(), encoding="ascii") as stream:
        errors = "\udcff"
        encoding = "\udcfe"
        try:
            stream.reconfigure(encoding=encoding, errors=errors)
        except UnicodeEncodeError as error:
            assert error.object == encoding
        else:
            raise AssertionError("expected UnicodeEncodeError")
        assert stream.flush_count == 1

    for encoding in ("locale\0", "no-such-codec"):
        with RecordingFlush(BytesIO(), encoding="ascii") as stream:
            with assert_raises(UnicodeEncodeError) as caught:
                stream.reconfigure(encoding=encoding, errors="\udcff")
            assert caught.exception.object == "\udcff"
            assert stream.flush_count == 1
            assert stream.encoding == "ascii"

    # Codec calls see C-string prefixes, but the wrapper exposes the
    # original Python strings. Exact "locale" is a separate sentinel.
    with TextIOWrapper(BytesIO(b"a\xffb"), encoding="ascii") as stream:
        stream.reconfigure(encoding="ascii\0suffix", errors="ignore\0suffix")
        assert stream.encoding == "ascii\0suffix"
        assert stream.errors == "ignore\0suffix"
        assert stream.read() == "ab"

    with TextIOWrapper(BytesIO(), encoding="utf-8") as stream:
        for encoding, prefix in (
            ("locale\0suffix", "locale"),
            ("badcodec\0suffix", "badcodec"),
        ):
            with assert_raises(LookupError, _msg=f"unknown encoding: {prefix}"):
                stream.reconfigure(encoding=encoding)
        assert stream.encoding == "utf-8"

    with TextIOWrapper(BytesIO(b"\xff"), encoding="ascii") as stream:
        stream.reconfigure(errors="rustpython-no-such-handler")
        assert stream.errors == "rustpython-no-such-handler"
        with assert_raises(LookupError):
            stream.read()

    class WideIndex:
        def __index__(self):
            return 1 << 32

    with TextIOWrapper(BytesIO(), encoding="ascii") as stream:
        for flag in ("line_buffering", "write_through"):
            if struct.calcsize("l") > 4:
                stream.reconfigure(**{flag: WideIndex()})
                assert getattr(stream, flag) is True
            else:
                with assert_raises(
                    OverflowError, _msg="Python int too large to convert to C long"
                ):
                    stream.reconfigure(**{flag: WideIndex()})


test_textio_reconfigure()


def test_text_chunk_size_protocol():
    text = TextIOWrapper(BytesIO())
    assert_raises(ValueError, setattr, text, "_CHUNK_SIZE", -1)
    assert_raises(TypeError, setattr, text, "_CHUNK_SIZE", 1.5)

    class IndexSize:
        def __init__(self):
            self.called = False

        def __index__(self):
            self.called = True
            return 16

    text._CHUNK_SIZE = IndexSize()
    assert text._CHUNK_SIZE == 16

    for name in ("OversizedChunkSize", "X" * 250, "é" * 250):
        size_type = type(name, (), {"__index__": lambda self: 2**100})
        short_name = name.encode("utf-8")[:200].decode("utf-8")
        with assert_raises(ValueError) as error:
            text._CHUNK_SIZE = size_type()
        assert str(error.exception) == (
            f"cannot fit '{short_name}' into an index-sized integer"
        )

    detached = TextIOWrapper(BytesIO())
    detached.detach()
    uninitialized = TextIOWrapper.__new__(TextIOWrapper)
    unattached = (
        (uninitialized, "I/O operation on uninitialized object"),
        (detached, "underlying buffer has been detached"),
    )
    size = IndexSize()
    for (stream, message), value in zip(unattached, (size, 16), strict=True):
        with assert_raises(ValueError) as error:
            stream._CHUNK_SIZE = value
        assert str(error.exception) == message
    assert not size.called

    # CPython 3.15.0 checks attachment before deletion, unlike 3.15.2.
    legacy = sys.implementation.name == "cpython" and sys.version_info[:3] == (3, 15, 0)
    for stream, state_error in ((text, None), *unattached):
        if legacy and state_error is not None:
            with assert_raises(ValueError) as error:
                del stream._CHUNK_SIZE
            assert str(error.exception) == state_error
        else:
            with assert_raises(AttributeError) as error:
                del stream._CHUNK_SIZE
            assert str(error.exception) == (
                "cannot delete attribute"
                if legacy
                else "attribute '_CHUNK_SIZE' of '_io.TextIOWrapper' objects cannot be deleted"
            )

    for name in ("ChunkWrapper", "€" * 34):
        with type(name, (TextIOWrapper,), {})(BytesIO()) as stream:
            with assert_raises(AttributeError) as error:
                del stream._CHUNK_SIZE
            short_name = name.encode("utf-8")[:100].decode("utf-8", "ignore")
            assert str(error.exception) == (
                "cannot delete attribute"
                if legacy
                else f"attribute '_CHUNK_SIZE' of '{short_name}' objects cannot be deleted"
            )


test_text_chunk_size_protocol()


# A buffer size or read size that cannot be allocated is a MemoryError, not an
# aborted process.
assert_raises(MemoryError, lambda: BufferedReader(BytesIO(b"a"), buffer_size=2**62))
assert_raises(MemoryError, lambda: BufferedReader(BytesIO(b"a")).read(2**62))


def _text_cookie(
    start_pos=0,
    dec_flags=0,
    bytes_to_feed=0,
    chars_to_skip=0,
    need_eof=0,
    bytes_to_skip=0,
):
    packed = (
        start_pos.to_bytes(8, "little", signed=True)
        + dec_flags.to_bytes(4, "little", signed=True)
        + bytes_to_feed.to_bytes(4, "little", signed=True)
        + chars_to_skip.to_bytes(4, "little", signed=True)
        + bytes([need_eof])
        + bytes_to_skip.to_bytes(4, "little", signed=True)
    )
    return int.from_bytes(packed, "little")


def test_text_position_checks_attachment_and_closed_first():
    from io import UnsupportedOperation

    class NoSeek(BytesIO):
        def seekable(self):
            return False

    for raw_type in (BytesIO, NoSeek):
        for state in ("closed", "detached"):
            raw = raw_type()
            stream = TextIOWrapper(raw, encoding="utf-8")
            if state == "closed":
                raw.close()
                message = "I/O operation on closed file."
            else:
                assert stream.detach() is raw
                message = "underlying buffer has been detached"
            for operation in (stream.tell, lambda: stream.seek(0, 99)):
                with assert_raises(ValueError) as error:
                    operation()
                assert str(error.exception) == message
            raw.close()

    with TextIOWrapper(NoSeek()) as stream:
        for operation in (stream.tell, lambda: stream.seek(0, 99)):
            with assert_raises(UnsupportedOperation):
                operation()

    class ClosedText(TextIOWrapper):
        @property
        def closed(self):
            return True

    with BytesIO() as raw:
        stream = ClosedText(raw)
        for operation in (stream.tell, lambda: stream.seek(0)):
            with assert_raises(ValueError) as error:
                operation()
            assert str(error.exception) == "I/O operation on closed file."


def test_textio_attribute_state():
    stream = io.TextIOWrapper.__new__(io.TextIOWrapper)

    def check_uninitialized():
        assert stream.closed is True
        with assert_raises(ValueError) as exc:
            stream.newlines
        assert str(exc.exception) == "I/O operation on uninitialized object"

    check_uninitialized()

    class Buffer(io.BytesIO):
        @property
        def closed(self):
            return self.closed_value

    buffer = Buffer(b"a\rb\n")
    buffer.closed_value = False
    stream.__init__(buffer, encoding="utf-8", newline="")
    assert stream.read() == "a\rb\n"
    assert stream.newlines == ("\r", "\n")
    marker = object()
    buffer.closed_value = marker
    assert stream.closed is marker
    buffer.closed_value = False

    assert stream.detach() is buffer
    for attr in ("closed", "newlines"):
        with assert_raises(ValueError) as exc:
            getattr(stream, attr)
        assert str(exc.exception) == "underlying buffer has been detached"

    with assert_raises(LookupError):
        stream.__init__(io.BytesIO(), encoding="unknown-textio-test-codec")
    check_uninitialized()


test_textio_attribute_state()


def test_textio_operations_respect_subclass_closed():
    class Wrapper(TextIOWrapper):
        closed_checks = 0
        closed_result = False

        @property
        def closed(self):
            self.closed_checks += 1
            if isinstance(self.closed_result, Exception):
                raise self.closed_result
            return self.closed_result

    operations = (
        ("read", (1,)),
        ("readline", ()),
        ("write", ("x",)),
        ("reconfigure", ()),
        ("flush", ()),
        ("truncate", ()),
    )
    for name, args in operations:
        with Wrapper(BytesIO(b"data"), encoding="utf-8") as stream:
            method = getattr(stream, name)
            checks_before = stream.closed_checks
            try:
                stream.closed_result = True
                with assert_raises(ValueError) as caught:
                    method(*args)
                assert str(caught.exception) == "I/O operation on closed file."

                error = LookupError("closed lookup failed")
                stream.closed_result = error
                with assert_raises(LookupError) as caught:
                    method(*args)
                assert caught.exception is error
                assert stream.closed_checks == checks_before + 2
            finally:
                stream.closed_result = False


test_textio_operations_respect_subclass_closed()


def test_textio_finalizing_controls_close_warning():
    class Buffer(BytesIO):
        def _dealloc_warn(self, source):
            self.events.append(("warn", source, source._finalizing))

        def flush(self):
            self.events.append(("flush",))
            return super().flush()

        def close(self):
            if not self.closed:
                self.events.append(("close",))
            return super().close()

    class Wrapper(TextIOWrapper):
        pass

    for cls in (TextIOWrapper, Wrapper):
        for flag in (False, True):
            buffer = Buffer()
            buffer.events = []
            stream = cls(buffer)
            assert stream._finalizing is False
            stream._finalizing = flag
            with assert_raises(TypeError):
                stream._finalizing = 1
            with assert_raises(TypeError):
                del stream._finalizing
            assert stream._finalizing is flag
            stream.close()
            expected = [("warn", stream, True)] if flag else []
            assert buffer.events == expected + [("flush",), ("close",)]


test_textio_finalizing_controls_close_warning()


def test_text_isatty_forwards_without_closed_check():
    calls = []
    sentinel = object()

    class Terminal(BytesIO):
        @property
        def closed(self):
            calls.append("closed")
            return super().closed

        def isatty(self):
            calls.append("isatty")
            return sentinel

    raw = Terminal()
    stream = TextIOWrapper(raw)
    for closed in (False, True):
        if closed:
            raw.close()
        calls.clear()
        assert stream.isatty() is sentinel
        assert calls == ["isatty"]


test_text_position_checks_attachment_and_closed_first()
test_text_isatty_forwards_without_closed_check()


# A cookie names a position both in characters and in bytes, and everything
# read back from it indexes what was decoded, so a position past the end is
# refused rather than stored.
for _bad in (
    _text_cookie(bytes_to_feed=10, chars_to_skip=1000, bytes_to_skip=0),
    _text_cookie(bytes_to_feed=10, chars_to_skip=100000, bytes_to_skip=3),
    _text_cookie(bytes_to_feed=10, chars_to_skip=1, bytes_to_skip=1000),
):
    _textio = TextIOWrapper(BytesIO(b"hello world " * 20), encoding="utf-8")
    _textio.read(1)
    try:
        _textio.seek(_bad)
    except (OSError, OverflowError):
        pass
    else:
        assert _textio.read(50) is not None
        _textio.tell()


def test_delegated_io_results():
    flush_result = object()
    close_result = object()

    class ResultBuffer(BytesIO):
        def flush(self):
            super().flush()
            return flush_result

        def close(self):
            super().close()
            return close_result

    reader = BufferedReader(ResultBuffer())
    assert reader.flush() is flush_result
    reader.close()

    text = TextIOWrapper(ResultBuffer(), encoding="utf-8")
    assert text.close() is close_result
    assert text.close() is None

    # IOBase.__exit__ forwards close's result, including its truth value.
    with BufferedReader(ResultBuffer()):
        raise RuntimeError("close returns a truthy value")


test_delegated_io_results()


def test_abstract_io_variadic_methods_reject_keywords():
    import io

    calls = []

    class ExitProbe(io.IOBase):
        def close(self):
            calls.append("close")
            return sentinel

    sentinel = object()
    stream = ExitProbe()
    raw = io.RawIOBase()

    for method in (raw.readinto, raw.write):
        assert_raises(NotImplementedError, method)
        assert_raises(NotImplementedError, method, None, None)
        assert_raises(TypeError, method, unexpected=True)
        assert_raises(TypeError, method, None, unexpected=True)

    assert_raises(TypeError, stream.__exit__, unexpected=True)
    assert_raises(TypeError, io.IOBase.__exit__, stream, None, unexpected=True)
    assert not calls
    assert stream.__exit__() is sentinel
    assert stream.__exit__(None, None, None, None) is sentinel
    assert calls == ["close", "close"]


test_abstract_io_variadic_methods_reject_keywords()


def test_iobase_internal_closed_marker():
    class Marker:
        def __bool__(self):
            raise AssertionError("the marker is checked by presence")

    for marker in (False, None, Marker()):
        stream = io.IOBase()
        stream.__IOBase_closed = marker
        assert stream.closed is True
        with assert_raises(ValueError):
            stream.flush()

    for fail_flush, fail_store in ((True, False), (False, True), (True, True)):
        flush_error = ValueError("flush")
        store_error = AttributeError("closed marker")
        calls = []

        class Stream(io.IOBase):
            def flush(self):
                calls.append("flush")
                if fail_flush:
                    raise flush_error

            def __setattr__(self, name, value):
                if name == "__IOBase_closed":
                    calls.append(name)
                    if fail_store:
                        raise store_error
                super().__setattr__(name, value)

        stream = Stream()
        expected = store_error if fail_store else flush_error
        try:
            with assert_raises(type(expected)) as exc:
                stream.close()
            assert exc.exception is expected
            assert calls == ["flush", "__IOBase_closed"]
            assert stream.closed is (not fail_store)
            if fail_flush and fail_store:
                assert exc.exception.__context__ is flush_error
        finally:
            object.__setattr__(stream, "__IOBase_closed", True)


test_iobase_internal_closed_marker()


# Reinitialization releases arguments after unlocking the stream.
for _type, _content in ((BytesIO, b"hello"), (StringIO, "hello")):
    _stream = _type(_content)
    _stream.close()
    _stream.__init__(_content)
    assert not _stream.closed
    assert _stream.getvalue() == _content

    class ClosingValue(type(_content)):
        def __del__(self):
            _stream.close()

    _stream.__init__(ClosingValue(_content))
    assert _stream.closed


_stream = BytesIO(b"old")
_released_values = []


class ClosingBuffer:
    def __buffer__(self, flags):
        return memoryview(b"new")

    def __release_buffer__(self, view):
        _released_values.append(_stream.getvalue())
        _stream.close()


_stream.__init__(ClosingBuffer())
assert _released_values == [b"new"]
assert _stream.closed


def test_text_iteration_readline_contract():
    calls = []

    class Text(str):
        def __bool__(self):
            raise AssertionError("iteration must not truth-test readline()")

    class Reader(TextIOWrapper):
        def readline(self):
            calls.append("readline")
            return self.result

    with Reader(BytesIO()) as stream:
        stream.result = 42
        with assert_raises(OSError) as error:
            next(stream)
        assert str(error.exception) == (
            "readline() should have returned a str object, not 'int'"
        )

        stream.result = Text("line")
        assert next(stream) is stream.result
        stream.result = Text("")
        with assert_raises(StopIteration):
            next(stream)
        assert stream.tell() == 0

    stream = Reader(BytesIO())
    with stream.detach():
        calls.clear()
        for operation in (lambda: next(stream), lambda: stream._CHUNK_SIZE):
            with assert_raises(ValueError) as error:
                operation()
            assert str(error.exception) == "underlying buffer has been detached"
        assert calls == []


@contextmanager
def ascii_codec(name, decoder, encoder=None):
    if encoder is None:
        encoder = codecs.getincrementalencoder("ascii")

    def search(encoding):
        if encoding == name:
            return codecs.CodecInfo(
                codecs.ascii_encode,
                codecs.ascii_decode,
                incrementalencoder=encoder,
                incrementaldecoder=decoder,
                name=name,
            )

    codecs.register(search)
    try:
        yield name
    finally:
        codecs.unregister(search)


def test_text_codec_factory_order():
    events = []
    factory_error = None
    error_side = None

    class Binary(BytesIO):
        def readable(self):
            events.append("readable")
            return super().readable()

        def writable(self):
            events.append("writable")
            return super().writable()

    def decoder(errors):
        events.append("decoder")
        if error_side == "decoder":
            raise factory_error
        return codecs.getincrementaldecoder("ascii")(errors)

    def encoder(errors):
        events.append("encoder")
        if error_side == "encoder":
            raise factory_error
        return codecs.getincrementalencoder("ascii")(errors)

    with ascii_codec("rustpython_test_io_codec_order", decoder, encoder) as name:
        with TextIOWrapper(Binary(), encoding=name) as text:
            assert events == ["readable", "decoder", "writable", "encoder"]
            events.clear()
            text.reconfigure(encoding=name)
            assert events == ["readable", "decoder", "writable", "encoder"]
            events.clear()
            for error_side, expected_events in (
                ("decoder", ["readable", "decoder"]),
                ("encoder", ["readable", "decoder", "writable", "encoder"]),
            ):
                for error_type in (TypeError, AttributeError, ValueError):
                    factory_error = error_type("incremental factory failed")
                    for operation in (
                        lambda: text.reconfigure(encoding=name),
                        lambda: TextIOWrapper(Binary(), encoding=name),
                    ):
                        events.clear()
                        with assert_raises(error_type) as caught:
                            operation()
                        assert caught.exception is factory_error
                        assert events == expected_events


test_text_codec_factory_order()


def test_text_reconfigure_partial_codec_state():
    raw = BytesIO()
    text = TextIOWrapper(raw, encoding="ascii", newline="\n")
    with assert_raises(LookupError):
        text.reconfigure(encoding="rustpython_missing_io_probe", newline="\r\n")
    assert text.encoding == "ascii"
    text.write("\n")
    text.flush()
    assert raw.getvalue() == b"\r\n"

    class Decoder(codecs.IncrementalDecoder):
        def decode(self, input, final=False):
            return "NEW" if input else ""

        def getstate(self):
            return b"", 0

    class Binary(BytesIO):
        allow_read = True
        allow_write = True

        def readable(self):
            return self.allow_read

        def writable(self):
            return self.allow_write

    for error_side in ("decoder", "encoder", None):
        error = ValueError("factory failed")

        def decoder(errors):
            if error_side == "decoder":
                raise error
            return Decoder(errors)

        def encoder(errors):
            if error_side == "encoder":
                raise error
            return codecs.getincrementalencoder("ascii")(errors)

        with ascii_codec("rustpython_io_partial_codec", decoder, encoder) as name:
            for readable, writable in ((True, True), (False, True), (True, False)):
                raw = Binary(b"x")
                text = TextIOWrapper(raw, encoding="ascii")
                raw.allow_read, raw.allow_write = readable, writable
                failed_decoder = readable and error_side == "decoder"
                failed_encoder = (
                    not failed_decoder and writable and error_side == "encoder"
                )
                if failed_decoder or failed_encoder:
                    with assert_raises(ValueError) as caught:
                        text.reconfigure(encoding=name)
                    assert caught.exception is error
                    assert text.encoding == "ascii"
                else:
                    text.reconfigure(encoding=name)
                    assert text.encoding == name

                if failed_decoder:
                    with assert_raises(io.UnsupportedOperation):
                        text.read()
                else:
                    assert text.read() == ("NEW" if readable else "x")

                if failed_encoder:
                    with assert_raises(io.UnsupportedOperation):
                        text.write("z")
                else:
                    assert text.write("z") == 1
                text.flush()


test_text_reconfigure_partial_codec_state()


def test_text_reconfigure_callback_temporary_lifetimes():
    def run(scenario):
        events = []
        armed = False
        error = RuntimeError("callback failure")

        class Truth:
            def __init__(self, side):
                self.side = side

            def __bool__(self):
                events.append((self.side, "bool"))
                if scenario == self.side + "_error":
                    raise error
                return scenario != self.side + "_false"

            def __del__(self):
                events.append((self.side, "drop"))

        class Position:
            def __eq__(self, other):
                events.append(("position", "compare", other))
                if scenario == "comparison_error":
                    raise error
                return scenario != "nonzero"

            def __del__(self):
                events.append(("position", "drop"))

        class Binary(BytesIO):
            def readable(self):
                if armed:
                    events.append("readable")
                    return Truth("readable")
                return True

            def writable(self):
                if armed:
                    events.append("writable")
                    return Truth("writable")
                return True

            def tell(self):
                if armed:
                    events.append("tell")
                    return Position()
                return super().tell()

        class Encoder(codecs.IncrementalEncoder):
            def encode(self, input, final=False):
                return input.encode("ascii")

            def setstate(self, state):
                events.append(("setstate", state))

        def decoder(errors):
            events.append("decoder")
            return codecs.getincrementaldecoder("ascii")(errors)

        def encoder(errors):
            events.append("encoder")
            return Encoder(errors)

        with ascii_codec("rustpython_io_callback_lifetime", decoder, encoder) as name:
            raw = Binary()
            text = TextIOWrapper(raw, encoding="ascii", newline="\n")
            armed = True
            try:
                if scenario.endswith("_error"):
                    with assert_raises(RuntimeError) as caught:
                        text.reconfigure(encoding=name)
                    assert caught.exception is error
                else:
                    text.reconfigure(encoding=name)
            finally:
                armed = False
                text.close()
            # On exceptional __bool__/__eq__, the Python traceback can own
            # its receiver. Only successful conversions promise the drop
            # before the next operation.
            for side, factory in (("readable", "decoder"), ("writable", "encoder")):
                if side in events and scenario != side + "_error":
                    assert (
                        events.index((side, "drop")) == events.index((side, "bool")) + 1
                    )
                    if factory in events:
                        assert events.index((side, "drop")) < events.index(factory)
            if "tell" in events and scenario != "comparison_error":
                assert (
                    events.index(("position", "drop"))
                    == events.index(("position", "compare", 0)) + 1
                )
                if scenario == "nonzero":
                    assert events.index(("position", "drop")) < events.index(
                        ("setstate", 0)
                    )
                else:
                    assert ("setstate", 0) not in events

    for scenario in (
        "zero",
        "nonzero",
        "comparison_error",
        "readable_false",
        "writable_false",
        "readable_error",
        "writable_error",
    ):
        run(scenario)


test_text_reconfigure_callback_temporary_lifetimes()


def test_text_init_capability_order():
    events = []

    class ProbeError(Exception):
        pass

    class Binary(BytesIO):
        def __getattribute__(self, name):
            if name == "read1":
                record("read1")
            return super().__getattribute__(name)

        def readable(self):
            record("readable")
            return super().readable()

        def writable(self):
            record("writable")
            return super().writable()

        def seekable(self):
            record("seekable")
            return super().seekable()

        def tell(self):
            record("tell")
            return super().tell()

    def record(name):
        events.append(name)
        if name == fail:
            raise ProbeError(name)

    order = ["readable", "writable", "seekable", "read1", "tell"]
    fail = None
    with TextIOWrapper(Binary(), encoding="ascii"):
        assert events == order

    for index, fail in enumerate(order):
        events.clear()
        with assert_raises(ProbeError) as error:
            TextIOWrapper(Binary(), encoding="ascii")
        assert str(error.exception) == fail
        assert events == order[: index + 1]

    # Codec lookup failure wins over user callbacks. Neither probing method
    # lookup nor calling seekable() should have happened yet.
    fail = "read1"
    events.clear()
    with assert_raises(LookupError):
        TextIOWrapper(Binary(), encoding="unknown-textio-test-capability-codec")
    assert events == []


test_text_init_capability_order()


def test_text_chunk_interruption():
    class Raw(BytesIO):
        def __init__(self, error):
            super().__init__(b"ab\ncd")
            self.error = error
            self.calls = 0

        def read1(self, size):
            self.calls += 1
            if self.calls == 1:
                raise self.error
            return super().read1(size)

    for operation in (lambda stream: stream.read(3), TextIOWrapper.readline, next):
        for error in (
            InterruptedError(errno.EINTR, "interrupted"),
            OSError(errno.EIO, "unrelated failure"),
        ):
            raw = Raw(error)
            with TextIOWrapper(raw, encoding="utf-8") as stream:
                if error.errno == errno.EINTR:
                    assert operation(stream) == "ab\n"
                    assert raw.calls == 2
                else:
                    with assert_raises(OSError) as caught:
                        operation(stream)
                    assert caught.exception is error
                    assert raw.calls == 1


def test_text_pending_write_interruption():
    class Binary(BytesIO):
        def __init__(self, error):
            super().__init__()
            self.error = error
            self.writes = []

        def write(self, data):
            self.writes.append(data)
            if len(self.writes) == 1:
                raise self.error
            return super().write(data)

    cases = (
        ({}, "ab", TextIOWrapper.flush, b"ab"),
        ({}, "ab", lambda text: text.read(1), b"ab"),
        ({}, "ab", TextIOWrapper.readline, b"ab"),
        ({}, "ab", TextIOWrapper.tell, b"ab"),
        ({}, "ab", lambda text: text.write("cdef"), b"abcdef"),
        ({}, "", lambda text: text.write("abcd"), b"abcd"),
        ({"write_through": True}, "", lambda text: text.write("ab"), b"ab"),
        ({"line_buffering": True}, "", lambda text: text.write("a\n"), b"a\n"),
    )

    for options, initial, operation, expected in cases:
        for error in (
            InterruptedError(errno.EINTR, "interrupted"),
            OSError(errno.EIO, "unrelated failure"),
        ):
            raw = Binary(error)
            with TextIOWrapper(raw, encoding="utf-8", newline="\n", **options) as text:
                text._CHUNK_SIZE = 4
                text.write(initial)
                if error.errno == errno.EINTR:
                    operation(text)
                    assert raw.writes[0] is raw.writes[1]
                    assert raw.getvalue() == expected
                else:
                    with assert_raises(OSError) as caught:
                        operation(text)
                    assert caught.exception is error
                    assert len(raw.writes) == 1
                    assert raw.getvalue() == b""

    class ReentrantBinary(BytesIO):
        def __init__(self):
            super().__init__()
            self.writes = []

        def write(self, data):
            self.writes.append(data)
            if len(self.writes) == 1:
                text.write("c")
            if len(self.writes) <= 2:
                raise InterruptedError(errno.EINTR, "interrupted")
            return super().write(data)

    raw = ReentrantBinary()
    with TextIOWrapper(raw, encoding="utf-8", newline="\n") as text:
        text.write("ab")
        text.flush()
        assert raw.writes == [b"ab", b"ab", b"ab"]
        assert raw.getvalue() == b"ab"
        text.flush()
        assert raw.writes == [b"ab", b"ab", b"ab", b"c"]
        assert raw.getvalue() == b"abc"


test_text_iteration_readline_contract()
test_text_chunk_interruption()
test_text_pending_write_interruption()


def test_fileio_arguments():
    with TemporaryDirectory() as directory:
        missing = os.path.join(directory, "missing")

        class PathLikeName:
            def __fspath__(self):
                return missing

        for path in (PathLikeName(), missing, os.fsencode(missing)):
            with assert_raises(OSError) as error:
                FileIO(path, "r")
            assert error.exception.filename is path

    with FileIO(__file__, "rbb") as stream:
        assert stream.mode == "rb"

    fd = os.open(__file__, os.O_RDONLY)
    try:
        with FileIO(fd, "r", None) as stream:
            assert not stream.closefd
        os.fstat(fd)
    finally:
        os.close(fd)


test_fileio_arguments()


def test_fileio_append_initial_seekability():
    # FileIO eagerly probes seekability in append mode. The first result
    # stays cached even when a later __init__ replaces the descriptor.
    if sys.platform in ("linux", "darwin") and hasattr(os, "pipe"):
        with TemporaryDirectory() as directory:
            path = os.path.join(directory, "file")
            with open(path, "wb") as stream:
                stream.write(b"ab")
            reader, writer = os.pipe()
            try:
                with FileIO(writer, "a", closefd=False) as stream:
                    stream.__init__(path, "a")
                    assert not stream.seekable()
                    assert stream.tell() == 2
                with FileIO(path, "a") as stream:
                    stream.__init__(writer, "a", closefd=False)
                    assert stream.seekable()
            finally:
                os.close(reader)
                os.close(writer)

    # On Linux, procfs can reject SEEK_END with EINVAL rather than ESPIPE.
    # Check the actual descriptor behavior rather than assuming procfs exists.
    path = "/proc/version"
    if sys.platform == "linux" and os.path.isfile(path):
        fd = os.open(path, os.O_RDONLY)
        try:
            try:
                os.lseek(fd, 0, os.SEEK_END)
            except OSError as error:
                if error.errno != errno.ESPIPE:
                    raw = FileIO.__new__(FileIO)
                    with assert_raises(OSError) as caught:
                        raw.__init__(fd, "a", closefd=False)
                    assert caught.exception.errno == error.errno
                    assert raw.closed
                    os.fstat(fd)  # caller still owns the descriptor
                    owned_fd = os.dup(fd)
                    raw = FileIO.__new__(FileIO)
                    with assert_raises(OSError) as caught:
                        raw.__init__(path, "a", opener=lambda *args: owned_fd)
                    assert caught.exception.errno == error.errno
                    assert raw.closed
                    with assert_raises(OSError) as closed:
                        os.fstat(owned_fd)
                    assert closed.exception.errno == errno.EBADF
        finally:
            os.close(fd)


test_fileio_append_initial_seekability()


def test_binary_stream_repr():
    # Native repr must preserve Python Unicode, including lone surrogates.
    class Name:
        def __repr__(self):
            return "n\ud800\udc01\udc00\udfff"

    class Raw(BytesIO):
        name = Name()

    class MissingName(BytesIO):
        @property
        def name(self):
            raise ValueError("name unavailable")

    for cls in (BufferedReader, BufferedWriter, BufferedRandom):
        with cls(Raw()) as stream:
            assert repr(stream) == f"<_io.{cls.__name__} name={Name()!r}>"
        with cls(MissingName()) as stream:
            assert repr(stream) == f"<_io.{cls.__name__}>"
        assert repr(cls.__new__(cls)) == f"<_io.{cls.__name__}>"

    class FileMissing(FileIO):
        @property
        def name(self):
            raise ValueError("name unavailable")

        @name.setter
        def name(self, value):
            pass

    with FileIO(__file__, "r") as stream:
        stream.name = Name()
        assert repr(stream) == f"<_io.FileIO name={Name()!r} mode='rb' closefd=True>"
    with FileMissing(__file__, "r") as stream:
        with assert_raises(ValueError) as error:
            repr(stream)
        assert str(error.exception) == "name unavailable"

    for name, prefix in (
        ("X" * 120, "X" * 100),
        ("é" * 120, "é" * 50),
        ("X" * 99 + "é" + "Z" * 30, "X" * 99),
    ):
        cls = type(name, (FileIO,), {})
        with cls(__file__, "r") as stream:
            stream.name = "file"
            assert repr(stream) == f"<{prefix} name='file' mode='rb' closefd=True>"
        assert repr(stream) == f"<{prefix} [closed]>"


test_binary_stream_repr()


def test_iobase_line_callbacks():
    import errno
    from io import IOBase

    class BytesResult(bytes):
        pass

    class Source(IOBase):
        def __init__(self):
            self.data = b"ab\ncd"
            self.calls = []
            self.peek_type = BytesResult
            self.read_type = BytesResult
            self.interrupt_read = False

        def peek(self, size):
            self.calls.append(("peek", size))
            return self.peek_type(self.data)

        def read(self, size):
            self.calls.append(("read", size))
            if self.interrupt_read:
                self.interrupt_read = False
                raise InterruptedError(errno.EINTR, "interrupted")
            data, self.data = self.data[:size], self.data[size:]
            return self.read_type(data)

    assert IOBase().readline(0) == b""
    source = Source()
    line = source.readline()
    assert type(line) is bytes and line == b"ab\n"
    assert source.calls == [("peek", 1), ("read", 3)]
    assert source.data == b"cd"

    for method in ("peek", "read"):
        source = Source()
        setattr(source, method + "_type", bytearray)
        with assert_raises(
            OSError,
            _msg=f"{method}() should have returned a bytes object, not 'bytearray'",
        ):
            source.readline()
        if method == "peek":
            assert source.calls == [("peek", 1)]

    source = Source()
    source.interrupt_read = True
    assert source.readline(2) == b"ab"
    assert source.calls == [("peek", 1), ("read", 2), ("peek", 1), ("read", 2)]

    stream = IOBase()
    stream.close()
    with assert_raises(ValueError):
        stream.writelines(42)

    class Sink(IOBase):
        def __init__(self):
            self.calls = []

        def write(self, data):
            self.calls.append(data)
            if len(self.calls) == 1:
                raise InterruptedError(errno.EINTR, "interrupted")
            return len(data)

    sink = Sink()
    sink.writelines([b"a", b"b"])
    assert sink.calls == [b"a", b"a", b"b"]

    for retry in (False, True):
        events = []

        class Line(bytes):
            def __del__(self):
                events.append("line dropped")

        class WriteResult:
            def __del__(self):
                events.append("result dropped")

        class Lines:
            def __iter__(self):
                return self

            def __next__(self):
                events.append("next")
                if len(events) > 1:
                    raise StopIteration
                return Line(b"x")

        class LifetimeSink(IOBase):
            def write(self, line):
                assert line == b"x"
                events.append("write")
                if retry and len(events) == 2:
                    raise InterruptedError(errno.EINTR, "interrupted")
                return WriteResult()

        assert LifetimeSink().writelines(Lines()) is None
        assert events == ["next"] + ["write"] * (1 + retry) + [
            "line dropped",
            "result dropped",
            "next",
        ]


test_iobase_line_callbacks()


def test_buffered_seekable_and_fileno_from_raw_callback():
    from _io import BufferedRandom, BufferedReader, BufferedWriter

    seekable_result, fileno_result = object(), object()

    class Raw(BytesIO):
        wrapper = None

        def seekable(self):
            return True if self.wrapper is None else seekable_result

        def fileno(self):
            return fileno_result

        def check_wrapper(self):
            assert self.wrapper.seekable() is seekable_result
            assert self.wrapper.fileno() is fileno_result

        def readinto(self, buffer):
            self.check_wrapper()
            return super().readinto(buffer)

        def write(self, data):
            self.check_wrapper()
            return super().write(data)

    for cls in (BufferedReader, BufferedRandom):
        raw = Raw(b"abc")
        with cls(raw, 4) as stream:
            raw.wrapper = stream
            assert stream.read(1) == b"a"

    raw = Raw()
    with BufferedWriter(raw, 4) as stream:
        raw.wrapper = stream
        assert stream.write(b"abc") == 3
        stream.flush()
        assert raw.getvalue() == b"abc"

    error = LookupError("raw callback failed")

    class FailingRaw(BytesIO):
        def fileno(self):
            raise error

    with BufferedReader(FailingRaw()) as stream:
        with assert_raises(LookupError) as raised:
            stream.fileno()
        assert raised.exception is error

    with Raw() as raw:
        stream = BufferedReader(raw)
        assert stream.detach() is raw
        for operation in (stream.seekable, stream.fileno):
            with assert_raises(ValueError) as raised:
                operation()
            assert str(raised.exception) == "raw stream has been detached"


test_buffered_seekable_and_fileno_from_raw_callback()


def test_buffered_reads_check_raw_closed_before_locking():
    class Raw(BytesIO):
        on_closed = None

        @property
        def closed(self):
            if self.on_closed is not None:
                self.on_closed()
            return super().closed

    def readinto(stream, method):
        data = bytearray(2)
        assert getattr(stream, method)(data) == len(data)
        return bytes(data)

    reads = (
        (lambda stream: stream.read(2), b"ab", b"bc"),
        (lambda stream: stream.read1(2), b"ab", b"bc"),
        (lambda stream: readinto(stream, "readinto"), b"ab", b"bc"),
        (lambda stream: readinto(stream, "readinto1"), b"ab", b"bc"),
        (lambda stream: stream.readline(2), b"ab", b"bc"),
        (next, b"abc\n", b"bc\n"),
    )
    for cls in (BufferedReader, BufferedRandom):
        for read, first, buffered in reads:
            raw = Raw(b"abc\ndef")
            with cls(raw, 4) as stream:
                seen = []
                raw.on_closed = lambda: seen.append(stream.tell())
                try:
                    assert read(stream) == first
                finally:
                    raw.on_closed = None
                assert seen == [0]

            raw = Raw(b"abc\ndef")
            with cls(raw, 4) as stream:
                assert stream.read(1) == b"a"
                raw.close()
                assert read(stream) == buffered

        raw = Raw(b"abc\ndef")
        with cls(raw, 4) as stream:
            seen = []
            raw.on_closed = lambda: seen.append(stream.tell())
            try:
                assert stream.peek(2) == b"abc\n"
                assert stream.read(0) == b""
                stream.flush()
            finally:
                raw.on_closed = None
            # BufferedReader.flush simply forwards to raw.flush; only the
            # flush-and-rewind path performs its own closed check.
            assert seen == ([0, 0] if cls is BufferedReader else [0, 0, 0])

    raw = Raw()
    with BufferedWriter(raw, 4) as stream:
        assert stream.write(b"abc") == 3
        seen = []
        raw.on_closed = lambda: seen.append(stream.tell())
        try:
            stream.flush()
        finally:
            raw.on_closed = None
        assert seen == [3]
        assert raw.getvalue() == b"abc"


test_buffered_reads_check_raw_closed_before_locking()


def test_buffered_close_releases_storage():
    class Raw(BytesIO):
        calls = 0
        fail = False

        def close(self):
            self.calls += 1
            if self.fail:
                raise OSError("raw close failed")
            return None

    for cls in (BufferedReader, BufferedWriter, BufferedRandom):
        for fail in (False, True):
            raw = Raw(b"abc")
            raw.fail = fail
            stream = cls(raw, 4)
            if cls is not BufferedWriter:
                assert stream.read(1) == b"a"
            try:
                stream.close()
            except OSError as exc:
                assert fail and str(exc) == "raw close failed"
            else:
                assert not fail
            assert not stream.closed
            assert_raises(ValueError, stream.seek, 0)
            if cls is not BufferedWriter:
                assert_raises(ValueError, stream.read, 1)
                assert_raises(ValueError, stream.peek)
            if cls is not BufferedReader:
                assert_raises(ValueError, stream.flush)
            assert stream.close() is None
            assert raw.calls == 1
            replacement = BytesIO(b"xy")
            stream.__init__(replacement, 4)
            if cls is not BufferedWriter:
                assert stream.read() == b"xy"
            else:
                assert stream.write(b"z") == 1
            stream.close()
            BytesIO.close(raw)


test_buffered_close_releases_storage()


def test_buffered_stream_capabilities():
    from _io import BufferedRandom, BufferedReader, BufferedRWPair, BufferedWriter

    events = []
    result = object()

    class Raw(BytesIO):
        def __init__(self, label):
            super().__init__(b"data")
            self.label = label
            self.can_read = True
            self.can_write = True

        def readable(self):
            events.append((self.label, "readable"))
            return self.can_read

        def writable(self):
            events.append((self.label, "writable"))
            return self.can_write

    for wrapper, forwards_read, forwards_write in (
        (BufferedReader, True, False),
        (BufferedWriter, False, True),
        (BufferedRandom, True, True),
        (BufferedRWPair, True, True),
    ):
        reader = Raw("reader")
        writer = Raw("writer") if wrapper is BufferedRWPair else reader
        args = (reader, writer) if wrapper is BufferedRWPair else (reader,)
        with wrapper(*args) as stream:
            # Change the raw capabilities after initialization.
            reader.can_read = result
            writer.can_write = 0
            events.clear()
            assert stream.readable() is (result if forwards_read else False)
            assert stream.writable() is (writer.can_write if forwards_write else False)
            assert events == [
                (label, method)
                for flag, label, method in (
                    (forwards_read, reader.label, "readable"),
                    (forwards_write, writer.label, "writable"),
                )
                if flag
            ]

        plain_raw = BytesIO()
        args = (plain_raw, BytesIO()) if wrapper is BufferedRWPair else (plain_raw,)
        closed = wrapper(*args)
        closed.close()
        for forwarded, operation in (
            (forwards_read, closed.readable),
            (forwards_write, closed.writable),
        ):
            if forwarded:
                assert_raises(ValueError, operation)
            else:
                assert operation() is False

    with BytesIO() as raw:
        detached = BufferedRandom(raw)
        assert detached.detach() is raw
        for operation in (detached.readable, detached.writable):
            with assert_raises(ValueError) as error:
                operation()
            assert str(error.exception) == "raw stream has been detached"


def test_buffered_initial_raw_position():
    from io import BufferedRandom, BufferedReader, BufferedWriter

    class Raw(BytesIO):
        def __init__(self, fail_tell=False):
            super().__init__(b"0123456789abcdef")
            self.seek(8)
            self.fail_tell = fail_tell
            self.tell_calls = 0

        def tell(self):
            self.tell_calls += 1
            if self.fail_tell:
                raise OSError("position unavailable")
            return super().tell()

    for cls in (BufferedReader, BufferedRandom):
        with cls(Raw(), 4) as stream:
            assert stream.read(1) == b"8"
            assert stream.seek(1) == 1
            assert stream.read(1) == b"1"
            assert stream.raw.tell_calls == 1

    for cls in (BufferedReader, BufferedWriter, BufferedRandom):
        raw = Raw(fail_tell=True)
        with cls(raw, 4) as stream:
            assert raw.tell_calls == 1
            raw.fail_tell = False
            assert stream.tell() == 8


test_buffered_initial_raw_position()


def test_buffered_initialization_stages():
    for cls, capabilities in (
        (BufferedReader, ("readable",)),
        (BufferedWriter, ("writable",)),
        (BufferedRandom, ("seekable", "readable", "writable")),
    ):
        for previously_initialized in (False, True):
            for failing in (*capabilities, "size", "tell", None):
                old = BytesIO(b"old") if previously_initialized else None
                stream = cls(old, 8) if old is not None else cls.__new__(cls)
                seen = []

                class Raw(BytesIO):
                    def stage(self, name):
                        seen.append(name)
                        assert stream.raw is (self if name == "tell" else old)
                        for operation in (
                            lambda: stream.closed,
                            stream.tell,
                            stream.seekable,
                            stream.close,
                        ):
                            try:
                                operation()
                            except ValueError as error:
                                assert (
                                    str(error)
                                    == "I/O operation on uninitialized object"
                                )
                            else:
                                raise AssertionError(
                                    "partially initialized stream was usable"
                                )
                        if name == failing:
                            raise RuntimeError(name)
                        return True

                    def seekable(self):
                        return self.stage("seekable")

                    def readable(self):
                        return self.stage("readable")

                    def writable(self):
                        return self.stage("writable")

                    def tell(self):
                        self.stage("tell")
                        return 0

                raw = Raw(b"new")
                try:
                    stream.__init__(raw, 0 if failing == "size" else 8)
                except (RuntimeError, ValueError) as error:
                    assert failing in (*capabilities, "size")
                    if failing == "size":
                        assert str(error) == "buffer size must be strictly positive"
                        assert stream.raw is raw
                        assert seen == list(capabilities)
                    else:
                        assert str(error) == failing
                        assert stream.raw is old
                        assert seen == list(
                            capabilities[: capabilities.index(failing) + 1]
                        )
                    try:
                        stream.tell()
                    except ValueError as error:
                        assert str(error) == "I/O operation on uninitialized object"
                    else:
                        raise AssertionError("failed initialization became usable")
                else:
                    assert failing in ("tell", None)
                    assert stream.raw is raw
                    assert not stream.closed
                    assert seen == [*capabilities, "tell"]
                # A subsequent successful initialization must restore ordinary use.
                stream.__init__(BytesIO(b"recovered"), 8)
                assert stream.tell() == 0
                stream.close()

        # Recursively initialize from both capability and tell callbacks.
        for stage in (*capabilities, "tell"):
            for fail in (False, True):
                stream = cls(BytesIO(b"old"), 8)
                nested = BytesIO(b"nested")
                entered = False

                class NestedRaw(BytesIO):
                    def stage(self, name):
                        nonlocal entered
                        if name == stage and not entered:
                            entered = True
                            stream.__init__(nested, 4)
                            assert stream.raw is nested
                            assert stream.tell() == 0
                            if fail:
                                raise ValueError("outer")
                        return True

                    def seekable(self):
                        return self.stage("seekable")

                    def readable(self):
                        return self.stage("readable")

                    def writable(self):
                        return self.stage("writable")

                    def tell(self):
                        self.stage("tell")
                        return 0

                raw = NestedRaw(b"outer")
                try:
                    stream.__init__(raw, 8)
                except ValueError as error:
                    assert fail and stage != "tell"
                    assert str(error) == "outer"
                    assert stream.raw is nested
                else:
                    assert not fail or stage == "tell"
                    assert stream.raw is (nested if stage == "tell" else raw)
                assert entered
                assert not stream.closed
                stream.__init__(BytesIO(b"recovered"), 8)
                stream.close()


test_buffered_initialization_stages()


def test_buffered_overlapping_initialization():
    # XXX: RustPython checks that a failed, newer initialization cannot
    # be made ready by a stale callback. CPython does not make this guarantee.
    sizes = (4, 0) if sys.implementation.name == "rustpython" else (4,)
    for cls in (BufferedReader, BufferedWriter, BufferedRandom):
        for size in sizes:
            stream = cls(BytesIO(b"old"), 8)
            entered, resume = threading.Event(), threading.Event()
            errors = []

            class Paused(BytesIO):
                def tell(self):
                    entered.set()
                    assert resume.wait(10)
                    return 0

            def init():
                try:
                    stream.__init__(Paused(b"old"), 8)
                except Exception as error:
                    errors.append(error)

            worker = threading.Thread(target=init)
            worker.start()
            try:
                assert entered.wait(10)
                current = BytesIO(b"new")
                current.seek(2)
                if size:
                    stream.__init__(current, size)
                else:
                    with assert_raises(ValueError):
                        stream.__init__(current, size)
            finally:
                resume.set()
                worker.join(10)
            assert not worker.is_alive()
            assert stream.raw is current
            if size:
                assert not errors, errors
                assert stream.tell() == 2
            else:
                # XXX: RustPython must not let an earlier callback mark a
                # failed, newer initialization ready.
                assert len(errors) == 1 and type(errors[0]) is ValueError, errors
                with assert_raises(ValueError) as error:
                    stream.tell()
                assert str(error.exception) == "I/O operation on uninitialized object"
                stream.__init__(BytesIO(), 8)
            stream.close()


if sys.platform not in ("wasi", "emscripten"):
    test_buffered_overlapping_initialization()


def test_buffered_constructor_capabilities():
    from io import BufferedRandom, BufferedRWPair, BufferedWriter, UnsupportedOperation

    events = []

    class Truthy:
        def __bool__(self):
            raise AssertionError("capability checks must not call __bool__")

    class Raw(BytesIO):
        def __init__(self, capability):
            super().__init__()
            self.capability = capability

        def readable(self):
            events.append("readable")
            return self.capability

        def writable(self):
            events.append("writable")
            return self.capability

        def seekable(self):
            events.append("seekable")
            return self.capability

    for check, method in (
        ("_checkReadable", "readable"),
        ("_checkWritable", "writable"),
        ("_checkSeekable", "seekable"),
    ):
        events.clear()
        assert getattr(Raw(True), check)() is True
        assert events == [method]
        for value in (False, 1, Truthy()):
            events.clear()
            with assert_raises(
                UnsupportedOperation, _msg=f"File or stream is not {method}."
            ):
                getattr(Raw(value), check)()
            assert events == [method]

    for factory, calls in (
        (BufferedReader, ["readable"]),
        (BufferedWriter, ["writable"]),
        (BufferedRandom, ["seekable", "readable", "writable"]),
    ):
        events.clear()
        with assert_raises(UnsupportedOperation):
            factory(Raw(1), 0)
        assert events == calls[:1]
        events.clear()
        with assert_raises(ValueError, _msg="buffer size must be strictly positive"):
            factory(Raw(True), 0)
        assert events == calls

    events.clear()
    with BufferedRWPair(Raw(True), Raw(True)):
        assert events == ["readable", "writable", "readable", "writable"]
    events.clear()
    with assert_raises(UnsupportedOperation):
        BufferedRWPair(Raw(True), Raw(False))
    assert events == ["readable", "writable"]


test_buffered_constructor_capabilities()


def test_buffered_seek_and_truncate_checks_allow_queries():
    calls = []

    class Raw(BytesIO):
        stream = None

        @property
        def closed(self):
            if self.stream is not None:
                calls.append(("closed", self.stream.tell()))
            return super().closed

        def seekable(self):
            if self.stream is not None:
                calls.append(("seekable", self.stream.tell()))
            return super().seekable()

    class Offset:
        def __index__(self):
            calls.append(("offset", stream.tell()))
            return 1

    raw = Raw(b"abcdef")
    with BufferedReader(raw, 4) as stream:
        assert stream.read(2) == b"ab"
        raw.stream = stream
        try:
            assert stream.seek(Offset()) == 1
        finally:
            raw.stream = None
        assert calls == [("closed", 2), ("seekable", 2), ("offset", 2)]
        assert stream.read(1) == b"b"

    for cls in (BufferedReader, BufferedWriter, BufferedRandom):
        raw = Raw(b"abcdef")
        with cls(raw, 4) as stream:
            calls.clear()
            raw.stream = stream
            try:
                if cls is BufferedReader:
                    assert_raises(io.UnsupportedOperation, stream.truncate, 2)
                    assert raw.getvalue() == b"abcdef"
                else:
                    assert stream.truncate(2) == 2
                    assert raw.getvalue() == b"ab"
            finally:
                raw.stream = None
            assert calls == [("closed", 0)]


test_buffered_seek_and_truncate_checks_allow_queries()


def test_buffered_pair_isatty_forwarding():
    from _io import BufferedRWPair

    events = []
    failure = LookupError("isatty failure")

    class NotABoolean:
        def __bool__(self):
            raise AssertionError("BufferedRWPair must not truth-test the result")

    class Raw(BytesIO):
        def __init__(self, label):
            super().__init__()
            self.label = label
            self.result = False

        def isatty(self):
            events.append(self.label)
            if self.result is failure:
                raise failure
            return self.result

    reader, writer = Raw("reader"), Raw("writer")
    with BufferedRWPair(reader, writer) as pair:
        reader.result = failure
        for value in (True, 0, NotABoolean()):
            events.clear()
            writer.result = value
            assert pair.isatty() is value
            assert events == ["writer"]

        reader.result = NotABoolean()
        writer.result = False
        events.clear()
        assert pair.isatty() is reader.result
        assert events == ["writer", "reader"]

        events.clear()
        writer.result = failure
        with assert_raises(LookupError) as error:
            pair.isatty()
        assert error.exception is failure
        assert events == ["writer"]


def test_buffered_pair_close_forwarding():
    for flush_fails, reader_fails, writer_fails in (
        (False, False, False),
        (True, False, False),
        (False, True, False),
        (False, False, True),
        (False, True, True),
        (True, True, False),
        (True, False, True),
        (True, True, True),
    ):
        events = []
        flush_error = ValueError("reader flush")
        reader_error = RuntimeError("reader close")
        writer_error = OSError("writer close")
        result = object()

        class Raw(RawIOBase):
            def __init__(self, reading):
                self.reading = reading
                self.is_closed = False

            @property
            def closed(self):
                return self.is_closed

            def readable(self):
                return self.reading

            def writable(self):
                return not self.reading

            def write(self, data):
                events.append(("write", bytes(data)))
                return len(data)

            def flush(self):
                assert self.reading
                events.append("reader flush")
                # BufferedReader.flush forwards without its buffered lock.
                assert pair.read(0) == b""
                if flush_fails:
                    raise flush_error

            def close(self):
                self.is_closed = True
                events.append("reader close" if self.reading else "writer close")
                if self.reading and reader_fails:
                    raise reader_error
                if not self.reading and writer_fails:
                    raise writer_error
                return result

        pair = BufferedRWPair(Raw(True), Raw(False), 8)
        pair.write(b"a")
        expected = (
            reader_error if reader_fails else flush_error if flush_fails else None
        )
        expected = expected or (writer_error if writer_fails else None)
        if expected is None:
            assert pair.close() is result
        else:
            with assert_raises(type(expected)) as caught:
                pair.close()
            assert caught.exception is expected
            if writer_fails and expected is not writer_error:
                assert expected.__context__ is writer_error
            elif reader_fails and flush_fails:
                assert expected.__context__ is flush_error
        assert events == [
            ("write", b"a"),
            "writer close",
            "reader flush",
            "reader close",
        ]
        assert pair.closed
        assert pair.close() is None
        assert len(events) == 4
        del pair
        gc.collect()
        assert len(events) == 4


test_buffered_stream_capabilities()
test_buffered_pair_isatty_forwarding()
test_buffered_pair_close_forwarding()


def test_buffered_write_direct_at_buffer_boundary():
    import io

    class ShortWriter(io.RawIOBase):
        def __init__(self):
            self.calls = []
            self.block = False

        def writable(self):
            return True

        def write(self, data):
            self.calls.append(bytes(data))
            return None if self.block else 1

    raw = ShortWriter()
    writer = io.BufferedWriter(raw, 3)
    raw.block = True
    assert writer.write(b"abc") == 3
    assert raw.calls == [b"abc"]
    raw.block = False
    writer.close()

    for block in (False, True):
        raw = ShortWriter()
        writer = io.BufferedWriter(raw, 3)
        assert writer.write(b"abcd") == 4
        assert raw.calls == [b"abcd", b"bcd"]
        raw.block = block
        if block:
            try:
                writer.flush()
            except BlockingIOError as exc:
                assert exc.characters_written == 0
            else:
                raise AssertionError("flush should report a blocked raw writer")
            assert raw.calls == [b"abcd", b"bcd", b"cd"]
            raw.block = False
        writer.flush()
        assert raw.calls[-2:] == [b"cd", b"d"]
        writer.close()


test_buffered_write_direct_at_buffer_boundary()


def test_buffered_write_uses_raw_errno():
    class WouldBlock(RawIOBase):
        def writable(self):
            return True

        def write(self, data):
            return None

    raw = WouldBlock()
    stream = BufferedWriter(raw, 4)
    for operation, count in ((lambda: stream.write(b"abcde"), 4), (stream.flush, 0)):
        try:
            operation()
        except BlockingIOError as exc:
            assert (exc.errno, exc.characters_written) == (0, count)
        else:
            raise AssertionError("raw write should block")
    raw.close()


test_buffered_write_uses_raw_errno()


def test_buffered_peek_flush_failure():
    from _io import BufferedRandom

    class Raw(BytesIO):
        def __init__(self):
            super().__init__(b"abcd")
            self.failure_at = None
            self.failure = OSError("raw flush failed")

        def write(self, data):
            if self.failure_at == "write":
                raise self.failure
            return super().write(data)

        def seek(self, offset, whence=0):
            if self.failure_at == "seek":
                raise self.failure
            return super().seek(offset, whence)

        def readinto(self, buffer):
            assert self.failure_at is None, "peek read past a failed flush"
            return super().readinto(buffer)

    for failure_at in ("write", "seek"):
        raw = Raw()
        with BufferedRandom(raw, 4) as stream:
            assert stream.write(b"X") == 1
            raw.failure_at = failure_at
            try:
                with assert_raises(OSError) as error:
                    stream.peek()
                assert error.exception is raw.failure
            finally:
                raw.failure_at = None
            stream.flush()
            stream.seek(0)
            assert stream.read() == b"Xbcd"


def test_buffered_validation_order():
    from _io import BufferedRandom, BufferedWriter, UnsupportedOperation

    for wrapper in (BufferedReader, BufferedWriter, BufferedRandom):
        with wrapper(BytesIO(b"abcd"), 4) as stream:
            if wrapper is BufferedReader:
                with assert_raises(UnsupportedOperation):
                    stream.truncate(1)
        with assert_raises(ValueError) as error:
            stream.truncate(1)
        assert str(error.exception) == "truncate of closed file"

        raw = BytesIO()
        stream = wrapper(raw, 4)
        assert stream.detach() is raw
        raw.close()
        with assert_raises(ValueError) as error:
            stream.seek(0, 99)
        assert str(error.exception) == "raw stream has been detached"

        uninitialized = wrapper.__new__(wrapper)
        with assert_raises(ValueError) as error:
            uninitialized.seek(0, 99)
        assert str(error.exception) == "I/O operation on uninitialized object"

    for wrapper in (BufferedReader, BufferedRandom):
        with wrapper(BytesIO(b"abcd"), 4) as stream:
            with assert_raises(TypeError) as error:
                stream.read1(None)
            assert (
                str(error.exception)
                == "'NoneType' object cannot be interpreted as an integer"
            )
            for method in (stream.peek, stream.read1):
                with assert_raises(OverflowError) as error:
                    method(sys.maxsize + 1)
                assert (
                    str(error.exception)
                    == "Python int too large to convert to C ssize_t"
                )
            assert stream.read1() == b"abcd"


test_buffered_peek_flush_failure()
test_buffered_validation_order()


def test_seek_argument_overflow():
    class HugeIndex:
        def __index__(self):
            return 1 << 100

    def check_whence(stream):
        with assert_raises(OverflowError) as caught:
            stream.seek(0, HugeIndex())
        assert str(caught.exception) == "Python int too large to convert to C int"

    for stream in (BytesIO(), StringIO()):
        with stream:
            check_whence(stream)
        check_whence(stream)

    with TemporaryDirectory() as directory:
        with FileIO(os.path.join(directory, "seek"), "w+") as stream:
            check_whence(stream)
            for offset in (1 << 100, -(1 << 100), HugeIndex()):
                assert_raises(OverflowError, stream.seek, offset)
            assert stream.tell() == 0
        assert_raises(ValueError, stream.seek, HugeIndex())
        check_whence(stream)


test_seek_argument_overflow()


def test_fileio_warning_preserves_source():
    import tempfile
    import warnings
    from io import BufferedWriter
    from pathlib import Path

    with tempfile.TemporaryDirectory() as directory:
        with FileIO(Path(directory) / "resource", "wb") as raw:
            # Buffered I/O forwards the outer stream as the warning source.
            with BufferedWriter(raw) as buffered:
                for source in (raw, buffered):
                    with warnings.catch_warnings(record=True) as records:
                        warnings.simplefilter("always", ResourceWarning)
                        raw._dealloc_warn(source)
                    assert len(records) == 1
                    assert records[0].category is ResourceWarning
                    assert records[0].source is source
        with warnings.catch_warnings(record=True) as records:
            warnings.simplefilter("always", ResourceWarning)
            raw._dealloc_warn(raw)
        assert records == []


test_fileio_warning_preserves_source()


def test_fileio_native_readall_and_mode_precedence():
    class Raw(FileIO):
        def read(self, size=-1):
            raise AssertionError("FileIO.readall must not call a Python read override")

    with TemporaryDirectory() as directory:
        path = os.path.join(directory, "readall")
        with FileIO(path, "w") as raw:
            raw.write(b"abcd")
            with assert_raises(io.UnsupportedOperation) as error:
                raw.readall()
            assert str(error.exception) == "File not open for reading"
        with Raw(path, "r") as raw:
            raw.seek(1)
            assert raw.readall() == b"bcd"
            assert raw.tell() == 4
        with assert_raises(ValueError) as error:
            raw.write(b"x")
        assert str(error.exception) == "I/O operation on closed file"


test_fileio_native_readall_and_mode_precedence()


def test_fileio_readall_cached_size():
    with TemporaryDirectory() as directory:
        path = os.path.join(directory, "readall-size")
        data = b"0123456789abcdef" * 8192
        for size in (0, 1, 8191, 8192, 65535, 65536, len(data)):
            with FileIO(path, "w") as writer:
                writer.write(data[:size])
            for offset in (0, size // 2, size, size + 1):
                with FileIO(path, "r") as raw:
                    raw.seek(offset)
                    assert raw.readall() == data[offset:size]
                    assert raw.tell() == max(offset, size)
                    assert raw.read() == b""

        # Size is an allocation hint, not an EOF boundary.
        with FileIO(path, "r+") as raw:
            with FileIO(path, "r+") as writer:
                writer.seek(0, os.SEEK_END)
                writer.write(b"tail")
            assert raw.readall() == data + b"tail"
            raw.seek(0)
            with FileIO(path, "r+") as writer:
                writer.truncate(3)
            assert raw.readall() == b"012"
            raw.truncate(2)
            raw.seek(0)
            assert raw.readall() == b"01"
            raw.__init__(path, "r")
            assert raw.readall() == b"01"


test_fileio_readall_cached_size()


def test_fileio_truncate_size_identity_and_mode():
    class Size:
        def __index__(self):
            return 2

    with TemporaryDirectory() as directory:
        path = os.path.join(directory, "truncate")
        with FileIO(path, "w") as raw:
            raw.write(b"abcd")
            size = Size()
            assert raw.truncate(size) is size
        with FileIO(path, "r") as raw:
            assert raw.read() == b"ab"
            assert_raises(io.UnsupportedOperation, raw.truncate, object())


test_fileio_truncate_size_identity_and_mode()


def test_fileio_stat_cache_lifetime():
    class RejectName(FileIO):
        reject = False

        def __setattr__(self, key, value):
            if self.reject and key == "name":
                raise RuntimeError("reject name")
            super().__setattr__(key, value)

    with TemporaryDirectory() as directory:
        path = os.path.join(directory, "stat-cache")
        raw = FileIO(path, "w+")
        raw.write(b"abcdef")
        initial = raw._blksize
        assert_raises(OSError, raw.truncate, -1)
        assert raw._blksize == initial
        assert raw.truncate(3) == 3
        assert raw._blksize == io.DEFAULT_BUFFER_SIZE

        raw.__init__(path, "r+")
        assert raw._blksize == initial
        raw.close()
        assert raw._blksize == io.DEFAULT_BUFFER_SIZE
        raw.close()
        assert raw._blksize == io.DEFAULT_BUFFER_SIZE

        # On a borrowed descriptor, close merely detaches it. Failed
        # initialization, on the other hand, discards the cached stat.
        fd = os.open(path, os.O_RDWR)
        try:
            raw = FileIO(fd, "r+", closefd=False)
            initial = raw._blksize
            raw.close()
            assert raw._blksize == initial
            raw.__init__(fd, "r+", closefd=False)
            # Path conversion returns before CPython's initialization error
            # cleanup label, so the previous stat remains available.
            assert_raises(TypeError, raw.__init__, object(), "r+")
            assert raw.closed
            assert raw._blksize == initial
            raw.__init__(fd, "r+", closefd=False)
            assert_raises(ValueError, raw.__init__, fd, "rr", closefd=False)
            assert raw.closed
            assert raw._blksize == io.DEFAULT_BUFFER_SIZE
            raw.__init__(fd, "r+", closefd=False)
            assert raw._blksize == initial
            assert raw.truncate(2) == 2
            assert raw._blksize == io.DEFAULT_BUFFER_SIZE
            raw.close()

            raw = RejectName(fd, "r+", closefd=False)
            raw.reject = True
            assert_raises(RuntimeError, raw.__init__, fd, "r+", closefd=False)
            assert raw.closed
            assert raw._blksize == io.DEFAULT_BUFFER_SIZE
            assert os.fstat(fd).st_size == 2
        finally:
            os.close(fd)

        raw = RejectName(path, "r+")
        raw.reject = True
        assert_raises(RuntimeError, raw.__init__, path, "r+")
        assert raw.closed
        assert raw._blksize == io.DEFAULT_BUFFER_SIZE


test_fileio_stat_cache_lifetime()


# Native read callbacks must return bytes, not just a readable buffer.
class BufferedResult(BufferedIOBase):
    def __init__(self, result):
        self.result = result

    def read(self, size):
        return self.result

    read1 = read


class ReadResultBytes(bytes):
    pass


for name in ("readinto", "readinto1"):
    destination = bytearray(b"....")
    readinto = getattr(BufferedResult(ReadResultBytes(b"ab")), name)
    assert readinto(destination) == 2
    assert destination == b"ab.."
    for result in (bytearray(b"z"), memoryview(b"z"), destination, None):
        with assert_raises(TypeError) as err:
            getattr(BufferedResult(result), name)(destination)
        assert str(err.exception) == "read() should return bytes"
        assert destination == b"ab.."
    with assert_raises(ValueError) as err:
        getattr(BufferedResult(b"abcde"), name)(destination)
    assert (
        str(err.exception)
        == "read() returned too much data: 4 bytes requested, 5 returned"
    )
    assert destination == b"ab.."


# The base close goes by its own flag, not by a `closed` that a subclass
# overrides: it flushes once, whatever the property says.
class OverriddenClosed(RawIOBase):
    flushed = 0

    def __init__(self, closed):
        self.reported = closed

    @property
    def closed(self):
        return self.reported

    def flush(self):
        self.flushed += 1


for reported in (True, False):
    overridden = OverriddenClosed(reported)
    overridden.close()
    overridden.close()
    assert overridden.flushed == 1, (reported, overridden.flushed)


class InvalidRawReadResult(RawIOBase):
    def read(self, size):
        return bytearray(b"ab")


with assert_raises(TypeError) as err:
    InvalidRawReadResult().readall()
assert str(err.exception) == "read() should return bytes"

decoder = IncrementalNewlineDecoder(None, "yes")
assert decoder.decode("a\r\nb") == "a\nb"
decoder = IncrementalNewlineDecoder(None, None)
assert decoder.decode("a\r\nb") == "a\r\nb"
decoder = IncrementalNewlineDecoder(None, True)
assert decoder.decode("a\r", None) == "a"
assert decoder.decode("\nb", "yes") == "\nb"


def test_newline_decoder_state_protocol():
    import warnings

    sentinel = object()

    class Inner:
        state = (b"x", 0)

        def getstate(self):
            return self.state

        def setstate(self, state):
            self.state = state
            return sentinel

        def reset(self):
            self.state = (b"", 0)
            return sentinel

        def decode(self, data, final=False):
            return data

    inner = Inner()
    decoder = io.IncrementalNewlineDecoder(inner, False)
    mask = (1 << 64) - 1
    saved_cr = 0
    for flag in (0, -1, -(1 << 63), mask, -(1 << 63) - 1, 1 << 64):
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            inner.state = (b"x", flag)
            assert decoder.getstate() == (b"x", ((flag << 1) & mask) | saved_cr)
            assert decoder.setstate((b"x", flag)) is sentinel
            saved_cr = flag & 1
            assert inner.state == (b"x", (flag & mask) >> 1)
        if -(1 << 63) <= flag <= mask:
            assert not caught
        else:
            assert len(caught) == 2
            assert all(w.category is DeprecationWarning for w in caught)
            assert all(str(w.message) == "integer value out of range" for w in caught)

    class ReentrantIndex:
        def __index__(self):
            assert decoder.newlines is None
            return -1

    assert decoder.setstate((b"x", ReentrantIndex())) is sentinel
    assert decoder.decode("") == ""
    assert decoder.decode("\n") == "\r\n"
    assert decoder.newlines == "\r\n"

    assert decoder.decode("\r") == ""
    with warnings.catch_warnings():
        warnings.simplefilter("error", DeprecationWarning)
        before = inner.state
        with assert_raises(DeprecationWarning):
            decoder.setstate((b"new", 1 << 64))
        assert inner.state is before
    assert decoder.decode("\n") == "\r\n"

    assert decoder.reset() is sentinel
    assert decoder.newlines is None
    assert decoder.getstate() == (b"", 0)
    uninitialized = io.IncrementalNewlineDecoder.__new__(io.IncrementalNewlineDecoder)
    with assert_raises(ValueError) as caught:
        uninitialized.setstate([])
    assert str(caught.exception) == "IncrementalNewlineDecoder.__init__() not called"


test_newline_decoder_state_protocol()


def test_newline_decoder_lifecycle():
    import gc
    import weakref

    cls = IncrementalNewlineDecoder
    assert cls.__new__ is object.__new__
    assert gc.is_tracked(cls(None, False))

    class Marker:
        pass

    class Sub(cls):
        pass

    sub = Sub(None, True)
    sub.marker = Marker()
    assert weakref.ref(sub)() is sub
    assert sub.decode("a\r\nb", True) == "a\nb"
    exact = cls(None, False)
    with assert_raises(TypeError):
        weakref.ref(exact)
    with assert_raises(AttributeError):
        exact.marker = None

    for field in ("decoder", "errors"):
        marker = Marker()
        ref = weakref.ref(marker)
        decoder = cls(
            marker if field == "decoder" else None,
            True,
            marker if field == "errors" else "strict",
        )
        del marker
        gc.collect()
        assert ref() is not None
        ref().decoder = decoder
        del decoder
        gc.collect()
        assert ref() is None, field

    # __init__ releases the old errors before replacing the old decoder,
    # then releases the decoder before resetting the newline state.
    holder = {}
    observed = []

    class Inner:
        def __init__(self, tag):
            self.tag = tag

        def decode(self, data, final=False):
            return data

        def getstate(self):
            return (self.tag, 0)

        def __del__(self):
            if self.tag == b"old":
                decoder = holder["decoder"]
                observed.append(("decoder", decoder.getstate(), decoder.newlines))
            elif self.tag == b"reenter":
                holder["decoder"].__init__(Inner(b"nested"), True)

    class ErrorOwner:
        def __del__(self):
            decoder = holder["decoder"]
            observed.append(("errors", decoder.getstate(), decoder.newlines))

    decoder = cls(Inner(b"old"), True, ErrorOwner())
    holder["decoder"] = decoder
    assert decoder.decode("a\r\nb\r") == "a\nb"
    decoder.__init__(Inner(b"new"), False, None)
    assert observed == [
        ("errors", (b"old", 1), "\r\n"),
        ("decoder", (b"new", 1), "\r\n"),
    ]
    assert decoder.getstate() == (b"new", 0)
    assert decoder.newlines is None

    decoder.__init__(Inner(b"reenter"), True)
    decoder.__init__(Inner(b"outer"), False)
    assert decoder.getstate() == (b"nested", 0)
    assert decoder.decode("a\r\nb", True) == "a\r\nb"

    uninitialized = object.__new__(cls)
    with assert_raises(ValueError) as caught:
        uninitialized.newlines
    assert str(caught.exception) == "IncrementalNewlineDecoder.__init__() not called"


test_newline_decoder_lifecycle()


# A BOM belongs at the start of the stream only, whichever spelling of the
# encoding is used.
for encoding, bom, encoded in (
    ("UTF-8-SIG", b"\xef\xbb\xbf", b"b"),
    ("utf_8_sig", b"\xef\xbb\xbf", b"b"),
    ("utf16", codecs.BOM_UTF16, "b".encode("utf-16")[2:]),
    ("UTF-16", codecs.BOM_UTF16, "b".encode("utf-16")[2:]),
    ("U32", codecs.BOM_UTF32, "b".encode("utf-32")[4:]),
):
    raw = BytesIO()
    text = TextIOWrapper(raw, encoding=encoding)
    text.write("b")
    text.flush()
    assert raw.getvalue() == bom + encoded, (encoding, raw.getvalue())

    raw = BytesIO(b"a")
    raw.seek(1)
    text = TextIOWrapper(raw, encoding=encoding)
    text.write("b")
    text.flush()
    assert raw.getvalue() == b"a" + encoded, (encoding, raw.getvalue())

    raw = BytesIO()
    text = TextIOWrapper(raw, encoding="ascii")
    text.write("a")
    text.reconfigure(encoding=encoding)
    text.write("b")
    text.flush()
    assert raw.getvalue() == b"a" + encoded, (encoding, raw.getvalue())

# A failed seek must not move the position of the next write.
with TemporaryDirectory() as directory:
    path = os.path.join(directory, "data")
    with open(path, "wb") as file:
        file.write(b"0123456789")
    with open(path, "rb+") as file:
        assert file.read(5) == b"01234"
        with assert_raises(OSError):
            file.seek(-99, os.SEEK_END)
        assert file.tell() == 5
        file.write(b"XX")
    with open(path, "rb") as file:
        assert file.read() == b"01234XX789"


def check_textio_init_argument_binding():
    class BinderError(Exception):
        pass

    for field, value, exception in (
        ("unexpected", None, TypeError),
        ("encoding", 1, TypeError),
        ("encoding", "\udcff", UnicodeEncodeError),
        ("encoding", "ascii\0", ValueError),
        ("newline", 1, TypeError),
        ("newline", "\udcff", UnicodeEncodeError),
        ("newline", "\n\0", ValueError),
    ):
        old = BytesIO(b"old")
        stream = TextIOWrapper(old, encoding="ascii")
        with assert_raises(exception):
            stream.__init__(BytesIO(), **{field: value})
        assert stream.buffer is old
        assert stream.read() == "old"
        stream.close()

    for failure in ("line", "through", None):
        old = BytesIO(b"old")
        stream = TextIOWrapper(old, encoding="ascii")
        calls = []

        class Buffer(BytesIO):
            def seekable(self):
                calls.append("seekable")
                return super().seekable()

        class Truth:
            def __init__(self, label):
                self.label = label

            def __bool__(self):
                calls.append(self.label)
                assert stream.buffer is old
                assert stream.read(0) == ""
                if self.label == failure:
                    raise BinderError
                return True

        new = Buffer(b"new")
        options = {
            "encoding": "ascii",
            "line_buffering": Truth("line"),
            "write_through": Truth("through"),
        }
        if failure is None:
            stream.__init__(new, **options)
            assert calls[:2] == ["line", "through"]
            assert "seekable" in calls[2:]
            assert stream.line_buffering and stream.write_through
            assert stream.buffer is new
            assert stream.read() == "new"
            assert not old.closed
        else:
            with assert_raises(BinderError):
                stream.__init__(new, **options)
            assert calls == (["line"] if failure == "line" else ["line", "through"])
            assert stream.buffer is old
            assert stream.read() == "old"
        stream.close()
        old.close()

    for field, value, exception in (
        ("newline", "invalid", ValueError),
        ("errors", 1, TypeError),
        ("errors", "\udcff", UnicodeEncodeError),
        ("errors", "strict\0", ValueError),
    ):
        with TextIOWrapper(BytesIO(), encoding="ascii") as stream:
            calls = []

            class Truth:
                def __bool__(self):
                    calls.append(stream.read(0))
                    return True

            with assert_raises(exception):
                stream.__init__(BytesIO(), line_buffering=Truth(), **{field: value})
            assert calls == [""]
            with assert_raises(ValueError):
                stream.read(0)
            stream.__init__(BytesIO(), encoding="ascii")


check_textio_init_argument_binding()


def check_buffered_detach_before_flush():
    for base in (io.BufferedReader, io.BufferedWriter, io.BufferedRandom):
        calls = []

        class Recorder(base):
            def flush(self):
                calls.append("flush")

        uninitialized = Recorder.__new__(Recorder)
        with assert_raises(ValueError) as error:
            uninitialized.detach()
        assert str(error.exception) == "I/O operation on uninitialized object"
        assert not calls, calls

        raw = BytesIO()
        buffer = Recorder(raw)
        assert buffer.detach() is raw
        assert calls == ["flush"], calls

        calls.clear()
        with assert_raises(ValueError) as error:
            buffer.detach()
        assert str(error.exception) == "raw stream has been detached"
        assert not calls, calls


check_buffered_detach_before_flush()


# The pair probes both capabilities before constructing its two buffers.
# If the writer then fails construction, the reader is released as well.
class FailsWriterConstruction(BytesIO):
    def __init__(self):
        super().__init__()
        self.probes = 0

    def writable(self):
        self.probes += 1
        return self.probes == 1


for initialized in (False, True):
    pair = io.BufferedRWPair.__new__(io.BufferedRWPair)
    if initialized:
        pair.__init__(BytesIO(b"old"), BytesIO())
    reader = BytesIO(b"new")
    writer = FailsWriterConstruction()
    with assert_raises(io.UnsupportedOperation):
        pair.__init__(reader, writer)
    assert writer.probes == 2
    assert reader.closed
    with assert_raises(RuntimeError):
        pair.closed
    with assert_raises(ValueError):
        pair.read(1)
    with assert_raises(ValueError):
        pair.write(b"x")

    pair.__init__(BytesIO(b"ok"), BytesIO())
    assert pair.read() == b"ok"
    pair.close()


def check_fileio_name_initialization_failure():
    class RejectName(io.FileIO):
        def __setattr__(self, name, value):
            if name == "name" and self.reject_name:
                raise RuntimeError("reject name")
            super().__setattr__(name, value)

    with TemporaryDirectory() as directory:
        path = os.path.join(directory, "data")
        with open(path, "wb") as file:
            file.write(b"x")

        for initialized in (False, True):
            for use_descriptor in (False, True):
                raw = RejectName.__new__(RejectName)
                try:
                    raw.reject_name = False
                    if initialized:
                        raw.__init__(path)
                    raw.reject_name = True
                    with open(path, "rb", buffering=0) as supplied:
                        source = supplied.fileno() if use_descriptor else path
                        with assert_raises(RuntimeError) as error:
                            raw.__init__(source)
                        assert str(error.exception) == "reject name"
                        assert raw.closed
                        assert supplied.read() == b"x"
                    raw.reject_name = False
                    raw.__init__(path)
                    assert raw.read() == b"x"
                finally:
                    raw.close()


check_fileio_name_initialization_failure()


def check_fileio_temporary_pathname_lifetime():
    with TemporaryDirectory() as directory:
        first = os.path.join(directory, "first")
        second = os.path.join(directory, "second")
        with open(first, "wb") as stream:
            stream.write(b"first")
        with open(second, "wb") as stream:
            stream.write(b"second")

        events = []

        class TemporaryPath:
            def __fspath__(self):
                return first

            def __del__(self):
                events.append(("finalizer", raw.closed))
                raw.__init__(second)

        class RejectName(FileIO):
            def __setattr__(self, name, value):
                if name == "name" and isinstance(value, TemporaryPath):
                    events.append(("reject", self.closed))
                    del value
                    raise RuntimeError("reject name")
                super().__setattr__(name, value)

        for bound in (False, True):
            events.clear()
            raw = RejectName.__new__(RejectName)
            try:
                with assert_raises(RuntimeError) as error:
                    if bound:
                        raw.__init__(TemporaryPath())
                    else:
                        FileIO.__init__(raw, TemporaryPath())
                assert str(error.exception) == "reject name"
                assert events == [("reject", False), ("finalizer", True)]
                assert not raw.closed
                assert raw.read() == b"second"
            finally:
                raw.close()


check_fileio_temporary_pathname_lifetime()


def check_fileio_initialization_close_error_context(directory):
    class CloseAndRejectName(io.FileIO):
        def __setattr__(self, name, value):
            if name == "name":
                os.close(self.fileno())
                raise RuntimeError("reject name")
            super().__setattr__(name, value)

    path = os.path.join(directory, "data")
    raw = CloseAndRejectName.__new__(CloseAndRejectName)
    try:
        try:
            raise ValueError("outer")
        except ValueError as outer:
            with assert_raises(OSError) as caught:
                raw.__init__(path, "w")
            error = caught.exception
            assert error.errno == errno.EBADF
            name_error = error.__context__
            assert type(name_error) is RuntimeError
            assert str(name_error) == "reject name"
            assert name_error.__context__ is outer
        assert raw.closed
    finally:
        raw.close()


def check_fileio_directory_initialization_failure(directory):
    fd = os.open(directory, os.O_RDONLY)
    try:
        for source in (directory, fd):
            raw = FileIO.__new__(FileIO)
            try:
                with assert_raises(IsADirectoryError) as error:
                    raw.__init__(source)
                assert error.exception.filename == source
                assert raw.closed
            finally:
                raw.close()
        assert os.fstat(fd).st_ino == os.stat(directory).st_ino
    finally:
        os.close(fd)

    opened = os.open(directory, os.O_RDONLY)
    raw = FileIO.__new__(FileIO)
    try:
        with assert_raises(IsADirectoryError):
            raw.__init__(directory, opener=lambda path, flags: opened)
        assert raw.closed
        with assert_raises(OSError) as error:
            os.fstat(opened)
        assert error.exception.errno == errno.EBADF
    finally:
        raw.close()


# The Windows CRT can invoke its invalid-parameter handler on a double close.
if sys.platform in ("linux", "darwin"):
    with TemporaryDirectory() as directory:
        check_fileio_initialization_close_error_context(directory)
        check_fileio_directory_initialization_failure(directory)


def check_fileio_open_inheritance(directory):
    path = os.path.join(directory, "opener")
    with open(path, "wb") as stream:
        stream.write(b"abc")

    for open_file in (io.FileIO, lambda file, **kw: io.open(file, "rb", **kw)):
        with open_file(path) as stream:
            assert not os.get_inheritable(stream.fileno())

        for inheritable in (False, True):
            fd = os.open(path, os.O_RDONLY)
            try:
                os.set_inheritable(fd, inheritable)
                # WASI descriptors cannot be inherited, including when asked
                # to clear FD_CLOEXEC.
                expected = os.get_inheritable(fd)
                with open_file(fd, closefd=False) as stream:
                    assert os.get_inheritable(stream.fileno()) == expected
                assert os.get_inheritable(fd) == expected
            finally:
                os.close(fd)

            def opener(name, flags):
                fd = os.open(name, flags)
                try:
                    os.set_inheritable(fd, inheritable)
                    return fd
                except BaseException:
                    os.close(fd)
                    raise

            with open_file(path, opener=opener) as stream:
                # CPython explicitly resets custom-opener fds on POSIX;
                # Windows uses the opener's own HANDLE_FLAG_INHERIT.
                assert os.get_inheritable(stream.fileno()) == (
                    expected if os.name == "nt" else False
                )
                assert stream.read(1) == b"a"


if hasattr(os, "get_inheritable") and hasattr(os, "set_inheritable"):
    with TemporaryDirectory() as directory:
        check_fileio_open_inheritance(directory)


def check_buffered_pair_argument_forwarding():
    for method in ("read", "read1", "peek", "readinto", "readinto1", "write"):
        # Track raw writes without consulting the disposed child after reinitialization.
        writes = []
        conversions = []
        target = bytearray(b"XYZ")
        pair = io.BufferedRWPair.__new__(io.BufferedRWPair)
        replacement = BytesIO(b"BBB")

        class Writer(BytesIO):
            def write(self, data):
                writes.append(bytes(data))
                return super().write(data)

        class Index:
            def __index__(self):
                conversions.append("index")
                pair.__init__(replacement, BytesIO(), 1)
                return 1

        class Buffer:
            def __buffer__(self, flags):
                conversions.append("buffer")
                pair.__init__(replacement, BytesIO(), 1)
                return memoryview(target)

        forwarded = getattr(pair, method)
        use_index = method in ("read", "read1", "peek")
        arg = Index() if use_index else Buffer()
        with assert_raises(TypeError):
            forwarded(argument=arg)
        for args in ((), (arg,), (arg, arg)):
            with assert_raises(ValueError):
                forwarded(*args)
        assert not conversions

        pair.__init__(BytesIO(b"AAA"), Writer(), 1)
        with assert_raises(TypeError):
            forwarded(arg, arg)
        assert not conversions
        result = forwarded(arg)
        if use_index:
            assert result == b"A", (method, result)
            assert conversions == ["index"]
        else:
            assert result == 3, (method, result)
            assert conversions == ["buffer"]
            if method == "write":
                assert writes == [b"XYZ"]
            else:
                assert target == b"AAA"
        assert pair.read(1) == b"B", method
        pair.close()


check_buffered_pair_argument_forwarding()


# A flush that fails inside BufferedRandom.readline() consumes nothing.
# CPython loses the bytes it had already taken from the buffer.
class FailsOnce(BytesIO):
    fail = False

    def write(self, data):
        if self.fail:
            self.fail = False
            raise OSError("write failed")
        return super().write(data)


raw = FailsOnce(b"a\nbbbbbbbbbb\nlast\n")
random = BufferedRandom(raw, 8)
assert random.readline() == b"a\n"
assert random.write(b"X") == 1
raw.fail = True
with assert_raises(OSError):
    random.readline()
if sys.implementation.name == "rustpython":
    assert random.readline() == b"bbbbbbbbb\n"
else:
    random.readline()
assert random.readline() == b"last\n"


# The writer must let the closing thread stop the world while waiting for
# the buffered lock held during raw.close().
def check_write_waiting_for_close():
    closing = threading.Event()
    writing = threading.Event()
    overlapped = []

    class CollectsOnClose(FileIO):
        def close(self):
            if threading.current_thread() is closer:
                closing.set()
                overlapped.append(writing.wait(30))
                for _ in range(20):
                    gc.collect()
            return super().close()

    class Data:
        def __buffer__(self, flags):
            writing.set()
            return memoryview(b"x")

    with TemporaryDirectory() as directory:
        raw = CollectsOnClose(os.path.join(directory, "file"), "w")
        writer = BufferedWriter(raw)
        closer = threading.Thread(target=writer.close)
        closer.start()
        assert closing.wait(30)
        with assert_raises(ValueError):
            writer.write(Data())
        closer.join()
    assert overlapped == [True]


check_write_waiting_for_close()


def test_open_clinic_conversion_order():
    import warnings

    seen = []

    class Filename:
        def __fspath__(self):
            seen.append("path")
            return "unused"

    class Buffering:
        def __index__(self):
            seen.append("buffering")
            return -1

    class Closefd:
        def __bool__(self):
            seen.append("closefd")
            return True

    with assert_raises(ValueError):
        io.open(Filename(), mode="r\0", buffering=Buffering())
    assert seen == []

    for name in ("encoding", "errors", "newline"):
        seen.clear()
        with assert_raises(ValueError):
            io.open(
                Filename(),
                buffering=Buffering(),
                closefd=Closefd(),
                **{name: "value\0tail"},
            )
        assert seen == ["buffering"]

    seen.clear()
    with assert_raises(OverflowError):
        io.open(Filename(), buffering=1 << 40)
    assert seen == []

    class StopBeforePath(Exception):
        pass

    class FailingClosefd:
        def __bool__(self):
            seen.append("closefd")
            raise StopBeforePath

    with assert_raises(StopBeforePath):
        io.open(Filename(), buffering=Buffering(), closefd=FailingClosefd())
    assert seen == ["buffering", "closefd"]

    def opener(*args):
        raise AssertionError("opener ran before the binary buffering warning")

    with warnings.catch_warnings():
        warnings.simplefilter("error", RuntimeWarning)
        with assert_raises(RuntimeWarning):
            io.open("unused", "rb", buffering=1, opener=opener)
        # A missing access mode is rejected by FileIO only after the
        # binary buffering warning and option validation in open().
        for mode in ("b", "b+", "+b"):
            with assert_raises(RuntimeWarning):
                io.open("unused", mode, buffering=1, opener=opener)

    for mode in ("rw?", "rwr", "tbb", "rbt?", "rw++", "tbw?"):
        with assert_raises(ValueError) as caught:
            io.open("unused", mode, opener=opener)
        assert str(caught.exception) == f"invalid mode: '{mode}'"

    for mode in ("rwbt", "wtrb", "tb"):
        with assert_raises(ValueError) as caught:
            io.open("unused", mode, opener=opener)
        assert str(caught.exception) == "can't have text and binary mode at once"

    for mode in ("rw", "xa", "ar+", "rwb"):
        with assert_raises(ValueError) as caught:
            io.open("unused", mode, opener=opener)
        assert (
            str(caught.exception)
            == "must have exactly one of create/read/write/append mode"
        )

    for mode in ("b", "b+", "+b"):
        for name, value in (
            ("encoding", "utf-8"),
            ("errors", "ignore"),
            ("newline", ""),
        ):
            with assert_raises(ValueError) as caught:
                io.open("unused", mode, opener=opener, **{name: value})
            article = "a" if name == "newline" else "an"
            assert (
                str(caught.exception)
                == f"binary mode doesn't take {article} {name} argument"
            )
        with warnings.catch_warnings(record=True) as recorded:
            warnings.simplefilter("always", RuntimeWarning)
            with assert_raises(ValueError) as caught:
                io.open("unused", mode, buffering=1, opener=opener)
            assert str(caught.exception) == (
                "Must have exactly one of create/read/write/append mode and at most one plus"
            )
        assert len(recorded) == 1
        assert recorded[0].category is RuntimeWarning


test_open_clinic_conversion_order()


def test_open_code_path_and_dispatch():
    import _io
    import builtins

    class PathLike:
        def __fspath__(self):
            raise AssertionError("open_code must not use the path protocol")

    class StrSubclass(str):
        pass

    original = _io.open
    sentinel = object()
    calls = []

    def open_file(path, mode):
        calls.append((path, mode))
        return sentinel

    try:
        _io.open = open_file
        for value, name in (
            (None, "None"),
            (0, "int"),
            (b"x", "bytes"),
            (PathLike(), "PathLike"),
        ):
            for call in (lambda: io.open_code(value), lambda: io.open_code(path=value)):
                with assert_raises(TypeError) as caught:
                    call()
                assert (
                    str(caught.exception)
                    == f"open_code() argument 'path' must be str, not {name}"
                )
        assert calls == []
        for value in ("x", StrSubclass("x")):
            assert io.open_code(value) is sentinel
            assert io.open_code(path=value) is sentinel
            assert calls[-2][0] is value and calls[-1][0] is value
            assert calls[-2][1] == calls[-1][1] == "rb"

        original_import = builtins.__import__
        imports = []

        class ImportFailure(Exception):
            pass

        def importer(name, globals=None, locals=None, fromlist=(), level=0):
            if name == "_io":
                imports.append((globals is locals, type(fromlist), fromlist, level))
                # PyImport_Import selects the exact module in sys.modules,
                # not the return value of the import callback.
                return object()
            return original_import(name, globals, locals, fromlist, level)

        def failing_import(name, *args):
            if name == "_io":
                raise ImportFailure("import callback")
            return original_import(name, *args)

        try:
            builtins.__import__ = importer
            assert io.open_code("x") is sentinel
            assert imports == [(True, list, [], 0)]
            builtins.__import__ = failing_import
            with assert_raises(ImportFailure) as caught:
                io.open_code("x")
            assert str(caught.exception) == "import callback"
        finally:
            builtins.__import__ = original_import
    finally:
        _io.open = original

    with TemporaryDirectory() as directory:
        path = os.path.join(directory, "source.py")
        with original(path, "wb") as stream:
            stream.write(b"print('hello')")
        with io.open_code(path) as stream:
            assert stream.read() == b"print('hello')"


test_open_code_path_and_dispatch()


def test_textio_native_wide_encoder_bom():
    import codecs

    class NonSeekable(io.BytesIO):
        def seekable(self):
            return False

    suffix = "le" if sys.byteorder == "little" else "be"
    for encoding in ("utf-16", "utf-32"):
        native = f"{encoding}-{suffix}"
        bom = "".encode(encoding)

        # Valid concurrent writes must not emit multiple initial BOMs.
        # Keep the pending data below the flush threshold.
        for _ in range(3):
            raw = io.BytesIO()
            stream = io.TextIOWrapper(raw, encoding=encoding)
            count = 65536
            stream._CHUNK_SIZE = 8_000_000
            barrier = threading.Barrier(8)
            written = []

            def write_text(char):
                barrier.wait()
                written.append(stream.write(char * count))

            chars = [chr(0x400 + i) for i in range(8)]
            workers = [
                threading.Thread(target=write_text, args=(char,)) for char in chars
            ]
            for worker in workers:
                worker.start()
            for worker in workers:
                worker.join()
            assert written == [count] * len(chars)
            stream.flush()
            result = raw.getvalue().decode(encoding)
            assert len(result) == len(chars) * count
            assert all(result.count(char) == count for char in chars)
            stream.detach()

        for inner in ("", "in"):
            raw = io.BytesIO()
            stream = io.TextIOWrapper(raw, encoding=encoding, newline="")
            seen = []

            class Text(str):
                def __del__(self):
                    seen.append(stream.write(inner))

            assert stream.write(Text("out")) == 3
            stream.flush()
            assert seen == [len(inner)]
            assert raw.getvalue() == ("out" + inner).encode(encoding)
            stream.detach()

        raw = NonSeekable()
        stream = io.TextIOWrapper(raw, encoding=encoding)
        assert stream.write("a") == 1
        assert stream.write("b") == 1
        stream.flush()
        assert raw.getvalue() == "ab".encode(native)

        class TellFails(io.BytesIO):
            fail = False

            def tell(self):
                if self.fail:
                    raise LookupError("tell")
                return super().tell()

        for prefix in (b"", b"x"):
            raw = TellFails(prefix)
            raw.seek(0, io.SEEK_END)
            stream = io.TextIOWrapper(raw, encoding="ascii")
            raw.fail = True
            with assert_raises(LookupError):
                stream.reconfigure(encoding=encoding)
            assert stream.encoding == encoding
            stream.write("a")
            stream.flush()
            assert raw.getvalue() == prefix + "a".encode(encoding)

        raw = io.BytesIO()
        stream = io.TextIOWrapper(raw, encoding=encoding)
        with assert_raises(UnicodeEncodeError) as first:
            stream.write(chr(0xD800))
        with assert_raises(UnicodeEncodeError) as second:
            stream.write(chr(0xD800))
        assert first.exception.encoding == encoding
        assert second.exception.encoding == native
        stream.write("a")
        stream.flush()
        assert raw.getvalue() == "a".encode(native)
        stream.seek(0)
        stream.write("b")
        stream.flush()
        assert raw.getvalue() == "b".encode(encoding)
        stream.seek(0, io.SEEK_END)
        stream.write("c")
        stream.flush()
        assert raw.getvalue() == "bc".encode(encoding)

        raw = io.BytesIO()
        stream = io.TextIOWrapper(raw, encoding="ascii")
        stream.reconfigure(encoding=encoding)
        stream.write("")
        stream.flush()
        assert raw.getvalue() == bom
        stream.reconfigure(encoding=encoding)
        stream.write("a")
        stream.flush()
        assert raw.getvalue() == "a".encode(encoding)

        raw = io.BytesIO()
        stream = io.TextIOWrapper(raw, encoding="ascii")
        stream.reconfigure(encoding=encoding, errors="ignore\0suffix")
        assert stream.write(chr(0xD800)) == 1
        stream.flush()
        assert raw.getvalue() == bom

        def replace(exc):
            stream.write("in")
            return ("out", exc.end)

        codecs.register_error("textio_wide_reentrant_bom", replace)
        raw = io.BytesIO()
        stream = io.TextIOWrapper(
            raw, encoding=encoding, errors="textio_wide_reentrant_bom"
        )
        stream.write(chr(0xD800))
        stream.write("end")
        stream.flush()
        assert raw.getvalue() == "in".encode(encoding) + "out".encode(
            encoding
        ) + "end".encode(native)

    for encoding in ("utf-8", "utf-16", "utf-32"):
        seen = []

        class ErrorName(str):
            def __del__(self):
                try:
                    seen.append(stream.write("in"))
                except Exception as exc:
                    seen.append(type(exc).__name__)

        def replace_and_reconfigure(exc):
            stream.reconfigure(errors="strict")
            return ("out", exc.end)

        codecs.register_error("textio_wide_error_name", replace_and_reconfigure)
        raw = io.BytesIO()
        stream = io.TextIOWrapper(
            raw, encoding=encoding, errors=ErrorName("textio_wide_error_name")
        )
        assert stream.write(chr(0xD800)) == 1
        stream.flush()
        assert seen == [2]
        assert raw.getvalue() == "in".encode(encoding) + "out".encode(encoding)


test_textio_native_wide_encoder_bom()


def test_textio_native_encoder_dispatch():
    class TellFails(io.BytesIO):
        fail = False
        seekable_calls = 0

        def seekable(self):
            self.seekable_calls += 1
            return super().seekable()

        def tell(self):
            if self.fail:
                raise LookupError("tell")
            return super().tell()

    for encoding in (
        "ascii",
        "iso8859-1",
        "utf-8",
        "utf-16-be",
        "utf-16-le",
        "utf-16",
        "utf-32-be",
        "utf-32-le",
        "utf-32",
    ):
        raw = TellFails()
        raw.fail = True
        with assert_raises(LookupError):
            io.TextIOWrapper(raw, encoding=encoding)

        raw.fail = False
        raw.seekable_calls = 0
        stream = io.TextIOWrapper(raw, encoding=encoding)
        assert raw.seekable_calls == 1
        stream.reconfigure(errors="ignore\0suffix")
        assert raw.seekable_calls == 1
        assert stream.write("a\ud800b") == 3
        stream.flush()
        assert raw.getvalue() == "ab".encode(encoding)

        raw.fail = True
        with assert_raises(LookupError):
            stream.reconfigure(errors="ignore")


test_textio_native_encoder_dispatch()


def test_buffered_iteration_uses_bytes_payload():
    class Line(bytes):
        def __bool__(self):
            raise AssertionError("iteration called __bool__")

        def __len__(self):
            raise AssertionError("iteration called __len__")

    for base in (io.BufferedReader, io.BufferedRandom):
        seen = []

        class Buffered(base):
            def readline(self):
                seen.append("readline")
                return line

        stream = Buffered(io.BytesIO())
        for line in ("bad", bytearray()):
            with assert_raises(OSError) as caught:
                next(stream)
            assert str(caught.exception) == (
                f"readline() should have returned a bytes object, not '{type(line).__name__}'"
            )

        line = Line(b"data")
        assert next(stream) is line
        line = Line(b"")
        with assert_raises(StopIteration):
            next(stream)
        assert seen == ["readline"] * 4

        seen.clear()
        with assert_raises(ValueError):
            next(Buffered.__new__(Buffered))
        stream.detach()
        with assert_raises(ValueError):
            next(stream)
        assert seen == []

        # An initialized but closed buffer still dispatches its override.
        with Buffered(io.BytesIO()) as closed:
            pass
        line = b"closed"
        assert next(closed) is line

        class Reentrant(base):
            def readline(self):
                return self.read(1)

        assert list(Reentrant(io.BytesIO(b"ab"))) == [b"a", b"b"]
        assert list(base(io.BytesIO(b"a\nb"))) == [b"a\n", b"b"]

    class Generic(io.IOBase):
        def readline(self):
            return "not bytes"

    assert next(Generic()) == "not bytes"
    assert list(io.BufferedRWPair(io.BytesIO(b"a\nb"), io.BytesIO())) == [b"a\n", b"b"]


test_buffered_iteration_uses_bytes_payload()


def test_memory_io_iteration_dispatch():
    class Binary(BytesIO):
        def readline(self):
            raise AssertionError("BytesIO iteration should not invoke readline")

    with Binary(b"one\ntwo") as stream:
        assert list(stream) == [b"one\n", b"two"]
    with assert_raises(ValueError):
        next(stream)

    class Line(str):
        def __len__(self):
            raise AssertionError(
                "StringIO iterator did not use the stored string length"
            )

    class Text(StringIO):
        def readline(self):
            return self.line

    with Text() as stream:
        stream.line = Line("text")
        assert next(stream) is stream.line
        stream.line = Line("")
        assert next(stream, None) is None
        stream.line = b"bytes"
        with assert_raises(OSError) as caught:
            next(stream)
        assert (
            str(caught.exception)
            == "readline() should have returned a str object, not 'bytes'"
        )
    with assert_raises(ValueError):
        next(stream)
    with assert_raises(ValueError):
        next(Text.__new__(Text))


test_memory_io_iteration_dispatch()


def test_iobase_iteration_uses_line_length():
    class Line(bytes):
        def __bool__(self):
            raise AssertionError("iteration called __bool__")

        def __len__(self):
            if self == b"broken":
                raise ValueError("line length failed")
            return super().__len__()

    for base in (io.IOBase, io.RawIOBase, io.BufferedIOBase, io.TextIOBase):

        class Stream(base):
            def readline(self):
                return line

        stream = Stream()
        line = Line(b"data")
        assert next(stream) is line

        line = Line(b"")
        with assert_raises(StopIteration):
            next(stream)

        line = Line(b"broken")
        with assert_raises(ValueError) as caught:
            next(stream)
        assert str(caught.exception) == "line length failed"

        line = 1
        with assert_raises(TypeError):
            next(stream)


test_iobase_iteration_uses_line_length()


def test_textio_tell_restores_decoder_after_cookie_replay():
    # The third getstate() is from replay, not the initial read or the saved
    # state. Use no newline wrapper so the decoder's state reaches tell().
    events = []
    read_state = (b"", 0)
    saved_state = (b"bc", 17)
    index_error = ValueError("replay index failed")
    restore_error = RuntimeError("restore failed")

    class ReplayFlags:
        def __index__(self):
            events.append("index")
            assert wrapper.readable()
            if mode in ("index_error", "both_errors"):
                raise index_error
            return 0

    class Decoder(codecs.IncrementalDecoder):
        def __init__(self, errors):
            super().__init__(errors)
            self.state_calls = 0
            self.position = 0

        def decode(self, data, final=False):
            self.position += len(data)
            return bytes(data).decode("ascii")

        def getstate(self):
            self.state_calls += 1
            if self.state_calls == 1:
                return read_state
            if self.state_calls == 2:
                assert self.position == 4
                return saved_state
            buffer = bytearray() if mode == "bad_buffer" else b""
            return buffer, ReplayFlags()

        def reset(self):
            self.position = 0

        def setstate(self, state):
            assert state is saved_state
            events.append("restore")
            if mode == "both_errors":
                raise restore_error
            self.position = 4

    with ascii_codec("rustpython_test_tell_replay", Decoder) as encoding:
        for mode in ("success", "index_error", "bad_buffer", "both_errors"):
            events.clear()
            with io.TextIOWrapper(
                io.BytesIO(b"abcd"),
                encoding=encoding,
                newline="\n",
            ) as wrapper:
                assert wrapper.read(1) == "a"
                if mode == "success":
                    assert wrapper.tell() == 1
                elif mode == "bad_buffer":
                    with assert_raises(TypeError) as exc:
                        wrapper.tell()
                    assert "first item should be a bytes object" in str(exc.exception)
                else:
                    want = restore_error if mode == "both_errors" else index_error
                    with assert_raises(type(want)) as exc:
                        wrapper.tell()
                    assert exc.exception is want
                    if mode == "both_errors":
                        assert want.__context__ is index_error
                assert events == ["index", "restore"]


test_textio_tell_restores_decoder_after_cookie_replay()


def test_rawio_readall_releases_chunk_before_next_read():
    events = []

    class Chunk(bytes):
        def __del__(self):
            events.append("drop")

    class Raw(io.RawIOBase):
        calls = 0

        def read(self, size):
            events.append("read")
            self.calls += 1
            if self.calls == 1:
                return Chunk(b"a")
            if self.calls == 2 and "drop" in events:
                return b"b"
            return b""

    assert Raw().readall() == b"ab"
    assert events == ["read", "drop", "read", "read"]


test_rawio_readall_releases_chunk_before_next_read()


def test_buffered_readall_protocol():
    class Chunk(bytes):
        pass

    class Raw(BytesIO):
        def __init__(self, mode, result):
            super().__init__(b"abcdef")
            self.mode = mode
            self.result = result
            self.calls = []

        def __getattribute__(self, name):
            if name == "readall":
                self.calls.append("lookup")
                if self.mode == "missing":
                    raise AttributeError(name)
                if self.mode == "raises":
                    raise RuntimeError("lookup failed")
                if self.mode == "custom":
                    return self.read
            return super().__getattribute__(name)

        def readall(self):
            self.calls.append("readall")
            return self.result

        def read(self, size=-1):
            self.calls.append("read")
            if self.calls.count("read") > 1:
                return b""
            if isinstance(self.result, Exception):
                raise self.result
            return self.result

    for cls in (BufferedReader, BufferedRandom):
        raw = BytesIO()
        result = Chunk(b"instance")
        raw.readall = lambda: result
        assert cls(raw, 4).read() is result

        for prefill in (False, True):
            prefix = b"bcd" if prefill else b""
            for mode in ("inherited", "missing", "custom"):
                for result in (b"XYZ", Chunk(b"XYZ"), b"", None):
                    raw = Raw(mode, result)
                    stream = cls(raw, 4)
                    if prefill:
                        assert stream.read(1) == b"a"
                    value = stream.read()
                    if not prefix and (
                        mode != "missing" or not result or type(result) is bytes
                    ):
                        assert value is result
                    else:
                        assert value == prefix + (result or b"")
                        assert type(value) is bytes
                    calls = ["lookup", "readall" if mode == "inherited" else "read"]
                    if mode == "missing" and result:
                        calls.append("read")
                    assert raw.calls == calls, (mode, result, raw.calls)

                for invalid in (bytearray(b"x"), memoryview(b"x"), 1):
                    raw = Raw(mode, invalid)
                    stream = cls(raw, 4)
                    if prefill:
                        assert stream.read(1) == b"a"
                    with assert_raises(TypeError) as exc:
                        stream.read()
                    method = "read" if mode == "missing" else "readall"
                    assert str(exc.exception) == f"{method}() should return bytes"

            for mode, error in (
                ("raises", RuntimeError("lookup failed")),
                ("missing", InterruptedError("raw interrupted")),
            ):
                raw = Raw(mode, error)
                stream = cls(raw, 4)
                if prefill:
                    assert stream.read(1) == b"a"
                with assert_raises(type(error)) as exc:
                    stream.read()
                assert str(exc.exception) == str(error)
                assert raw.calls == (
                    ["lookup"] if mode == "raises" else ["lookup", "read"]
                )

        # Concatenating or joining a bytes subclass uses its buffer.
        for prefill in (False, True):
            for mode in ("inherited", "missing"):
                for fails in (False, True):
                    events = []

                    class ExportedChunk(bytes):
                        def __buffer__(self, flags):
                            events.append(("buffer", flags))
                            if fails:
                                raise RuntimeError("buffer failed")
                            return memoryview(b"alternative")

                        def __release_buffer__(self, view):
                            events.append(("release",))

                    result = ExportedChunk(b"XYZ")
                    stream = cls(Raw(mode, result), 4)
                    if prefill:
                        assert stream.read(1) == b"a"
                    if mode == "inherited" and not prefill:
                        assert stream.read() is result
                        assert not events
                    elif fails:
                        with assert_raises(TypeError) as exc:
                            stream.read()
                        if mode == "inherited":
                            assert (
                                str(exc.exception)
                                == "can't concat ExportedChunk to bytes"
                            )
                        else:
                            index = int(prefill)
                            assert str(exc.exception) == (
                                f"sequence item {index}: expected a bytes-like object, "
                                "ExportedChunk found"
                            )
                        assert events == [("buffer", 0)]
                    else:
                        assert (
                            stream.read()
                            == (b"bcd" if prefill else b"") + b"alternative"
                        )
                        assert events == [("buffer", 0), ("release",)]


test_buffered_readall_protocol()


def test_textio_seek_converts_and_returns_original_cookie():
    events = []
    flush_error = OSError("flush failed")
    conversion_error = ValueError("integer conversion failed")

    class Wrapper(io.TextIOWrapper):
        fail_flush = False

        def flush(self):
            events.append("flush")
            if self.fail_flush:
                raise flush_error
            return super().flush()

    class IndexCookie:
        def __lt__(self, other):
            assert other == 0
            events.append("compare")
            return False

        def __index__(self):
            events.append("index")
            return 1

    class IntCookie(IndexCookie):
        def __init__(self, value):
            self.value = value

        def __int__(self):
            events.append("int")
            if self.value is None:
                raise conversion_error
            return self.value

    class NegativeCookie(IntCookie):
        def __lt__(self, other):
            super().__lt__(other)
            return True

        def __repr__(self):
            return "negative cookie"

    for cookie, order in (
        (1.75, ["flush"]),
        (IndexCookie(), ["compare", "flush", "index"]),
        (IntCookie(1), ["compare", "flush", "int"]),
    ):
        with Wrapper(io.BytesIO(b"abc"), encoding="utf-8") as stream:
            events.clear()
            assert stream.seek(cookie) is cookie
            assert events == order
            assert stream.read() == "bc"

    with Wrapper(io.BytesIO(b"abc"), encoding="utf-8") as stream:
        events.clear()
        with assert_raises(ValueError) as caught:
            stream.seek(NegativeCookie(1))
        assert str(caught.exception) == "negative seek position negative cookie"
        assert events == ["compare"]
        events.clear()

        stream.fail_flush = True
        try:
            with assert_raises(OSError) as caught:
                stream.seek(IntCookie(1))
            assert caught.exception is flush_error
            assert events == ["compare", "flush"]
        finally:
            stream.fail_flush = False

        events.clear()
        with assert_raises(ValueError) as caught:
            stream.seek(IntCookie(None))
        assert caught.exception is conversion_error
        assert events == ["compare", "flush", "int"]

        for value, message in (
            (-1, "can't convert negative int to unsigned"),
            (1 << 500, "int too big to convert"),
        ):
            events.clear()
            with assert_raises(OverflowError) as caught:
                stream.seek(IntCookie(value))
            assert str(caught.exception) == message
            assert events == ["compare", "flush", "int"]
        assert stream.buffer.tell() == 0


test_textio_seek_converts_and_returns_original_cookie()


def test_textio_tell_takes_snapshot_after_position_conversion():
    class Position:
        def __index__(self):
            assert text.read(4) == "bcde"
            return io.BytesIO.tell(raw)

    class Source(io.BytesIO):
        position = None

        def tell(self):
            if self.position is not None:
                result, self.position = self.position, None
                return result
            return super().tell()

    raw = Source(b"abcdefgh")
    text = io.TextIOWrapper(raw, encoding="ascii", newline="\n")
    text._CHUNK_SIZE = 2
    assert text.read(1) == "a"
    assert text.tell() == 1
    raw.position = Position()
    assert text.tell() == 5
    assert text.read(1) == "f"


test_textio_tell_takes_snapshot_after_position_conversion()


def test_buffered_rwpair_keyword_init():
    from _io import BufferedRWPair

    reader, writer = BytesIO(), BytesIO()
    with assert_raises(TypeError) as err:
        BufferedRWPair(reader, writer, foo=1)
    assert str(err.exception) == "BufferedRWPair() takes no keyword arguments"

    class Plain(BufferedRWPair):
        pass

    with assert_raises(TypeError) as err:
        Plain(reader, writer, foo=1)
    assert str(err.exception) == "BufferedRWPair() takes no keyword arguments"

    class N(BufferedRWPair):
        def __new__(cls, *a, **k):
            return super().__new__(cls)

    pair = N(reader, writer, foo=1)
    assert type(pair) is N
    assert pair.readable() is True
    pair.close()


test_buffered_rwpair_keyword_init()


def test_textio_repr_attribute_callbacks():
    class ReentrantName(io.TextIOWrapper):
        @property
        def name(self):
            # Fetching errors reenters the wrapper's data lock.
            return self.errors

    class CustomName(io.TextIOWrapper):
        @property
        def name(self):
            raise name_error

    class CustomMode(io.TextIOWrapper):
        @property
        def mode(self):
            raise mode_error

    raw = io.BytesIO()
    raw.name = "raw name"
    raw.mode = "rb"
    stream = io.TextIOWrapper(raw, encoding="utf-8")
    assert " name='raw name' encoding='utf-8'>" in repr(stream)
    assert " mode=" not in repr(stream)
    stream.detach()

    with ReentrantName(raw, encoding="utf-8") as stream:
        assert " name='strict' encoding='utf-8'>" in repr(stream)

    for name_error in (AttributeError("not available"), ValueError("detached")):
        raw = io.BytesIO()
        raw.name = "not the wrapper name"
        with CustomName(raw, encoding="ascii") as stream:
            assert " name=" not in repr(stream)

    name_error = OSError("name lookup failed")
    with CustomName(io.BytesIO(), encoding="ascii") as stream:
        with assert_raises(OSError) as caught:
            repr(stream)
        assert caught.exception is name_error

    mode_error = ValueError("mode lookup failed")
    with CustomMode(io.BytesIO(), encoding="ascii") as stream:
        with assert_raises(ValueError) as caught:
            repr(stream)
        assert caught.exception is mode_error

    def search(encoding):
        if encoding == "x'io_repr":
            return codecs.lookup("ascii")

    codecs.register(search)
    try:
        with io.TextIOWrapper(io.BytesIO(), encoding="x'io_repr") as stream:
            assert repr(stream).endswith(" encoding=" + repr(stream.encoding) + ">")
    finally:
        codecs.unregister(search)

    # CPython clips UTF-8 type names at 100 bytes, before any partial code point.
    LongName = type("a" * 99 + "é" + "x", (io.TextIOWrapper,), {})
    with LongName(io.BytesIO(), encoding="ascii") as stream:
        assert repr(stream) == "<" + "a" * 99 + " encoding='ascii'>"


test_textio_repr_attribute_callbacks()


def test_textio_snapshot_flags():
    import gc
    import weakref

    events = []
    flag_ref = None

    class IndexedFlag:
        def __index__(self):
            events.append("index")
            return 0

    class Decoder(codecs.IncrementalDecoder):
        def __init__(self, errors="strict"):
            super().__init__(errors)
            self.initial = True

        def getstate(self):
            nonlocal flag_ref
            events.append("getstate")
            if self.initial:
                self.initial = False
                flag = make_flag()
                if isinstance(flag, IndexedFlag):
                    flag_ref = weakref.ref(flag)
                return b"", flag
            return b"", 0

        def setstate(self, state):
            pass

        def decode(self, data, final=False):
            events.append("decode")
            return bytes(data).decode("ascii")

    with ascii_codec("textio_snapshot_flags", Decoder) as encoding:
        for make_flag, error in (
            (lambda: 0, None),
            (IndexedFlag, None),
            (object, TypeError),
            (lambda: 1 << 63, OverflowError),
        ):
            events.clear()
            with io.TextIOWrapper(io.BytesIO(b"abc"), encoding, newline="\n") as stream:
                assert stream.read(1) == "a"
                assert events == ["getstate", "decode"]
                if error:
                    with assert_raises(error):
                        stream.tell()
                    # Invalid flags must not prevent consuming already-decoded data.
                    assert stream.read(2) == "bc"
                    assert events == ["getstate", "decode"]
                else:
                    assert stream.tell() == 1
                    if make_flag is IndexedFlag:
                        assert events[2] == "index"
                        assert flag_ref() is not None
                        assert stream.tell() == 1
                        assert events.count("index") == 2
                        stream.seek(0)
                        assert flag_ref() is None

        # A snapshot can contain the only reference to a Python object that
        # refers back to the stream. The owned flag must be visible to GC.
        make_flag = IndexedFlag
        stream = io.TextIOWrapper(io.BytesIO(b"abc"), encoding, newline="\n")
        assert stream.read(1) == "a"
        flag_ref().stream = stream
        stream_ref = weakref.ref(stream)
        del stream
        gc.collect()
        assert stream_ref() is None and flag_ref() is None


test_textio_snapshot_flags()


def test_iobase_readlines_uses_stream_length_hint():
    events = []

    class Lines:
        def __init__(self):
            self.lines = iter([b"a\n", b"b\n"])

        def __iter__(self):
            return self

        def __next__(self):
            events.append("next")
            return next(self.lines)

        def __length_hint__(self):
            raise AssertionError("unexpected iterator length hint")

    class Stream(io.IOBase):
        def __iter__(self):
            events.append("iter")
            return Lines()

        def __length_hint__(self):
            events.append("hint")
            return 2

    for hint in (None, -1, 0):
        events.clear()
        assert Stream().readlines(hint) == [b"a\n", b"b\n"]
        assert events == ["iter", "hint", "next", "next", "next"]

    events.clear()
    assert Stream().readlines(2) == [b"a\n", b"b\n"]
    assert events == ["iter", "next", "next"]

    class BrokenHint(Stream):
        def __length_hint__(self):
            events.append("hint")
            raise ValueError("length hint failed")

    events.clear()
    with assert_raises(ValueError):
        BrokenHint().readlines()
    assert events == ["iter", "hint"]

    # On a positive hint, an iterator failure releases collected lines in
    # the result list's normal destruction order.
    class Line:
        def __init__(self, number):
            self.number = number

        def __len__(self):
            # The result list already owns this line while its length is
            # evaluated, not merely after the callback returns.
            assert any(
                isinstance(owner, list) and any(item is self for item in owner)
                for owner in gc.get_referrers(self)
            )
            events.append(("len", self.number))
            return 1

        def __del__(self):
            events.append(("del", self.number))

    class FailingLines:
        def __init__(self):
            self.number = 0

        def __iter__(self):
            return self

        def __next__(self):
            self.number += 1
            if self.number == 3:
                raise ValueError("iterator failed")
            return Line(self.number)

    class FailingStream(Stream):
        def __iter__(self):
            return FailingLines()

    events.clear()
    with assert_raises(ValueError):
        FailingStream().readlines(10)
    assert events == [("len", 1), ("len", 2), ("del", 2), ("del", 1)]


test_iobase_readlines_uses_stream_length_hint()


# The abstract Clinic stubs still convert size to C int before dispatch.
def test_abstract_io_size_uses_c_int():
    class Size:
        def __init__(self, value):
            self.value = value
            self.calls = 0

        def __index__(self):
            self.calls += 1
            return self.value

    for method in (
        BufferedIOBase().read,
        BufferedIOBase().read1,
        io.TextIOBase().read,
        io.TextIOBase().readline,
    ):
        for value in (-(2**31), 2**31 - 1):
            size = Size(value)
            with assert_raises(io.UnsupportedOperation):
                method(size)
            assert size.calls == 1
        for value in (-(2**31) - 1, 2**31):
            size = Size(value)
            with assert_raises(OverflowError):
                method(size)
            assert size.calls == 1


test_abstract_io_size_uses_c_int()


def test_abstract_io_clinic_parser():
    events = []

    class Index:
        def __init__(self, name, value):
            self.name = name
            self.value = value

        def __index__(self):
            events.append(self.name)
            return self.value

    for cls in (io.IOBase, io.RawIOBase, io.BufferedIOBase, io.TextIOBase):
        stream = cls()
        offset, whence = Index("offset", 0), Index("whence", 1)
        events.clear()
        assert_raises(io.UnsupportedOperation, stream.seek, offset, whence)
        assert events == ["offset", "whence"]
        events.clear()
        assert_raises(OverflowError, stream.seek, Index("offset", 2**31), whence)
        assert events == ["offset"]
        events.clear()
        assert_raises(OverflowError, stream.seek, offset, Index("whence", 2**31))
        assert events == ["offset", "whence"]
        assert_raises(TypeError, stream.seek, None)
        events.clear()
        with assert_raises(TypeError) as caught:
            stream.seek(offset, whence=1)
        assert (
            str(caught.exception)
            == "seek() got an unexpected keyword argument 'whence'"
        )
        assert not events
        with assert_raises(TypeError) as caught:
            stream.truncate(None, size=1)
        assert str(caught.exception) == "truncate() takes at most 1 argument (2 given)"

    for method in (
        BufferedIOBase().read,
        BufferedIOBase().read1,
        BufferedIOBase().write,
        io.TextIOBase().read,
        io.TextIOBase().readline,
        io.TextIOBase().write,
    ):
        events.clear()
        with assert_raises(TypeError) as caught:
            method(Index("argument", 0), unexpected=True)
        assert (
            str(caught.exception)
            == f"{method.__name__}() takes at most 1 argument (2 given)"
        )
        assert not events

    # The abstract wrapper is METH_METHOD with an explicit Clinic parser;
    # the concrete text wrapper is genuine METH_O despite the same arity.
    for stream, expected in (
        (io.TextIOBase(), "argument 1"),
        (TextIOWrapper(BytesIO(), encoding="utf-8"), "argument"),
    ):
        with assert_raises(TypeError) as caught:
            stream.write(b"x")
        assert str(caught.exception) == f"write() {expected} must be str, not bytes"


test_abstract_io_clinic_parser()


def test_textio_seek_callback_lifetimes():
    for start in (False, True):
        for case in ("replace", "error", "control"):
            events = []
            armed = False
            error = ValueError("comparison error")

            def encoder(tag):
                class Encoder(codecs.IncrementalEncoder):
                    def encode(self, input, final=False):
                        return input.encode("ascii")

                    def reset(self):
                        events.append((tag, "reset"))

                    def setstate(self, state):
                        events.append((tag, "setstate", state))

                    def __del__(self):
                        events.append((tag, "drop"))

                return Encoder

            class Position:
                def __eq__(self, other):
                    assert other == 0
                    events.append("compare")
                    if case == "error":
                        raise error
                    if case == "replace":
                        text.reconfigure(encoding=new_name)
                    return start

            class Raw(BytesIO):
                def seek(self, offset, whence=0):
                    result = super().seek(offset, whence)
                    if armed and whence == io.SEEK_END:
                        events.append("seek")
                        return Position()
                    return result

            decoder = codecs.getincrementaldecoder("ascii")
            with (
                ascii_codec("rustpython_seek_old", decoder, encoder("old")) as old_name,
                ascii_codec("rustpython_seek_new", decoder, encoder("new")) as new_name,
            ):
                raw = Raw(b"" if start else b"x")
                text = TextIOWrapper(raw, encoding=old_name, newline="\n")
                events.clear()
                armed = True
                if case == "error":
                    with assert_raises(ValueError) as caught:
                        text.seek(0, io.SEEK_END)
                    assert caught.exception is error
                    assert events == ["seek", "compare"]
                else:
                    assert isinstance(text.seek(0, io.SEEK_END), Position)
                    if case == "replace":
                        expected = ["seek", "compare", ("old", "drop")]
                        expected += (
                            [("new", "reset")]
                            if start
                            else [("new", "setstate", 0), ("new", "setstate", 0)]
                        )
                    else:
                        expected = ["seek", "compare"]
                        expected += (
                            [("old", "reset")] if start else [("old", "setstate", 0)]
                        )
                    assert events == expected, events
                armed = False
                text.close()

    for mode in ("seek_end", "seek_set"):
        events = []
        armed = False

        def reinitialize():
            text.__init__(BytesIO(), encoding="ascii", newline="\n")
            events.append("reinit returned")

        class Position:
            def __eq__(self, other):
                events.append("compare")
                reinitialize()
                return True

        class Raw(BytesIO):
            def seek(self, offset, whence=0):
                result = super().seek(offset, whence)
                if armed:
                    events.append("seek")
                    if mode == "seek_end" and whence == io.SEEK_END:
                        return Position()
                return result

            def __del__(self):
                events.append("old buffer drop")

        class Decoder(codecs.IncrementalDecoder):
            def decode(self, input, final=False):
                return bytes(input).decode("ascii")

            def reset(self):
                if armed and mode == "seek_set":
                    events.append("decoder reset")
                    reinitialize()

        with ascii_codec("rustpython_seek_buffer", Decoder) as name:
            text = TextIOWrapper(Raw(b"x"), encoding=name, newline="\n")
            events.clear()
            armed = True
            text.seek(0, io.SEEK_END if mode == "seek_end" else io.SEEK_SET)
            assert events == [
                "seek",
                "compare" if mode == "seek_end" else "decoder reset",
                "old buffer drop",
                "reinit returned",
            ]
            armed = False
            text.close()


test_textio_seek_callback_lifetimes()


def test_textio_seek_restore_releases_buffer():
    events = []
    armed = False

    class Raw(BytesIO):
        def read(self, n=-1):
            if armed:
                events.append(("read", n))
            return super().read(n)

        def seek(self, pos, whence=0):
            if armed:
                events.append(("seek", pos, whence))
            return super().seek(pos, whence)

        def __del__(self):
            events.append("old buffer drop")

    class Decoder(codecs.IncrementalDecoder):
        def decode(self, input, final=False):
            result = "".join(chr(x) * 2 for x in input)
            if armed:
                events.append(("decode", bytes(input), final))
                text.__init__(BytesIO(), encoding="ascii", newline="\n")
                events.append("reinit returned")
            return result

        def getstate(self):
            return (b"", 0)

        def setstate(self, state):
            pass

    with ascii_codec("rustpython_seek_restore_buffer", Decoder) as name:
        text = TextIOWrapper(Raw(b"abcdef"), encoding=name, newline="\n")
        assert text.read(1) == "a"
        cookie = text.tell()
        events.clear()
        armed = True
        assert text.seek(cookie) == cookie
        assert events == [
            ("seek", 0, 0),
            ("read", 1),
            ("decode", b"a", False),
            "old buffer drop",
            "reinit returned",
        ]
        armed = False
        text.close()


test_textio_seek_restore_releases_buffer()


# Clinic validates the mode before invoking closefd or processing the file.
def test_raw_io_mode_conversion():
    import _io

    class FileName:
        def __fspath__(self):
            raise AssertionError("mode must be checked before the file name")

    class CloseFD:
        def __bool__(self):
            raise AssertionError("mode must be checked before closefd")

    types = [FileIO]
    if hasattr(_io, "_WindowsConsoleIO"):
        types.append(_io._WindowsConsoleIO)
    for raw_type in types:
        for value in (None, 0, b"r", object()):
            type_name = "None" if value is None else type(value).__name__
            with assert_raises(TypeError) as caught:
                raw_type(FileName(), value, CloseFD())
            assert str(caught.exception) == (
                f"{raw_type.__name__}() argument 'mode' must be str, not {type_name}"
            )
        for mode in ("r\0", "r\0b"):
            with assert_raises(ValueError) as caught:
                raw_type(FileName(), mode, CloseFD())
            assert str(caught.exception) == "embedded null character"
        with assert_raises(UnicodeEncodeError):
            raw_type(FileName(), "\ud800", CloseFD())

    with TemporaryDirectory() as directory:
        with FileIO(os.path.join(directory, "mode"), "w+b") as stream:
            prior_mode = stream.mode
            for mode, exc in (
                (None, TypeError),
                (b"r", TypeError),
                ("r\0", ValueError),
            ):
                with assert_raises(exc):
                    stream.__init__(FileName(), mode, CloseFD())
                assert not stream.closed
                assert stream.mode == prior_mode


test_raw_io_mode_conversion()


# CPython's native call convention is determined by method flags, not just
# the number of parameters in its displayed signature.
def test_concrete_io_clinic_argument_counts():
    for method in (
        BytesIO().write,
        BytesIO().readinto,
        BytesIO().writelines,
        StringIO().write,
        StringIO().__setstate__,
        BufferedReader(BytesIO()).readinto,
        BufferedReader(BytesIO()).readinto1,
        BufferedWriter(BytesIO()).write,
        TextIOWrapper(BytesIO(), encoding="utf-8").write,
        IncrementalNewlineDecoder(None, False).setstate,
    ):
        receiver = method.__self__
        descriptor = getattr(type(receiver), method.__name__)
        for args in ((), (None, None)):
            expected = f"{method.__qualname__}() takes exactly one argument ({len(args)} given)"
            with assert_raises(TypeError) as caught:
                method(*args)
            assert str(caught.exception) == expected
            with assert_raises(TypeError) as caught:
                descriptor(receiver, *args)
            assert str(caught.exception) == expected

    pair = BufferedRWPair(BytesIO(), BytesIO())
    for method, owner in (
        (pair.readinto, "BufferedReader"),
        (pair.readinto1, "BufferedReader"),
        (pair.write, "BufferedWriter"),
    ):
        with assert_raises(TypeError) as caught:
            method()
        assert (
            str(caught.exception)
            == f"{owner}.{method.__name__}() takes exactly one argument (0 given)"
        )

    # METH_METHOD has an explicit zero-argument or UnpackKeywords wrapper.
    with assert_raises(TypeError) as caught:
        BytesIO().getbuffer(unexpected=True)
    assert str(caught.exception) == "getbuffer() takes no arguments"

    with TemporaryDirectory() as directory:
        with FileIO(os.path.join(directory, "clinic"), "w+b") as stream:
            for method in (stream.readinto, stream.write):
                with assert_raises(TypeError) as caught:
                    method()
                assert (
                    str(caught.exception)
                    == f"{method.__name__}() takes exactly 1 positional argument (0 given)"
                )
            for method in (
                stream.read,
                stream.truncate,
                BufferedWriter(BytesIO()).truncate,
            ):
                with assert_raises(TypeError) as caught:
                    method(unexpected=True)
                assert (
                    str(caught.exception)
                    == f"{method.__name__}() got an unexpected keyword argument 'unexpected'"
                )
            for method in (stream.readall, stream.close):
                with assert_raises(TypeError) as caught:
                    method(unexpected=True)
                assert (
                    str(caught.exception) == f"{method.__name__}() takes no arguments"
                )
            assert not stream.closed


test_concrete_io_clinic_argument_counts()


def test_writable_io_buffer_conversion():
    import _io

    class Abstract(io.BufferedIOBase):
        def read(self, size):
            return b"abcdef"[:size]

        read1 = read

    class Exporter:
        def __init__(self, fail=False):
            self.fail = fail
            self.events = []
            self.data = bytearray(6)

        def __buffer__(self, flags):
            self.events.append(flags)
            if self.fail:
                raise ArithmeticError("buffer callback failed")
            return memoryview(self.data)

        def __release_buffer__(self, view):
            self.events.append("release")

    released = memoryview(bytearray(1))
    released.release()

    def check_invalid(method, argument="argument"):
        bad = Exporter(fail=True)
        for value in (
            None,
            "text",
            3,
            b"bytes",
            memoryview(b"bytes"),
            memoryview(bytearray(6))[::2],
            released,
            bad,
        ):
            name = "None" if value is None else type(value).__name__
            with assert_raises(TypeError) as caught:
                method(value)
            assert str(caught.exception) == (
                f"{method.__name__}() {argument} must be read-write bytes-like object, not {name}"
            )
        assert bad.events == [1]

    with TemporaryDirectory() as directory:
        path = os.path.join(directory, "writable-buffer")
        with FileIO(path, "w+b") as stream:
            assert stream.write(b"abcdef") == 6
        streams = (
            (BytesIO(b"abcdef"), "argument", ("readinto",)),
            (Abstract(), "argument", ("readinto", "readinto1")),
            (BufferedReader(BytesIO(b"abcdef")), "argument", ("readinto", "readinto1")),
            (BufferedRandom(BytesIO(b"abcdef")), "argument", ("readinto", "readinto1")),
            (
                BufferedRWPair(BytesIO(b"abcdef"), BytesIO()),
                "argument",
                ("readinto", "readinto1"),
            ),
            (FileIO(path), "argument 1", ("readinto",)),
        )
        for stream, argument, methods in streams:
            for method in methods:
                check_invalid(getattr(stream, method), argument)
            exporter = Exporter()
            assert stream.readinto(exporter) == 6
            assert exporter.data == b"abcdef"
            assert exporter.events == [1, "release"]
            stream.close()
            for method in methods:
                check_invalid(getattr(stream, method), argument)

        if hasattr(os, "readinto"):
            with FileIO(path) as stream:
                with assert_raises(TypeError) as caught:
                    os.readinto(stream.fileno(), b"")
                assert str(caught.exception) == (
                    "readinto() argument 2 must be read-write bytes-like object, not bytes"
                )
                exporter = Exporter()
                assert os.readinto(stream.fileno(), exporter) == 6
                assert exporter.data == b"abcdef"
                assert exporter.events == [1, "release"]

    if hasattr(_io, "_WindowsConsoleIO"):
        console_type = _io._WindowsConsoleIO
        console = console_type.__new__(console_type)
        check_invalid(console.readinto, "argument 1")


test_writable_io_buffer_conversion()


def test_textio_reconfigure_reacquires_buffer():
    for stage in ("lookup", "readable", "decoder", "writable", "encoder"):
        wrapper = None
        armed = False
        calls = []

        def callback(name):
            calls.append(name)
            if armed and stage == name:
                wrapper.detach()

        class Raw(BytesIO):
            def readable(self):
                callback("readable")
                return True

            def writable(self):
                callback("writable")
                return True

            def tell(self):
                callback("tell")
                return super().tell()

        def decoder(errors="strict"):
            callback("decoder")
            return codecs.getincrementaldecoder("ascii")(errors)

        def encoder(errors="strict"):
            callback("encoder")
            return codecs.getincrementalencoder("ascii")(errors)

        def search(name):
            if name == "test_reconfigure_buffer":
                callback("lookup")
                return codecs.CodecInfo(
                    name=name,
                    encode=codecs.ascii_encode,
                    decode=codecs.ascii_decode,
                    incrementalencoder=encoder,
                    incrementaldecoder=decoder,
                )

        codecs.register(search)
        try:
            raw = Raw(b"abc")
            raw.seek(1)
            wrapper = TextIOWrapper(raw, encoding="latin-1")
            calls.clear()
            armed = True
            with assert_raises(ValueError) as caught:
                wrapper.reconfigure(
                    encoding="test_reconfigure_buffer", line_buffering=True
                )
            armed = False
            assert str(caught.exception) == "underlying buffer has been detached"
            order = ["lookup", "readable", "decoder", "writable", "encoder"]
            expected_count = (
                1 if stage == "lookup" else 3 if stage in ("readable", "decoder") else 5
            )
            assert calls == order[:expected_count]
            assert wrapper.encoding == (
                "latin-1" if expected_count < 5 else "test_reconfigure_buffer"
            )
            assert not wrapper.line_buffering
        finally:
            codecs.unregister(search)


def test_textio_encoder_initial_state_errors():
    for position in (0, 1):
        for error_type in (AttributeError, ValueError):
            error = error_type("encoder setstate failure")
            calls = []

            class Encoder(codecs.IncrementalEncoder):
                def encode(self, text, final=False):
                    return text.encode("ascii")

                def setstate(self, state):
                    calls.append(state)
                    raise error

            def search(name):
                if name == "test_encoder_initial_state":
                    return codecs.CodecInfo(
                        name=name,
                        encode=codecs.ascii_encode,
                        decode=codecs.ascii_decode,
                        incrementalencoder=Encoder,
                        incrementaldecoder=codecs.getincrementaldecoder("ascii"),
                    )

            codecs.register(search)
            try:
                raw = BytesIO(b"x")
                raw.seek(position)
                if position:
                    with assert_raises(error_type) as caught:
                        TextIOWrapper(raw, encoding="test_encoder_initial_state")
                    assert caught.exception is error
                    assert calls == [0]
                else:
                    stream = TextIOWrapper(raw, encoding="test_encoder_initial_state")
                    assert not calls
                    stream.detach()

                raw = BytesIO(b"x")
                raw.seek(position)
                calls.clear()
                stream = TextIOWrapper(raw, encoding="ascii")

                def change():
                    stream.reconfigure(
                        encoding="test_encoder_initial_state",
                        errors="ignore",
                        line_buffering=True,
                        write_through=True,
                    )

                if position:
                    with assert_raises(error_type) as caught:
                        change()
                    assert caught.exception is error
                    assert calls == [0]
                else:
                    change()
                    assert not calls
                assert stream.encoding == "test_encoder_initial_state"
                assert stream.errors == "ignore"
                assert stream.line_buffering == (position == 0)
                assert stream.write_through == (position == 0)
            finally:
                codecs.unregister(search)


test_textio_reconfigure_reacquires_buffer()
test_textio_encoder_initial_state_errors()


def test_textio_partial_initialization():
    class Buffer(BytesIO):
        name = "partial"

        def fileno(self):
            return 55

        def readable(self):
            if stage == "readable":
                raise error
            return True

        def writable(self):
            if stage == "writable":
                raise error
            return True

        def seekable(self):
            if stage == "seekable":
                raise error
            return True

        @property
        def read1(self):
            if stage == "read1":
                raise error
            return super().read1

        def tell(self):
            if stage == "tell":
                raise error
            return super().tell()

    for existing in (False, True):
        for stage in (
            "errors",
            "newline",
            "codec",
            "readable",
            "writable",
            "seekable",
            "read1",
            "tell",
            "success",
        ):
            stream = TextIOWrapper.__new__(TextIOWrapper)
            old = BytesIO(b"old")
            if existing:
                stream.__init__(old, encoding="latin1", line_buffering=True)
            buffer = Buffer(b"new")
            error = RuntimeError(stage)
            kwargs = {"encoding": "utf-8", "write_through": True}
            if stage == "errors":
                kwargs["errors"] = 42
                expected = TypeError
            elif stage == "newline":
                kwargs["newline"] = "invalid"
                expected = ValueError
            elif stage == "codec":
                kwargs["encoding"] = "not-a-real-codec"
                expected = LookupError
            elif stage == "success":
                stream.__init__(buffer, **kwargs)
                assert stream.read() == "new"
                assert stream.detach() is buffer
                continue
            else:
                expected = RuntimeError
            with assert_raises(expected) as caught:
                stream.__init__(buffer, **kwargs)
            if expected is RuntimeError:
                assert caught.exception is error
            assert stream.closed is True
            assert_raises(ValueError, lambda: stream.errors)
            assert_raises(ValueError, stream.read, 1)
            if stage in ("errors", "newline") and existing:
                assert stream.buffer is old
                assert stream.encoding == "latin1"
                assert stream.line_buffering is True
                assert stream.write_through is False
            elif stage in ("errors", "newline", "codec"):
                assert_raises(ValueError, lambda: stream.buffer)
                assert stream.encoding is None
                assert stream.line_buffering is existing
                assert stream.write_through is False
            else:
                assert stream.buffer is buffer
                assert stream.encoding == "utf-8"
                assert stream.line_buffering is False
                assert stream.write_through is True
                assert stream.name == "partial"
                assert stream.fileno() == 55
                assert stream.isatty() is False
            # A failed initialization remains usable for a subsequent __init__.
            replacement = BytesIO(b"again")
            stream.__init__(replacement, encoding="utf-8")
            assert stream.read() == "again"
            assert stream.detach() is replacement


test_textio_partial_initialization()


def test_textio_reentrant_initialization():
    for stage in (
        "readable",
        "writable",
        "seekable",
        "read1",
        "tell",
        "decoder",
        "encoder",
        "lookup",
    ):
        stream = TextIOWrapper.__new__(TextIOWrapper)
        nested = BytesIO(b"nested")
        entered = False

        def reinit(where):
            nonlocal entered
            if stage == where and not entered:
                entered = True
                stream.__init__(nested, encoding="latin1", write_through=True)
                assert stream.buffer is nested
                assert stream.encoding == "latin1"

        class Buffer(BytesIO):
            def readable(self):
                reinit("readable")
                return True

            def writable(self):
                reinit("writable")
                return True

            def seekable(self):
                reinit("seekable")
                return True

            @property
            def read1(self):
                reinit("read1")
                return super().read1

            def tell(self):
                reinit("tell")
                return super().tell()

        class Decoder(codecs.getincrementaldecoder("ascii")):
            def __init__(self, errors="strict"):
                reinit("decoder")
                super().__init__(errors)

        class Encoder(codecs.getincrementalencoder("ascii")):
            def __init__(self, errors="strict"):
                reinit("encoder")
                super().__init__(errors)

        def search(name):
            if name == "test_nested_textio_init":
                reinit("lookup")
                return codecs.CodecInfo(
                    name=name,
                    encode=codecs.ascii_encode,
                    decode=codecs.ascii_decode,
                    incrementaldecoder=Decoder,
                    incrementalencoder=Encoder,
                )

        codecs.register(search)
        try:
            outer = Buffer(b"outer")
            stream.__init__(outer, encoding="test_nested_textio_init")
            assert entered
            assert stream.encoding == "latin1"
            assert stream.closed is False
            # Codec lookup runs before publication of the outer buffer;
            # subsequent buffer/codec callbacks use the current receiver.
            expected = outer if stage == "lookup" else nested
            assert stream.buffer is expected
            assert stream.write_through is (stage != "lookup")
            assert stream.read(1) == ("o" if stage == "lookup" else "n")
            assert stream.detach() is expected
        finally:
            codecs.unregister(search)


test_textio_reentrant_initialization()


def test_textio_native_locale_and_default_encoding_warning():
    import locale
    import subprocess

    expected = locale.getencoding()
    original = locale.getencoding
    try:
        locale.getencoding = lambda: "not-a-real-encoding"
        with TextIOWrapper(BytesIO(), encoding="locale") as stream:
            assert stream.encoding == expected
        with TextIOWrapper(BytesIO()) as stream:
            assert stream.encoding == ("utf-8" if sys.flags.utf8_mode else expected)
    finally:
        locale.getencoding = original

    # Warning precedes implementation-level validation, but explicitly
    # selecting an encoding (including "locale") suppresses it.
    code = """
import io
import warnings
with warnings.catch_warnings():
    warnings.simplefilter("error", EncodingWarning)
    for kwargs in ({}, {"errors": 1}, {"newline": "invalid"}):
        try:
            io.TextIOWrapper(io.BytesIO(), **kwargs)
        except EncodingWarning:
            pass
        else:
            raise AssertionError("missing EncodingWarning")
    for encoding in ("utf-8", "locale"):
        with io.TextIOWrapper(io.BytesIO(), encoding=encoding):
            pass
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always", EncodingWarning)
    with io.TextIOWrapper(io.BytesIO()):
        pass
    assert len(caught) == 1 and caught[0].category is EncodingWarning
"""
    subprocess.run(
        [sys.executable, "-X", "warn_default_encoding", "-c", code], check=True
    )


if sys.platform not in ("wasi", "emscripten") and sys.executable:
    test_textio_native_locale_and_default_encoding_warning()


def test_textio_read_decoder_chunks():
    class Decoded(str):
        pass

    class Decoder(codecs.IncrementalDecoder):
        def decode(self, data, final=False):
            return Decoded(bytes(data).decode("latin-1").replace("!", "\ud800"))

    class Raw(BytesIO):
        def read1(self, size=-1):
            return super().read(min(size, 2))

    class Pipe(Raw):
        def seekable(self):
            return False

    def search(name):
        if name == "test_read_decoder_chunks":
            return codecs.CodecInfo(
                name=name,
                encode=codecs.ascii_encode,
                decode=codecs.ascii_decode,
                incrementaldecoder=Decoder,
                incrementalencoder=codecs.getincrementalencoder("ascii"),
            )

    codecs.register(search)
    try:
        for raw_type in (Raw, Pipe):
            for data, sizes, expected in (
                (b"", (1, 0, -1), ((str, ""), (Decoded, ""), (str, ""))),
                (b"a", (2, 0, -1), ((str, "a"), (Decoded, ""), (str, ""))),
                (b"a!", (1, 0, -1), ((str, "a"), (str, ""), (str, "\ud800"))),
                (b"a!", (2, 0, -1), ((str, "a\ud800"), (str, ""), (Decoded, ""))),
                (b"abcd", (2, 0, -1), ((str, "ab"), (str, ""), (Decoded, "cd"))),
                (b"abcd", (-1, 0, -1), ((Decoded, "abcd"), (str, ""), (Decoded, ""))),
            ):
                with TextIOWrapper(
                    raw_type(data), encoding="test_read_decoder_chunks", newline="\n"
                ) as f:
                    for size, (expected_type, expected_value) in zip(sizes, expected):
                        value = f.read(size)
                        assert type(value) is expected_type, (data, size, type(value))
                        assert value == expected_value

            with TextIOWrapper(
                raw_type(b"a\r\nb"), encoding="test_read_decoder_chunks", newline=None
            ) as f:
                assert f.read(1) == "a"
                assert f.read(1) == "\n"
                value = f.read(1)
                assert type(value) is str and value == "b"
                value = f.read()
                assert type(value) is Decoded and value == ""
    finally:
        codecs.unregister(search)


test_textio_read_decoder_chunks()


def test_textio_read_snapshot_buffer_exports():
    events = []

    class Exporter:
        def __init__(self, data):
            self.data = data

        def __buffer__(self, flags):
            events.append("export")
            return memoryview(self.data)

        def __release_buffer__(self, view):
            events.append("release")

    class Decoder(codecs.IncrementalDecoder):
        def getstate(self):
            events.append("state")
            return b"", 0

        def decode(self, data, final=False):
            events.append("decode")
            return bytes(data).decode("ascii")

    class Raw(BytesIO):
        def read1(self, size=-1):
            return Exporter(super().read(min(size, 2)))

    class Pipe(Raw):
        def seekable(self):
            return False

    class FailingExporter(Exporter):
        def __init__(self, data):
            super().__init__(data)
            self.acquisitions = 0

        def __buffer__(self, flags):
            self.acquisitions += 1
            if self.acquisitions == 2:
                events.append("export")
                raise ValueError("second acquisition")
            return super().__buffer__(flags)

    class LiteralDecoder(Decoder):
        def decode(self, data, final=False):
            events.append("decode")
            return "" if final else "a"

    class FailingRaw(Raw):
        def read1(self, size=-1):
            return FailingExporter(BytesIO.read(self, min(size, 1)))

    class FailingPipe(FailingRaw):
        def seekable(self):
            return False

    def search(name):
        decoders = {
            "test_snapshot_buffer_exports": Decoder,
            "test_snapshot_second_export": LiteralDecoder,
        }
        if name in decoders:
            return codecs.CodecInfo(
                name=name,
                encode=codecs.ascii_encode,
                decode=codecs.ascii_decode,
                incrementaldecoder=decoders[name],
                incrementalencoder=codecs.getincrementalencoder("ascii"),
            )

    codecs.register(search)
    try:
        for raw_type in (Raw, Pipe):
            with TextIOWrapper(
                raw_type(b"ab"), encoding="test_snapshot_buffer_exports", newline="\n"
            ) as stream:
                events.clear()
                assert stream.read(1) == "a"
                expected = ["export", "decode", "export", "release", "release"]
                if raw_type is Raw:
                    expected = ["state", *expected, "export", "release"]
                assert events == expected, events
                events.clear()
                assert stream.read(1) == "b"
                assert not events
                assert stream.read(1) == ""
                assert events == expected, events
        for raw_type in (FailingRaw, FailingPipe):
            with TextIOWrapper(
                raw_type(b"b"), encoding="test_snapshot_second_export", newline="\n"
            ) as stream:
                events.clear()
                if raw_type is FailingRaw:
                    with assert_raises(TypeError) as caught:
                        stream.read(1)
                    assert (
                        str(caught.exception) == "can't concat FailingExporter to bytes"
                    )
                    assert events == ["state", "export", "decode", "release", "export"]
                    events.clear()
                    # Decoding succeeded before snapshot preparation failed.
                    assert stream.read(1) == "a"
                    assert not events
                else:
                    assert stream.read(1) == "a"
                    assert events == ["export", "decode", "release"]
                    events.clear()
                    assert stream.read(1) == ""
                    assert events == ["export", "decode", "release"]
    finally:
        codecs.unregister(search)


test_textio_read_snapshot_buffer_exports()


def test_textio_position_after_caught_reinitialization():
    class Raw(BytesIO):
        def __init__(self, callback):
            super().__init__(b"ab\ncd")
            self.callback = callback
            self.stream = None
            self.caught = 0

        def retry_init(self, callback):
            if (
                callback == self.callback
                and self.stream is not None
                and not self.caught
            ):
                with assert_raises(TypeError):
                    self.stream.__init__(self, errors=42)
                self.caught += 1

        def seek(self, *args):
            result = super().seek(*args)
            self.retry_init("seek")
            return result

        def tell(self):
            result = super().tell()
            self.retry_init("tell")
            return result

        def flush(self):
            super().flush()
            self.retry_init("flush")

        def truncate(self, *args):
            result = super().truncate(*args)
            self.retry_init("truncate")
            return result

    for method, args, expected, callbacks in (
        ("seek", (0,), 0, ("seek", "flush")),
        ("seek", (0, 2), 5, ("seek", "flush")),
        ("tell", (), 0, ("tell", "flush")),
        ("truncate", (2,), 2, ("truncate", "flush")),
    ):
        for callback in callbacks:
            raw = Raw(callback)
            stream = TextIOWrapper(raw, encoding="utf-8")
            raw.stream = stream
            assert getattr(stream, method)(*args) == expected
            assert raw.caught == 1
            raw.stream = None


test_textio_position_after_caught_reinitialization()


def test_textio_lifecycle_after_caught_reinitialization():
    class Raw(BytesIO):
        def __init__(self, callback):
            super().__init__()
            self.callback = callback
            self.stream = None
            self.caught = 0

        def retry_init(self, callback):
            if (
                callback == self.callback
                and self.stream is not None
                and not self.caught
            ):
                with assert_raises(TypeError):
                    self.stream.__init__(self, errors=42)
                self.caught += 1

        def flush(self):
            super().flush()
            self.retry_init("flush")

        def write(self, data):
            written = super().write(data)
            self.retry_init("write")
            return written

    for method, kwargs in (
        ("flush", {}),
        ("close", {}),
        ("detach", {}),
        ("reconfigure", {"line_buffering": True}),
        ("reconfigure", {"encoding": "latin-1"}),
    ):
        for callback in ("write", "flush"):
            raw = Raw(callback)
            stream = TextIOWrapper(raw, encoding="utf-8")
            stream.write("a")
            raw.stream = stream
            result = getattr(stream, method)(**kwargs)
            assert result is (raw if method == "detach" else None)
            assert raw.caught == 1
            assert raw.closed == (method == "close")
            if not raw.closed:
                assert raw.getvalue() == b"a"
            raw.stream = None


test_textio_lifecycle_after_caught_reinitialization()


def test_textio_read_after_caught_reinitialization():
    class Raw(BytesIO):
        def __init__(self, data, callback):
            super().__init__(data)
            self.callback = callback
            self.stream = None
            self.caught = 0

        def retry_init(self, callback):
            if (
                callback == self.callback
                and self.stream is not None
                and not self.caught
            ):
                with assert_raises(TypeError):
                    self.stream.__init__(self, errors=42)
                self.caught += 1

        def read(self, *args):
            data = super().read(*args)
            self.retry_init("read")
            return data

        def read1(self, *args):
            data = super().read1(*args)
            self.retry_init("read1")
            return data

    for initial in (b"abc\n", b""):
        for operation, callback in (
            ("read", "read1"),
            ("readall", "read"),
            ("readline", "read1"),
            ("next", "read1"),
        ):
            raw = Raw(initial, callback)
            stream = TextIOWrapper(raw, encoding="utf-8")
            raw.stream = stream
            if operation == "read":
                assert stream.read(1) == initial[:1].decode()
            elif operation == "readall":
                assert stream.read() == initial.decode()
            elif operation == "readline":
                assert stream.readline() == initial.decode()
            elif initial:
                assert next(stream) == initial.decode()
            else:
                with assert_raises(StopIteration):
                    next(stream)
            assert raw.caught == 1
            raw.stream = None


test_textio_read_after_caught_reinitialization()


def test_textio_write_buffer_and_decoder_state():
    class Raw(BytesIO):
        def __init__(self, data=b""):
            super().__init__(data)
            self.writes = []

        def write(self, data):
            self.writes.append(bytes(data))
            return super().write(data)

    for pieces, expected in (
        (("aa", "aaa", "a"), [b"aaaaa", b"a"]),
        (("aaa", "aaa"), [b"aaaaaa"]),
        (("", "aaa", "aa"), [b"aaaaa"]),
        (("aaaa", "aaaa"), [b"aaaa", b"aaaa"]),
    ):
        raw = Raw()
        with TextIOWrapper(raw, encoding="utf-8", newline="\n") as stream:
            stream._CHUNK_SIZE = 4
            for piece in pieces:
                assert stream.write(piece) == len(piece)
            stream.flush()
            assert raw.writes == expected, raw.writes
            assert raw.getvalue() == "".join(pieces).encode("ascii")

    events = []

    class Pipe(Raw):
        def seekable(self):
            return False

    class Text(str):
        def replace(self, old, new):
            events.append(("replace", old, new))
            return Text(super().replace(old, new))

    class Decoder(codecs.IncrementalDecoder):
        def decode(self, data, final=False):
            return bytes(data).decode("ascii")

        def reset(self):
            events.append(("reset",))

    class EmptyBytes(bytes):
        def __del__(self):
            events.append(("release",))

    class Encoder(codecs.IncrementalEncoder):
        def encode(self, text, final=False):
            events.append(("encode", type(text).__name__, str(text)))
            if not text:
                return EmptyBytes()
            return str(text).encode("ascii")

    def search(name):
        if name == "test_write_buffer_state":
            return codecs.CodecInfo(
                name=name,
                encode=codecs.ascii_encode,
                decode=codecs.ascii_decode,
                incrementaldecoder=Decoder,
                incrementalencoder=Encoder,
            )

    codecs.register(search)
    try:
        for raw_type in (Raw, Pipe):
            for newline, translated in (("\n", "x\n"), ("\r\n", "x\r\n")):
                raw = raw_type(b"abcd")
                with TextIOWrapper(
                    raw, encoding="test_write_buffer_state", newline=newline
                ) as stream:
                    assert stream.read(1) == "a"
                    events.clear()
                    assert stream.write(Text("x\n")) == 2
                    expected = [("encode", "Text", translated), ("reset",)]
                    if newline == "\r\n":
                        expected.insert(0, ("replace", "\n", "\r\n"))
                    assert events == expected, events
                    events.clear()
                    assert stream.write(Text("")) == 0
                    assert events == [("encode", "Text", ""), ("release",), ("reset",)]
                    assert stream.read() == ("" if raw_type is Raw else "bcd")
                    assert raw.getvalue() == b"abcd" + translated.encode("ascii")
    finally:
        codecs.unregister(search)


test_textio_write_buffer_and_decoder_state()


def test_textio_write_after_caught_reinitialization():
    class Raw(BytesIO):
        def __init__(self, initial, callback):
            super().__init__(initial)
            self.callback = callback
            self.stream = None
            self.caught = 0

        def retry_init(self, callback):
            if (
                callback == self.callback
                and self.stream is not None
                and not self.caught
            ):
                with assert_raises(TypeError):
                    self.stream.__init__(self, errors=42)
                self.caught += 1

        def write(self, data):
            written = super().write(data)
            self.retry_init("write")
            return written

        def flush(self):
            super().flush()
            self.retry_init("flush")

    for callback in ("write", "flush"):
        for initial in (b"", b"abcd"):
            for newline, translated in (
                (None, "x" + os.linesep),
                ("\n", "x\n"),
                ("\r\n", "x\r\n"),
            ):
                raw = Raw(initial, callback)
                stream = TextIOWrapper(
                    raw,
                    encoding="utf-8",
                    newline=newline,
                    write_through=True,
                    line_buffering=True,
                )
                if initial:
                    assert stream.read(1) == "a"
                raw.stream = stream
                assert stream.write("x\n") == 2
                assert raw.getvalue() == initial + translated.encode("ascii")
                assert raw.caught == 1
                raw.stream = None


test_textio_write_after_caught_reinitialization()


def test_textio_translated_input_lifetime():
    for encoding in ("utf-8", "cp1252"):
        for newline in ("\r", "\r\n"):
            for write_through in (False, True):
                raw = io.BytesIO()
                stream = io.TextIOWrapper(
                    raw, encoding=encoding, newline=newline, write_through=write_through
                )

                class Text(str):
                    def __del__(self):
                        stream.write("in")

                assert stream.write(Text("out\n")) == 4
                stream.flush()
                assert raw.getvalue() == ("out" + newline + "in").encode(encoding)


test_textio_translated_input_lifetime()


def test_textio_empty_write_finalizers():
    events = []

    def fail_reinit():
        with assert_raises(LookupError):
            stream.__init__(raw, encoding="not-a-real-codec")
        events.append("caught")

    class EmptyText(str):
        def __del__(self):
            fail_reinit()

    for encoding in ("utf-8", "ascii", "cp1252"):
        raw = BytesIO()
        stream = TextIOWrapper(raw, encoding=encoding, newline="\n")
        events.clear()
        assert stream.write(EmptyText("")) == 0
        assert events == ["caught"]

    class EmptyBytes(bytes):
        def __del__(self):
            fail_reinit()

    class Encoder(codecs.IncrementalEncoder):
        def encode(self, text, final=False):
            return EmptyBytes()

    def search(name):
        if name == "test_empty_write_finalizer":
            return codecs.CodecInfo(
                name=name,
                encode=codecs.ascii_encode,
                decode=codecs.ascii_decode,
                incrementalencoder=Encoder,
                incrementaldecoder=codecs.getincrementaldecoder("ascii"),
            )

    codecs.register(search)
    try:
        for line_buffering in (False, True):
            for write_through in (False, True):
                for text in ("x", "x\n"):
                    raw = BytesIO()
                    stream = TextIOWrapper(
                        raw,
                        encoding="test_empty_write_finalizer",
                        newline="\n",
                        line_buffering=line_buffering,
                        write_through=write_through,
                    )
                    events.clear()
                    # Line buffering still needs the underlying buffer, even
                    # when the encoder output finalizer has cleared the state.
                    if line_buffering and text.endswith("\n"):
                        with assert_raises(ValueError):
                            stream.write(text)
                    else:
                        assert stream.write(text) == len(text)
                    assert events == ["caught"]
    finally:
        codecs.unregister(search)


test_textio_empty_write_finalizers()


def test_textio_replacement_finalizer_order():
    import codecs

    callbacks = []

    def error_handler(exc):
        callbacks.append("error")
        return "?", exc.end

    codecs.register_error("textio_replacement_order", error_handler)
    for encoding, errors, prefix in (
        ("utf-8", "strict", "in"),
        ("utf-16", "strict", "in\ufeff"),
        ("ascii", "textio_replacement_order", "in"),
    ):
        for same in (False, True):
            raw = io.BytesIO()
            stream = io.TextIOWrapper(
                raw,
                encoding=encoding,
                errors=errors,
                newline="\r\n",
                write_through=True,
            )
            events = []

            class Replacement(str):
                def __del__(self):
                    events.append("replacement")
                    stream.write("in")

            class Original(str):
                def replace(self, old, new):
                    return self if same else Replacement("é\r\n")

                def __del__(self):
                    events.append("original")

            value = Original("é\n")
            assert stream.write(value) == 2
            char = "?" if encoding == "ascii" else "é"
            expected = char + "\n" if same else prefix + char + "\r\n"
            assert raw.getvalue().decode(encoding) == expected
            assert events == ([] if same else ["replacement"])
            assert callbacks == (["error"] if encoding == "ascii" else [])
            del value
            assert events == (["original"] if same else ["replacement", "original"])
            stream.close()
            callbacks.clear()


test_textio_replacement_finalizer_order()


def test_textio_write_after_encoder_loses_data():
    import codecs

    modes = (
        ("buffered", {}, None),
        ("write_through", {"write_through": True}, None),
        ("line_buffering", {"line_buffering": True}, None),
        ("small_chunk", {}, 1),
    )

    def fail_reinit():
        with assert_raises(LookupError):
            stream.__init__(raw, encoding="not-a-real-codec")
        events.append("caught")

    class Replacement(str):
        def __del__(self):
            fail_reinit()

    class Original(str):
        def replace(self, old, new):
            return Replacement("é\r\n")

    def error_handler(exc):
        if reinit_in_handler:
            fail_reinit()
        return "?", exc.end

    codecs.register_error("textio_reinit_during_write", error_handler)
    for encoding, reinit_in_handler in (
        ("utf-8", False),
        ("ascii", False),
        ("ascii", True),
    ):
        for mode, options, chunk_size in modes:
            raw = io.BytesIO()
            stream = io.TextIOWrapper(
                raw,
                encoding=encoding,
                errors="textio_reinit_during_write",
                newline="\r\n",
                **options,
            )
            if chunk_size is not None:
                stream._CHUNK_SIZE = chunk_size
            events = []
            value = "é\n" if reinit_in_handler else Original("é\n")
            if mode == "buffered":
                assert stream.write(value) == 2
            else:
                with assert_raises(ValueError):
                    stream.write(value)
            assert events == ["caught"]
            assert raw.getvalue() == b""

    class Encoded(bytes):
        def __del__(self):
            events.append("encoded released")

    class Encoder(codecs.IncrementalEncoder):
        def encode(self, text, final=False):
            fail_reinit()
            return Encoded(b"" if empty else b"x")

    def search(name):
        if name == "test_write_encoder_loses_data":
            return codecs.CodecInfo(
                name=name,
                encode=codecs.ascii_encode,
                decode=codecs.ascii_decode,
                incrementalencoder=Encoder,
                incrementaldecoder=codecs.getincrementaldecoder("ascii"),
            )

    codecs.register(search)
    try:
        for mode, options, chunk_size in modes:
            for empty in (False, True):
                raw = io.BytesIO()
                stream = io.TextIOWrapper(
                    raw,
                    encoding="test_write_encoder_loses_data",
                    newline="\r\n",
                    **options,
                )
                if chunk_size is not None:
                    stream._CHUNK_SIZE = chunk_size
                events = []
                if mode == "line_buffering" or (not empty and mode != "buffered"):
                    with assert_raises(ValueError):
                        stream.write("x\n")
                else:
                    assert stream.write("x\n") == 2
                # A small nonempty encoded result survives inside the
                # cleared wrapper until the next successful initialization.
                if mode == "buffered" and not empty:
                    assert events == ["caught"]
                else:
                    assert events == ["caught", "encoded released"]
                stream.__init__(raw, encoding="utf-8")
                assert events == ["caught", "encoded released"]
                assert raw.getvalue() == b""
    finally:
        codecs.unregister(search)


test_textio_write_after_encoder_loses_data()
