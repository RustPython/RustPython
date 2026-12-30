import builtins
import itertools
import pickle
import platform
import sys
from errno import EACCES, ENOENT


def exceptions_eq(e1, e2):
    return type(e1) is type(e2) and e1.args == e2.args


def round_trip_repr(e):
    return exceptions_eq(e, eval(repr(e)))


# KeyError
empty_exc = KeyError()
assert str(empty_exc) == ""
assert round_trip_repr(empty_exc)
assert len(empty_exc.args) == 0
assert type(empty_exc.args) == tuple

exc = KeyError("message")
assert str(exc) == "'message'"
assert round_trip_repr(exc)

assert LookupError.__str__(exc) == "message"

exc = KeyError("message", "another message")
assert str(exc) == "('message', 'another message')"
assert round_trip_repr(exc)
assert exc.args[0] == "message"
assert exc.args[1] == "another message"


class A:
    def __repr__(self):
        return "A()"

    def __str__(self):
        return "str"

    def __eq__(self, other):
        return type(other) is A


exc = KeyError(A())
assert str(exc) == "A()"
assert round_trip_repr(exc)

# ImportError / ModuleNotFoundError
exc = ImportError()
assert exc.name is None
assert exc.path is None
assert exc.msg is None
assert exc.args == ()

exc = ImportError("hello")
assert exc.name is None
assert exc.path is None
assert exc.msg == "hello"
assert exc.args == ("hello",)

exc = ImportError("hello", name="name", path="path")
assert exc.name == "name"
assert exc.path == "path"
assert exc.msg == "hello"
assert exc.args == ("hello",)


class NewException(Exception):
    def __init__(self, value):
        self.value = value


try:
    raise NewException("test")
except NewException as e:
    assert e.value == "test"


exc = SyntaxError("msg", 1, 2, 3, 4, 5)
assert exc.msg == "msg"
assert exc.filename is None
assert exc.lineno is None
assert exc.offset is None
assert exc.text is None

err = SyntaxError("bad bad", ("bad.py", 1, 2, "abcdefg"))
err.msg = "changed"
assert err.msg == "changed"
assert str(err) == "changed (bad.py, line 1)"
del err.msg
assert err.msg is None

# Regression to:
# https://github.com/RustPython/RustPython/issues/2779


class MyError(Exception):
    pass


e = MyError("message")

try:
    raise e from e
except MyError as exc:
    # It was a segmentation fault before, will print info to stdout:
    sys.excepthook(type(exc), exc, exc.__traceback__)
    assert isinstance(exc, MyError)
    assert exc.__cause__ is e
    assert exc.__context__ is None
else:
    assert False, "exception not raised"

try:
    raise ValueError("test") from e
except ValueError as exc:
    sys.excepthook(type(exc), exc, exc.__traceback__)  # ok, will print two excs
    assert isinstance(exc, ValueError)
    assert exc.__cause__ is e
    assert exc.__context__ is None
else:
    assert False, "exception not raised"


# New case:
# potential recursion on `__context__` field

e = MyError("message")

try:
    try:
        raise e
    except MyError as exc:
        raise e
    else:
        assert False, "exception not raised"
except MyError as exc:
    sys.excepthook(type(exc), exc, exc.__traceback__)
    assert exc.__cause__ is None
    assert exc.__context__ is None
else:
    assert False, "exception not raised"

e = MyError("message")

try:
    try:
        raise e
    except MyError as exc:
        raise exc
    else:
        assert False, "exception not raised"
except MyError as exc:
    sys.excepthook(type(exc), exc, exc.__traceback__)
    assert exc.__cause__ is None
    assert exc.__context__ is None
else:
    assert False, "exception not raised"

e = MyError("message")

try:
    try:
        raise e
    except MyError as exc:
        raise e from e
    else:
        assert False, "exception not raised"
except MyError as exc:
    sys.excepthook(type(exc), exc, exc.__traceback__)
    assert exc.__cause__ is e
    assert exc.__context__ is None
else:
    assert False, "exception not raised"

e = MyError("message")

try:
    try:
        raise e
    except MyError as exc:
        raise exc from e
    else:
        assert False, "exception not raised"
except MyError as exc:
    sys.excepthook(type(exc), exc, exc.__traceback__)
    assert exc.__cause__ is e
    assert exc.__context__ is None
else:
    assert False, "exception not raised"


# New case:
# two exception in a recursion loop


class SubError(MyError):
    pass


e = MyError("message")
d = SubError("sub")


try:
    raise e from d
except MyError as exc:
    # It was a segmentation fault before, will print info to stdout:
    sys.excepthook(type(exc), exc, exc.__traceback__)
    assert isinstance(exc, MyError)
    assert exc.__cause__ is d
    assert exc.__context__ is None
else:
    assert False, "exception not raised"

e = MyError("message")

try:
    raise d from e
except SubError as exc:
    # It was a segmentation fault before, will print info to stdout:
    sys.excepthook(type(exc), exc, exc.__traceback__)
    assert isinstance(exc, SubError)
    assert exc.__cause__ is e
    assert exc.__context__ is None
else:
    assert False, "exception not raised"


# New case:
# explicit `__context__` manipulation.

e = MyError("message")
e.__context__ = e

try:
    raise e
except MyError as exc:
    # It was a segmentation fault before, will print info to stdout:
    sys.excepthook(type(exc), exc, exc.__traceback__)
    assert isinstance(exc, MyError)
    assert exc.__cause__ is None
    assert exc.__context__ is e


# Regression to
# https://github.com/RustPython/RustPython/issues/2771

# `BaseException` and `Exception`:
assert BaseException.__new__.__qualname__ == "BaseException.__new__"
assert BaseException.__init__.__qualname__ == "BaseException.__init__"
assert BaseException().__dict__ == {}

# Exception inherits __init__ from BaseException
assert Exception.__new__.__qualname__ == "Exception.__new__", (
    Exception.__new__.__qualname__
)
assert Exception.__init__.__qualname__ == "BaseException.__init__", (
    Exception.__init__.__qualname__
)
assert Exception().__dict__ == {}


# Extends `BaseException`, simple - inherits __init__ from BaseException:
assert KeyboardInterrupt.__new__.__qualname__ == "KeyboardInterrupt.__new__", (
    KeyboardInterrupt.__new__.__qualname__
)
assert KeyboardInterrupt.__init__.__qualname__ == "BaseException.__init__"
assert KeyboardInterrupt().__dict__ == {}


# Extends `BaseException`, complex - has its own __init__:
# SystemExit_init sets self.code based on args length
assert SystemExit.__init__.__qualname__ == "SystemExit.__init__"
assert SystemExit.__dict__.get("__init__") is not None, (
    "SystemExit must have its own __init__"
)
assert SystemExit.__init__ is not BaseException.__init__
assert SystemExit().__dict__ == {}
# SystemExit.code behavior:
assert SystemExit().code is None
assert SystemExit(1).code == 1
assert SystemExit(1, 2).code == (1, 2)
assert SystemExit(1, 2, 3).code == (1, 2, 3)


# Extends `Exception`, simple - inherits __init__ from BaseException:
assert TypeError.__new__.__qualname__ == "TypeError.__new__"
assert TypeError.__init__.__qualname__ == "BaseException.__init__"
assert TypeError().__dict__ == {}


# Extends `Exception`, complex:
assert OSError.__new__.__qualname__ == "OSError.__new__"
assert OSError.__init__.__qualname__ == "OSError.__init__"
assert OSError().__dict__ == {}
assert OSError.errno
assert OSError.strerror
assert OSError(1, 2).errno
assert OSError(1, 2).strerror


# OSError Unexpected number of arguments
w = OSError()
assert w.errno == None
assert not sys.platform.startswith("win") or w.winerror == None
assert w.strerror == None
assert w.filename == None
assert w.filename2 == None
assert str(w) == ""
x = pickle.loads(pickle.dumps(w, 4))
assert type(w) == type(x)
assert x.errno == None
assert not sys.platform.startswith("win") or x.winerror == None
assert x.strerror == None
assert x.filename == None
assert x.filename2 == None
assert str(x) == ""

w = OSError(0)
assert w.errno == None
assert not sys.platform.startswith("win") or w.winerror == None
assert w.strerror == None
assert w.filename == None
assert w.filename2 == None
assert str(w) == "0"
x = pickle.loads(pickle.dumps(w, 4))
assert type(w) == type(x)
assert x.errno == None
assert not sys.platform.startswith("win") or x.winerror == None
assert x.strerror == None
assert x.filename == None
assert x.filename2 == None
assert str(x) == "0"

w = OSError("foo")
assert w.errno == None
assert not sys.platform.startswith("win") or w.winerror == None
assert w.strerror == None
assert w.filename == None
assert w.filename2 == None
assert str(w) == "foo"
x = pickle.loads(pickle.dumps(w, 4))
assert type(w) == type(x)
assert x.errno == None
assert not sys.platform.startswith("win") or x.winerror == None
assert x.strerror == None
assert x.filename == None
assert x.filename2 == None
assert str(x) == "foo"

w = OSError("a", "b", "c", "d", "e", "f")
assert w.errno == None
assert not sys.platform.startswith("win") or w.winerror == None
assert w.strerror == None
assert w.filename == None
assert w.filename2 == None
assert str(w) == "('a', 'b', 'c', 'd', 'e', 'f')"
x = pickle.loads(pickle.dumps(w, 4))
assert type(w) == type(x)
assert x.errno == None
assert not sys.platform.startswith("win") or x.winerror == None
assert x.strerror == None
assert x.filename == None
assert x.filename2 == None
assert str(x) == "('a', 'b', 'c', 'd', 'e', 'f')"

# An errno int subclass is looked up using its original hash and equality.
errno_events = []


class RedirectErrno(int):
    def __hash__(self):
        errno_events.append("hash")
        return EACCES

    def __eq__(self, other):
        errno_events.append(("eq", other))
        return other == EACCES


source_errno = RedirectErrno(ENOENT)
err = OSError(source_errno, "message")
assert type(err) is PermissionError and err.errno is source_errno
assert errno_events == ["hash", ("eq", EACCES)]

# An explicitly chosen OSError subtype never does the errno lookup.
errno_events.clear()
assert type(FileNotFoundError(source_errno, "message")) is FileNotFoundError
assert not errno_events


class HashFailureErrno(int):
    def __hash__(self):
        raise ValueError("errno hash")


try:
    OSError(HashFailureErrno(ENOENT), "message")
except ValueError as err:
    assert str(err) == "errno hash"
else:
    raise AssertionError("OSError dropped the errno hashing error")


# OSError uses stored fields, including an explicitly assigned None.
assert str(OSError(None, None)) == "[Errno None] None"
missing_first = OSError(2, None, None, None, "second")
assert missing_first.filename2 is None
assert missing_first.args == (2, None, None, None, "second")


class WithCustomErrno(OSError):
    @property
    def errno(self):
        raise AssertionError("OSError.__str__ should not read the property")


custom_errno = WithCustomErrno(2, "missing\ud800", "first")
assert str(custom_errno) == "[Errno 2] missing\ud800: 'first'"
custom_errno.filename2 = None
assert str(custom_errno).endswith("'first' -> None")
del custom_errno.filename2
assert str(custom_errno).endswith("'first'")

# An explicit Python winerror=None differs from a native errno-only error.
if sys.platform == "win32":
    marker = FileNotFoundError(2, "missing", "first", None)
    assert marker.winerror is None
    assert str(marker) == "[WinError None] missing: 'first'"
    del marker.winerror
    assert str(marker) == "[Errno 2] missing: 'first'"


class BadWrittenCount:
    def __index__(self):
        raise LookupError("invalid written count")


for count, error_type, message in (
    (1.5, TypeError, "'float' object cannot be interpreted as an integer"),
    (sys.maxsize + 1, ValueError, "cannot fit 'int' into an index-sized integer"),
    (BadWrittenCount(), LookupError, "invalid written count"),
):
    try:
        BlockingIOError(11, "wait", count)
    except error_type as exc:
        assert str(exc) == message
    else:
        raise AssertionError("invalid written count was accepted")


# Custom `__new__` and `__init__`:
assert ImportError.__init__.__qualname__ == "ImportError.__init__"
assert ImportError(name="a").name == "a"
# ModuleNotFoundError inherits __init__ from ImportError via MRO (MiddlingExtendsException)
assert ModuleNotFoundError.__init__.__qualname__ == "ImportError.__init__"
assert ModuleNotFoundError(name="a").name == "a"


# Check that all exceptions have string `__doc__`:
for exc in filter(
    lambda obj: isinstance(obj, BaseException),
    vars(builtins).values(),
):
    assert isinstance(exc.__doc__, str)


# except* handling should normalize non-group exceptions
try:
    raise ValueError("x")
except* ValueError as err:
    assert isinstance(err, ExceptionGroup)
    assert len(err.exceptions) == 1
    assert isinstance(err.exceptions[0], ValueError)
    assert err.exceptions[0].args == ("x",)
else:
    assert False, "except* handler did not run"

# The exceptions argument is a sequence, so an arbitrary iterable must be
# rejected rather than drained.
try:
    ExceptionGroup("m", itertools.count())
except TypeError:
    pass
else:
    assert False, "ExceptionGroup accepted an unbounded iterable"

# ImportError.__reduce__ has to cope with the exception carrying no args.
assert pickle.loads(pickle.dumps(ImportError())).args == ()
restored = pickle.loads(pickle.dumps(ImportError("m", name="n", path="p")))
assert restored.args == ("m",)
assert restored.name == "n"
assert restored.path == "p"


# Same-named subclasses must not take the builtin's errno dispatch path.
def check_oserror_type_identity():
    import errno

    class OSError(builtins.OSError):
        pass

    class RenamedError(builtins.OSError):
        pass

    RenamedError.__name__ = "OSError"
    for cls in (OSError, RenamedError):
        for code in (errno.ENOENT, errno.EACCES):
            assert type(cls(code, "message")) is cls


check_oserror_type_identity()


def check_oserror_reduce_state():
    class Override(OSError):
        @property
        def filename(self):
            raise AssertionError("reduction must not read Python attributes")

        @property
        def filename2(self):
            raise AssertionError("reduction must not read Python attributes")

    exc = Override(0, "msg", "first", None, "second")
    assert exc.__reduce__() == (Override, (0, "msg", "first", None, "second"))
    exc.args = (0, "changed", "marker")
    cls, args = exc.__reduce__()
    assert cls is Override and args is exc.args

    exc = OSError(0, "msg")
    exc.filename = None
    cls, args = exc.__reduce__()
    assert cls is OSError and args == (0, "msg", None)
    state = exc.__dict__
    assert exc.__reduce__()[2] is state

    exc = OSError(0, "msg", "first", None, "second")
    exc.flag = True
    restored = pickle.loads(pickle.dumps(exc))
    assert restored.args == (0, "msg")
    assert (restored.filename, restored.filename2) == ("first", "second")
    assert restored.flag is True


check_oserror_reduce_state()


def test_except_star_metadata_distinguishes_raised_and_reraised():
    for attr in (None, "__cause__", "__context__", "__traceback__", "__notes__"):
        for explicit in (False, True):
            try:
                try:
                    raise ExceptionGroup("original", [ValueError("v"), TypeError("t")])
                except* ValueError as group:
                    if attr in ("__cause__", "__context__"):
                        setattr(group, attr, RuntimeError("metadata"))
                    elif attr == "__traceback__":
                        group.__traceback__ = None
                    elif attr == "__notes__":
                        group.add_note("note")
                    if explicit:
                        raise group
                    raise
            except ExceptionGroup as result:
                if explicit or attr in ("__cause__", "__context__", "__traceback__"):
                    assert result.message == ""
                    first, second = result.exceptions
                    assert first.message == second.message == "original"
                    assert [type(first.exceptions[0]), type(second.exceptions[0])] == [
                        ValueError,
                        TypeError,
                    ]
                else:
                    assert result.message == "original"
                    assert [type(exc) for exc in result.exceptions] == [
                        ValueError,
                        TypeError,
                    ]
            else:
                assert False, "expected the exception group to propagate"


test_except_star_metadata_distinguishes_raised_and_reraised()
