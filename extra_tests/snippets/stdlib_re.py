import re

haystack = "Hello world"
needle = "ello"

mo = re.search(needle, haystack)
print(mo)

# Does not work on python 3.6:
assert isinstance(mo, re.Match)
assert mo.start() == 1
assert mo.end() == 5

assert re.escape("python.exe") == "python\\.exe"

p = re.compile("ab")
s = p.sub("x", "abcabca")
# print(s)
assert s == "xcxca"

idpattern = r"([_a-z][_a-z0-9]*)"

mo = re.search(idpattern, "7382 _boe0+2")
assert mo.group(0) == "_boe0"

# tes op range
assert re.compile("[a-z]").match("a").span() == (0, 1)
assert re.compile("[a-z]").fullmatch("z").span() == (0, 1)

# test op charset
assert re.compile("[_a-z0-9]*").match("_09az").group() == "_09az"

# test op bigcharset
assert re.compile("[你好a-z]*").match("a好z你?").group() == "a好z你"
assert re.compile("[你好a-z]+").search("1232321 a好z你 !!?").group() == "a好z你"

# test op repeat one
assert re.compile("a*").match("aaa").span() == (0, 3)
assert re.compile("abcd*").match("abcdddd").group() == "abcdddd"
assert re.compile("abcd*").match("abc").group() == "abc"
assert re.compile("abcd*e").match("abce").group() == "abce"
assert re.compile("abcd*e+").match("abcddeee").group() == "abcddeee"
assert re.compile("abcd+").match("abcddd").group() == "abcddd"

# test op mark
assert re.compile("(a)b").match("ab").group(0, 1) == ("ab", "a")
assert re.compile("a(b)(cd)").match("abcd").group(0, 1, 2) == ("abcd", "b", "cd")

# test op repeat
assert re.compile("(ab)+").match("abab")
assert re.compile("(a)(b)(cd)*").match("abcdcdcd").group(0, 1, 2, 3) == (
    "abcdcdcd",
    "a",
    "b",
    "cd",
)
assert re.compile("ab()+cd").match("abcd").group() == "abcd"
assert re.compile("(a)+").match("aaa").groups() == ("a",)
assert re.compile("(a+)").match("aaa").groups() == ("aaa",)

# test Match object method
assert re.compile("(a)(bc)").match("abc")[1] == "a"
assert re.compile("a(b)(?P<a>c)d").match("abcd").groupdict() == {"a": "c"}

# test op branch
assert re.compile(r"((?=\d|\.\d)(?P<int>\d*)|a)").match("123.2132").group() == "123"

assert re.sub(r"^\s*", "X", "test") == "Xtest"

assert re.match(r"\babc\b", "abc").group() == "abc"

urlpattern = re.compile("//([^/#?]*)(.*)", re.DOTALL)
url = "//www.example.org:80/foo/bar/baz.html"
assert urlpattern.match(url).group(1) == "www.example.org:80"

assert re.compile("(?:\w+(?:\s|/(?!>))*)*").match("a /bb />ccc").group() == "a /bb "
assert re.compile("(?:(1)?)*").match("111").group() == "111"

# Test of fix re.fullmatch POSSESSIVE_REPEAT, issue #7183
assert re.fullmatch(r"([0-9]++(?:\.[0-9]+)*+)", "1.25.38")
assert re.fullmatch(r"([0-9]++(?:\.[0-9]+)*+)", "1.25.38").group(0) == "1.25.38"

# Combining characters; issue #7518
assert not re.match(r"\w", "\u0345"), r"\w should not match U+0345 (category Mn)"


def test_findall_group_that_did_not_participate():
    # findall returns the matched text, not a match object, so a group that
    # took no part in the match stands in as an empty value of the type the
    # pattern works on. One group used to come back as None, and a bytes
    # pattern used to mix str into its results.
    assert re.findall(r"(a)?b", "b ab") == ["", "a"]
    assert re.findall(r"(x)?", "a") == ["", ""]
    assert re.findall(r"(a|b)?c", "c ac bc") == ["", "a", "b"]
    assert re.findall(r"(?P<g>a)?b", "b ab") == ["", "a"]
    assert re.compile(r"(a)?b").findall("b ab") == ["", "a"]

    assert re.findall(rb"(a)?b", b"b ab") == [b"", b"a"]
    assert re.findall(rb"(x)?", b"a") == [b"", b""]

    # Two or more groups give a tuple per match, with the same stand-in.
    assert re.findall(r"(a)|(b)", "ab") == [("a", ""), ("", "b")]
    assert re.findall(rb"(a)|(b)", b"ab") == [(b"a", b""), (b"", b"b")]
    assert re.findall(rb"(a)(b)?", b"a ab") == [(b"a", b""), (b"a", b"b")]

    # The type is the pattern's, never the other one.
    assert [type(x) for x in re.findall(r"(a)?b", "b ab")] == [str, str]
    assert [type(x) for x in re.findall(rb"(a)?b", b"b ab")] == [bytes, bytes]
    assert [type(y) for x in re.findall(rb"(a)|(b)", b"ab") for y in x] == [
        bytes,
        bytes,
        bytes,
        bytes,
    ]

    # A group that does participate, and no group at all, are unchanged.
    assert re.findall(r"(a)", "aa") == ["a", "a"]
    assert re.findall(r"a", "aa") == ["a", "a"]
    assert re.findall(rb"a", b"aa") == [b"a", b"a"]

    # A match object still reports None, which is where the difference lies.
    assert re.match(r"(a)?b", "b").groups() == (None,)
    assert re.match(r"(a)?b", "b").group(1) is None
    assert [m.groups() for m in re.finditer(r"(a)?b", "b ab")] == [(None,), ("a",)]
    assert re.split(r"(a)|(b)", "xaybz") == ["x", "a", None, "y", None, "b", "z"]


test_findall_group_that_did_not_participate()


def test_backtracking_restores_repeat_state():
    # A {m,n} repeat that stopped at its maximum kept the extra count when the
    # rest of the pattern failed and the matcher went back into the repeat.
    assert re.match(r"(?:a*|b){2}x", "bbx").span() == (0, 3)
    assert re.fullmatch(r"(?:b*|a){2}", "aa").span() == (0, 2)
    assert re.fullmatch(r"(?:b*|a){1,2}", "aa").span() == (0, 2)

    # A lazy repeat nested in another one.
    assert re.fullmatch(r"(?:x(?:ab)*?){2,3}?", "xabxab").span() == (0, 6)

    # A group set before a lookaround must be unset again when the matcher
    # backtracks past it.
    assert re.match(r"(a)?(?<!a)", "a").groups() == (None,)
    assert re.match(r"(?:(a)(?!x)z|a)", "ax").groups() == (None,)
    assert re.match(r"(?:(a)(?=xy|x)z|a)", "axy").groups() == (None,)
    assert re.match(r"(?:(a)(?=x*y)z|a)", "axy").groups() == (None,)
    assert re.match(r"(?:(a)(?=x*?y)z|a)", "axy").groups() == (None,)
    assert re.match(r"(?:(a)(?=(?:xy)*?x)z|a)", "axy").groups() == (None,)

    # The empty-match guard of a lazy repeat. Without it this one keeps
    # backtracking until it runs out of memory.
    assert re.match(r"(?:a*)+?b", "a") is None
    assert re.match(r"(?:a*)+?b", "aab").span() == (0, 3)


test_backtracking_restores_repeat_state()


def test_subject_type_errors():
    # The subject has to match the type of the pattern. Mixing the two kinds
    # and passing something that is neither are reported differently.
    class NoBuffer:
        pass

    class FailingBuffer:
        def __buffer__(self, flags):
            raise ValueError("no buffer")

    str_on_bytes = "cannot use a string pattern on a bytes-like object"
    bytes_on_str = "cannot use a bytes pattern on a string-like object"
    neither = "expected string or bytes-like object, got '{}'"
    # A memoryview with a step cannot be exported as a simple buffer.
    stepped = memoryview(b"abcd")[::2]

    cases = [
        ("a", b"a", str_on_bytes),
        ("a", bytearray(b"a"), str_on_bytes),
        ("a", memoryview(b"a"), str_on_bytes),
        (b"a", "a", bytes_on_str),
        (b"a", "\xe9", bytes_on_str),
    ]
    for pattern in ("a", b"a"):
        cases += [
            (pattern, None, neither.format("NoneType")),
            (pattern, 5, neither.format("int")),
            (pattern, NoBuffer(), neither.format("NoBuffer")),
            (pattern, FailingBuffer(), neither.format("FailingBuffer")),
            (pattern, stepped, neither.format("memoryview")),
            # Long type names are cut off after 200 bytes.
            (pattern, type("A" * 200, (), {})(), neither.format("A" * 200)),
            (pattern, type("A" * 201, (), {})(), neither.format("A" * 200)),
            (pattern, type("\u20ac" * 67, (), {})(), neither.format("\u20ac" * 66)),
        ]

    for pattern, subject, message in cases:
        compiled = re.compile(pattern)
        for call in (
            compiled.match,
            compiled.fullmatch,
            compiled.search,
            compiled.findall,
            compiled.finditer,
            compiled.scanner,
            compiled.split,
            lambda subject: compiled.sub(pattern, subject),
            lambda subject: compiled.subn(pattern, subject),
        ):
            try:
                call(subject)
            except TypeError as e:
                assert str(e) == message, (pattern, subject, str(e))
            else:
                assert False, (pattern, subject, "TypeError not raised")


test_subject_type_errors()
