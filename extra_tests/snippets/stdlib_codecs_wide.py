# Shared wide / escape codecs from rustpython-common.

assert "hi".encode("utf-16-le") == b"h\x00i\x00"
assert "hi".encode("utf-16-be") == b"\x00h\x00i"
assert b"h\x00i\x00".decode("utf-16-le") == "hi"
assert b"\x00h\x00i".decode("utf-16-be") == "hi"

# BOM form: native utf-16 writes a BOM and decodes it back.
assert "hi".encode("utf-16").decode("utf-16") == "hi"
assert "hi".encode("utf-32").decode("utf-32") == "hi"
assert "hi".encode("utf-32-le") == b"h\x00\x00\x00i\x00\x00\x00"
assert b"h\x00\x00\x00i\x00\x00\x00".decode("utf-32-le") == "hi"

assert "café".encode("unicode-escape") == b"caf\\xe9"
assert b"caf\\xe9".decode("unicode-escape") == "café"
assert "A\u0100".encode("raw-unicode-escape") == b"A\\u0100"
assert b"A\\u0100".decode("raw-unicode-escape") == "A\u0100"

assert "+".encode("utf-7") == b"+-"
assert b"+-".decode("utf-7") == "+"

import _codecs

# Encoder counts are characters consumed, not the size of the encoded bytes.
assert _codecs.utf_8_encode("é😀") == (b"\xc3\xa9\xf0\x9f\x98\x80", 2)
assert _codecs.utf_8_encode("a\ud800b", "surrogatepass") == (b"a\xed\xa0\x80b", 3)

assert _codecs.escape_encode(b"a\tb") == (b"a\\tb", 3)
assert _codecs.escape_decode(rb"a\tb") == (b"a\tb", 4)
assert _codecs.utf_16_ex_decode(b"\xff\xfeh\x00i\x00", "strict", 0, True)[0] == "hi"
assert (
    _codecs.utf_32_ex_decode(b"\xff\xfe\x00\x00h\x00\x00\x00", "strict", 0, True)[0]
    == "h"
)

# An explicit byte order wins over the BOM of the other one, in the error too.
for decode, order, data, encoding in (
    (_codecs.utf_16_ex_decode, -1, b"\xfe\xff\x00\xd8", "utf-16-le"),
    (_codecs.utf_16_ex_decode, 1, b"\xff\xfe\xd8\x00", "utf-16-be"),
    (_codecs.utf_32_ex_decode, -1, b"\x00\x00\xfe\xff", "utf-32-le"),
    (_codecs.utf_32_ex_decode, 1, b"\xff\xfe\x00\x00", "utf-32-be"),
):
    try:
        decode(data, "strict", order, True)
    except UnicodeDecodeError as e:
        assert e.encoding == encoding, (order, data, e.encoding)
    else:
        assert False, (order, data)
assert _codecs.utf_16_ex_decode(b"\xfe\xff\x00\xd8", "surrogatepass", -1, True) == (
    "\ufffe\ud800",
    4,
    -1,
)
assert _codecs.utf_16_ex_decode(b"\xff\xfe\xd8\x00", "surrogatepass", 1, True) == (
    "\ufffe\ud800",
    4,
    1,
)

# `final` is converted by truth value, not by type.
assert _codecs.utf_8_decode(b"\xc3", "strict", None) == ("", 0)
assert _codecs.utf_8_decode(b"a", "strict", "x") == ("a", 1)
assert _codecs.utf_7_decode(b"+", "strict", None) == ("", 0)
assert _codecs.utf_16_le_decode(b"a", "strict", None) == ("", 0)
assert _codecs.utf_16_ex_decode(b"a", "strict", 0, None) == ("", 0, 0)
assert _codecs.utf_32_decode(b"a", "strict", None) == ("", 0)
assert _codecs.unicode_escape_decode(b"\\", "strict", None) == ("", 0)
assert _codecs.raw_unicode_escape_decode(b"\\u00", "strict", []) == ("", 0)


# Lookup errors preserve the requested spelling, while search hooks receive
# the Python 3.15 normalized registry key.
import codecs

seen_encoding_names = []


def record_unknown_encoding(name):
    seen_encoding_names.append(name)
    return None


codecs.register(record_unknown_encoding)
try:
    for requested, normalized in (
        ("NO Such  Codec!", "no-such--codec!"),
        ("x_ weird--Ω .Ab", "x_-weird--Ω-.ab"),
    ):
        for lookup in (
            codecs.lookup,
            lambda name: codecs.encode("value", name),
            lambda name: codecs.decode(b"value", name),
            lambda name: "value".encode(name),
            lambda name: b"value".decode(name),
        ):
            try:
                lookup(requested)
            except LookupError as error:
                assert str(error) == "unknown encoding: " + requested
            else:
                assert False, "unknown encoding was accepted"
            assert seen_encoding_names[-1] == normalized
finally:
    codecs.unregister(record_unknown_encoding)


# The encodings helper preserves case and dots, unlike registry lookup keys.
import encodings
import warnings


class EncodingName(str):
    pass


for encoding, expected in (
    ("", ""),
    ("UTF-8", "UTF_8"),
    ("  .UTF--8.  ", ".UTF_8."),
    ("---", ""),
    ("A__-- B", "A_B"),
    ("AéB", "A_B"),
    ("éUTF-8Ω", "UTF_8"),
    ("A😀B", "A_B"),
    ("UTF-8\x00ignored", "UTF_8"),
    ("\x00UTF-8", ""),
):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        assert _codecs._normalize_encoding(encoding) == expected
        assert _codecs._normalize_encoding(encoding=EncodingName(encoding)) == expected
        assert not caught

for encoding in (b"UTF-8", bytearray(b"UTF-8"), None, 1):
    try:
        _codecs._normalize_encoding(encoding)
    except TypeError:
        pass
    else:
        assert False, "non-string encoding was accepted"

# UTF-8 validation precedes scanning, including a surrogate after NUL.
for encoding in ("A\ud800B", "A\x00\ud800B"):
    try:
        _codecs._normalize_encoding(encoding)
    except UnicodeEncodeError as error:
        assert error.encoding == "utf-8"
        assert error.object == encoding
        assert error.start == encoding.index("\ud800")
        assert error.end == error.start + 1
    else:
        assert False, "surrogate encoding was accepted"

with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    assert encodings.normalize_encoding(b"UTF-8") == "UTF_8"
    assert not caught
    assert encodings.normalize_encoding("AéB") == "A_B"
    assert len(caught) == 1
    assert caught[0].category is DeprecationWarning

try:
    encodings.normalize_encoding(b"UTF-\xff")
except UnicodeDecodeError:
    pass
else:
    assert False, "non-ASCII bytes encoding was accepted"

for args, kwargs in (
    ((), {}),
    (("UTF-8", "ASCII"), {}),
    (("UTF-8",), {"encoding": "ASCII"}),
    ((), {"name": "UTF-8"}),
):
    try:
        _codecs._normalize_encoding(*args, **kwargs)
    except TypeError:
        pass
    else:
        assert False, "invalid normalization arguments were accepted"


# Registry removal and competing lookup results may run Python destructors.
def test_registry_reentrant_cleanup():
    released = []

    class ErrorHandler:
        def __call__(self, error):
            raise AssertionError("handler should not be called")

        def __del__(self):
            codecs.lookup_error("strict")
            released.append("handler")

    codecs.register_error("test_registry_cleanup", ErrorHandler())
    assert _codecs._unregister_error("test_registry_cleanup")
    assert released == ["handler"]
    released.clear()

    class Codec(tuple):
        def __new__(cls, label):
            result = super().__new__(cls, (None, None, None, None))
            result.label = label
            return result

        def __del__(self):
            codecs.lookup_error("strict")
            released.append(self.label)

    def search(name):
        if name == "test_registry_cleanup":
            return Codec("cached")

    codecs.register(search)
    codecs.lookup("test_registry_cleanup")
    codecs.unregister(search)
    assert released == ["cached"]
    released.clear()

    entered = False

    def reentrant_search(name):
        nonlocal entered
        if name == "test_registry_reentry":
            if not entered:
                entered = True
                codecs.lookup(name)
                return Codec("outer")
            return Codec("inner")

    codecs.register(reentrant_search)
    try:
        codecs.lookup("test_registry_reentry")
        assert len(released) == 1
    finally:
        codecs.unregister(reentrant_search)
    assert sorted(released) == ["inner", "outer"]


test_registry_reentrant_cleanup()


def test_charmap_invalid_callback_object_diagnostic():
    def handler(exc):
        exc.object = None
        return ("", 1)

    name = "test_charmap_invalid_callback_object"
    codecs.register_error(name, handler)
    try:
        try:
            codecs.charmap_decode(b"!", name, {})
        except TypeError as exc:
            assert str(exc) == "UnicodeError 'object' attribute must be a bytes"
        else:
            raise AssertionError("invalid callback input was accepted")
    finally:
        _codecs._unregister_error(name)


test_charmap_invalid_callback_object_diagnostic()


def test_charmap_handler_repairs_retained_exception():
    state = {}

    class Mapping:
        def __getitem__(self, key):
            if key == ord("a"):
                state["exception"].object = None
                return "A"
            return None

    def handler(exc):
        if "exception" not in state:
            state["exception"] = exc
            return ("X", 1)
        exc.object = b"!a?"
        return ("Y", 3)

    name = "test_charmap_repair_retained_exception"
    codecs.register_error(name, handler)
    try:
        assert codecs.charmap_decode(b"!a?", name, Mapping()) == ("XAY", 3)
    finally:
        _codecs._unregister_error(name)


test_charmap_handler_repairs_retained_exception()


def test_encode_handler_restart_validation():
    # Exercise the shared encoder path as well as the Windows code-page caller.
    encoders = [lambda handler: _codecs.utf_8_encode("\ud800", handler)]
    if hasattr(_codecs, "code_page_encode"):
        encoders.append(
            lambda handler: _codecs.code_page_encode(65001, "\ud800", handler)
        )
        encoders.append(lambda handler: _codecs.mbcs_encode("\ud800", handler))
        encoders.append(lambda handler: _codecs.oem_encode("\ud800", handler))
    name = "test_encode_restart_validation"
    try:
        for encode in encoders:
            for position, exception, message in (
                (-2, IndexError, "position -1 from error handler out of bounds"),
                (2, IndexError, "position 2 from error handler out of bounds"),
                (2**100, OverflowError, "Python int too large to convert to C ssize_t"),
            ):
                codecs.register_error(name, lambda exc: (b"?", position))
                try:
                    encode(name)
                except exception as exc:
                    assert str(exc) == message, str(exc)
                else:
                    assert False, position

            class Position:
                def __index__(self):
                    raise RuntimeError("position conversion first")

            codecs.register_error(name, lambda exc: (None, Position()))
            try:
                encode(name)
            except RuntimeError as exc:
                assert str(exc) == "position conversion first"
            else:
                assert False
    finally:
        _codecs._unregister_error(name)


test_encode_handler_restart_validation()


def test_code_page_handler_context():
    if not hasattr(_codecs, "code_page_decode"):
        return
    name = "test_code_page_context"
    seen = []

    def handler(exc):
        seen.append(exc)
        exc.object = b"\xffA\xffZ"
        return ("?", exc.end)

    codecs.register_error(name, handler)
    try:
        assert _codecs.code_page_decode(65001, b"\xff", name, True) == ("?A?Z", 1)
        assert len(seen) == 2 and seen[0] is seen[1]
        for operation in (
            lambda: _codecs.code_page_encode(65001, "a\ud800", "strict"),
            lambda: _codecs.code_page_decode(65001, b"a\xff", "strict", True),
        ):
            try:
                operation()
            except UnicodeError as exc:
                assert (exc.start, exc.end) == (0, 0)
            else:
                assert False
    finally:
        _codecs._unregister_error(name)


test_code_page_handler_context()


def test_wide_encoder_surrogate_error_spans():
    import io

    text = "é\ud800\ud801Z"
    spans = []
    replacement = "?"
    resume = None

    def handle_error(error):
        assert error.object == text
        assert error.reason == "surrogates not allowed"
        spans.append((error.start, error.end))
        return replacement, error.end if resume is None else resume

    codecs.register_error("rustpython_test_wide_surrogate_spans", handle_error)
    errors = "rustpython_test_wide_surrogate_spans"

    def encode(encoding, stream):
        if not stream:
            return text.encode(encoding, errors)
        raw = io.BytesIO()
        wrapper = io.TextIOWrapper(raw, encoding=encoding, errors=errors)
        assert wrapper.write(text) == len(text)
        wrapper.detach()
        return raw.getvalue()

    for encoding in (
        "utf-16",
        "utf-16-le",
        "utf-16-be",
        "utf-32",
        "utf-32-le",
        "utf-32-be",
    ):
        for stream in (False, True):
            replacement, resume = "?", None
            spans.clear()
            assert encode(encoding, stream) == "é??Z".encode(encoding)
            assert spans == [(1, 2), (2, 3)]

            resume = -1
            spans.clear()
            assert encode(encoding, stream) == "é?Z".encode(encoding)
            assert spans == [(1, 2)]

            replacement, resume = b"!", None
            spans.clear()
            try:
                encode(encoding, stream)
            except UnicodeEncodeError as error:
                assert (error.start, error.end) == (1, 2)
            else:
                raise AssertionError("accepted unaligned replacement bytes")
            assert spans == [(1, 2)]

        try:
            text.encode(encoding)
        except UnicodeEncodeError as error:
            assert (error.start, error.end) == (1, 2)
        else:
            raise AssertionError("accepted a surrogate with strict errors")

    # Unlike the wide encoders, UTF-8 reports adjacent surrogates together.
    replacement, resume = "?", None
    spans.clear()
    assert encode("utf-8", False) == "é?Z".encode()
    assert spans == [(1, 3)]


test_wide_encoder_surrogate_error_spans()
