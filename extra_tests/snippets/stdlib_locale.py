import locale
import sys

from testutils import assert_raises

# Windows counts the modifier toward the code-page length before calling the CRT.
if sys.platform == "win32":
    for category, name in (
        (locale.LC_CTYPE, "English.1252@" + "x" * 16),
        (locale.LC_ALL, "LC_CTYPE=English.1252@" + "x" * 16),
    ):
        with assert_raises(locale.Error) as caught:
            locale.setlocale(category, name)
        assert caught.exception.args == ("unsupported locale setting",)


if sys.platform == "wasi":
    import _locale
    import codecs

    before = _locale.setlocale(_locale.LC_ALL)
    try:
        assert _locale.setlocale(_locale.LC_ALL, "C") == "C"
        conv = _locale.localeconv()
        assert conv["decimal_point"] == _locale.nl_langinfo(_locale.RADIXCHAR) == "."
        assert conv["thousands_sep"] == _locale.nl_langinfo(_locale.THOUSEP) == ""
        assert _locale.nl_langinfo(_locale.DAY_1) == "Sunday"
        assert _locale.nl_langinfo.__text_signature__ == "($module, key, /)"
        with assert_raises(TypeError):
            _locale.nl_langinfo(key=_locale.DAY_1)
        assert codecs.lookup(_locale.getencoding()) == codecs.lookup(
            _locale.nl_langinfo(_locale.CODESET)
        )
        assert _locale.strcoll("a", "b") < 0
        assert _locale.strxfrm("café") == "café"
        assert _locale.strxfrm("\ud800") == "\ud800"
        with assert_raises(ValueError) as caught:
            _locale.nl_langinfo(-1)
        assert str(caught.exception) == "unsupported langinfo constant"
    finally:
        _locale.setlocale(_locale.LC_ALL, before)

    # Frozen Wasm executables can include libc signatures in ordinary data.
    # Verify the probe does not mistake those strings for imported libraries.
    import platform
    from pathlib import Path
    from tempfile import TemporaryDirectory

    with TemporaryDirectory() as tempdir:
        module = Path(tempdir) / "example.wasm"
        module.write_bytes(b"\0asm\x01\0\0\0GLIBC_2.9")
        assert platform.libc_ver(module) == ("", "")
        assert platform.libc_ver(module, "unknown", "0", chunksize=1) == (
            "unknown",
            "0",
        )
