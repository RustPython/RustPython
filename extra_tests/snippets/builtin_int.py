from testutils import assert_raises

# int to int comparisons

assert 1 == 1
assert not 1 != 1

assert (1).__eq__(1)
assert not (1).__ne__(1)

# int to float comparisons

assert 1 == 1.0
assert not 1 != 1.0
assert not 1 > 1.0
assert not 1 < 1.0
assert 1 >= 1.0
assert 1 <= 1.0

# check for argument handling

assert int("101", base=2) == 5

# magic methods should only be implemented for other ints

assert (1).__eq__(1) is True
assert (1).__ne__(1) is False
assert (1).__gt__(1) is False
assert (1).__ge__(1) is True
assert (1).__lt__(1) is False
assert (1).__le__(1) is True
assert (1).__add__(1) == 2
assert (1).__radd__(1) == 2
assert (2).__sub__(1) == 1
assert (2).__rsub__(1) == -1
assert (2).__mul__(1) == 2
assert (2).__rmul__(1) == 2
assert (2).__truediv__(1) == 2.0
with assert_raises(ZeroDivisionError):
    (2).__truediv__(0)
assert (2).__rtruediv__(1) == 0.5
assert (-2).__floordiv__(3) == -1
with assert_raises(ZeroDivisionError):
    (2).__floordiv__(0)
assert (-3).__rfloordiv__(2) == -1
assert (-2).__divmod__(3) == (-1, 1)
with assert_raises(ZeroDivisionError):
    (2).__divmod__(0)
assert (-3).__rdivmod__(2) == (-1, -1)
assert (2).__pow__(3) == 8
assert (10).__pow__(-1) == 0.1
with assert_raises(ZeroDivisionError):
    (0).__pow__(-1)
assert (2).__rpow__(3) == 9
assert (10).__mod__(5) == 0
assert (10).__mod__(6) == 4
with assert_raises(ZeroDivisionError):
    (10).__mod__(0)
assert (5).__rmod__(10) == 0
assert (6).__rmod__(10) == 4
with assert_raises(ZeroDivisionError):
    (0).__rmod__(10)

# as_integer_ratio
# TODO uncomment the following tests once #1705 lands (or when the CPython version in test pipeline is upgraded to 3.8)
# assert (42).as_integer_ratio() == (42, 1)
# assert (-17).as_integer_ratio() == (-17, 1)
# assert (0).as_integer_ratio() == (0, 1)

# real/imag attributes
assert (1).real == 1
assert (1).imag == 0
# numerator/denominator attributes
assert (1).numerator == 1
assert (1).denominator == 1
assert (10).numerator == 10
assert (10).denominator == 1
assert (-10).numerator == -10
assert (-10).denominator == 1

assert_raises(OverflowError, lambda: 1 << 10**100000)

assert (1).__eq__(1.0) == NotImplemented
assert (1).__ne__(1.0) == NotImplemented
assert (1).__gt__(1.0) == NotImplemented
assert (1).__ge__(1.0) == NotImplemented
assert (1).__lt__(1.0) == NotImplemented
assert (1).__le__(1.0) == NotImplemented
assert (1).__add__(1.0) == NotImplemented
assert (2).__sub__(1.0) == NotImplemented
assert (1).__radd__(1.0) == NotImplemented
assert (2).__rsub__(1.0) == NotImplemented
assert (2).__mul__(1.0) == NotImplemented
assert (2).__rmul__(1.0) == NotImplemented
assert (2).__truediv__(1.0) == NotImplemented
assert (2).__rtruediv__(1.0) == NotImplemented
assert (2).__pow__(3.0) == NotImplemented
assert (2).__rpow__(3.0) == NotImplemented
assert (2).__mod__(3.0) == NotImplemented
assert (2).__rmod__(3.0) == NotImplemented

assert 10 // 4 == 2
assert -10 // 4 == -3
assert 10 // -4 == -3
assert -10 // -4 == 2

assert int() == 0
assert int(1) == 1
assert int("101", 2) == 5
assert int("101", base=2) == 5

# implied base
assert int("1", base=0) == 1
assert int("123", base=0) == 123
assert int("0b101", base=0) == 5
assert int("0B101", base=0) == 5
assert int("0o100", base=0) == 64
assert int("0O100", base=0) == 64
assert int("0xFF", base=0) == 255
assert int("0XFF", base=0) == 255
with assert_raises(ValueError):
    int("0xFF", base=10)
with assert_raises(ValueError):
    int("0oFF", base=10)
with assert_raises(ValueError):
    int("0bFF", base=10)
with assert_raises(ValueError):
    int("0bFF", base=10)
with assert_raises(ValueError):
    int(b"F\xc3\xb8\xc3\xb6\xbbB\xc3\xa5r")
with assert_raises(ValueError):
    int(b"F\xc3\xb8\xc3\xb6\xbbB\xc3\xa5r")

# string looks like radix
assert int("0b1", base=12) == 133
assert int("0o1", base=25) == 601
assert int("0x1", base=34) == 1123

# underscore
assert int("0xFF_FF_FF", base=16) == 16_777_215
with assert_raises(ValueError):
    int("_123_")
with assert_raises(ValueError):
    int("123_")
with assert_raises(ValueError):
    int("_123")
with assert_raises(ValueError):
    int("1__23")

assert int("0x_10", base=0) == 16

# signed
assert int("-123") == -123
assert int("+0b101", base=2) == +5

# trailing spaces
assert int(" 1") == 1
assert int("1 ") == 1
assert int(" 1 ") == 1
assert int("10", base=0) == 10

# type byte, signed, implied base
assert int(b"     -0XFF ", base=0) == -255

assert int.from_bytes(b"\x00\x10", "big") == 16
assert int.from_bytes(b"\x00\x10", "little") == 4096
assert int.from_bytes(b"\x00\x10", byteorder="big") == 16
assert int.from_bytes(b"\x00\x10", byteorder="little") == 4096
assert int.from_bytes(bytes=b"\x00\x10", byteorder="big") == 16
assert int.from_bytes(bytes=b"\x00\x10", byteorder="little") == 4096

assert int.from_bytes(b"\xfc\x00", "big", signed=True) == -1024
assert int.from_bytes(b"\xfc\x00", "big", signed=False) == 64512
assert int.from_bytes(b"\xfc\x00", byteorder="big", signed=True) == -1024
assert int.from_bytes(b"\xfc\x00", byteorder="big", signed=False) == 64512
assert int.from_bytes(bytes=b"\xfc\x00", byteorder="big", signed=True) == -1024
assert int.from_bytes(bytes=b"\xfc\x00", byteorder="big", signed=False) == 64512

assert int.from_bytes([255, 0, 0], "big") == 16711680
assert int.from_bytes([255, 0, 0], "little") == 255
assert int.from_bytes([255, 0, 0], "big", signed=False) == 16711680
assert int.from_bytes([255, 0, 0], "big", signed=True) == -65536

with assert_raises(ValueError):
    int.from_bytes(b"\x00\x10", "something")

with assert_raises(ValueError):
    int.from_bytes([256, 0, 0], "big")

with assert_raises(TypeError):
    int.from_bytes(["something", 0, 0], "big")

assert (1024).to_bytes(4, "big") == b"\x00\x00\x04\x00"
assert (1024).to_bytes(2, "little") == b"\x00\x04"
assert (1024).to_bytes(4, byteorder="big") == b"\x00\x00\x04\x00"
assert (1024).to_bytes(2, byteorder="little") == b"\x00\x04"
assert (1024).to_bytes(length=4, byteorder="big") == b"\x00\x00\x04\x00"
assert (1024).to_bytes(length=2, byteorder="little") == b"\x00\x04"

assert (-1024).to_bytes(4, "big", signed=True) == b"\xff\xff\xfc\x00"
assert (-1024).to_bytes(4, "little", signed=True) == b"\x00\xfc\xff\xff"

assert (2147483647).to_bytes(
    8, "big", signed=False
) == b"\x00\x00\x00\x00\x7f\xff\xff\xff"
assert (-2147483648).to_bytes(
    8, "little", signed=True
) == b"\x00\x00\x00\x80\xff\xff\xff\xff"
assert (2147483647).to_bytes(
    8, byteorder="big", signed=False
) == b"\x00\x00\x00\x00\x7f\xff\xff\xff"
assert (-2147483648).to_bytes(
    8, byteorder="little", signed=True
) == b"\x00\x00\x00\x80\xff\xff\xff\xff"
assert (2147483647).to_bytes(
    length=8, byteorder="big", signed=False
) == b"\x00\x00\x00\x00\x7f\xff\xff\xff"
assert (-2147483648).to_bytes(
    length=8, byteorder="little", signed=True
) == b"\x00\x00\x00\x80\xff\xff\xff\xff"

with assert_raises(ValueError):
    (1024).to_bytes(4, "something")

with assert_raises(OverflowError):
    (-1024).to_bytes(4, "big")

with assert_raises(OverflowError):
    (1024).to_bytes(10000000000000000000000, "big")

with assert_raises(OverflowError):
    (1024).to_bytes(1, "big")

with assert_raises(ValueError):
    # check base first
    int(" 1 ", base=1)

with assert_raises(ValueError):
    int(" 1 ", base=37)

with assert_raises(ValueError):
    int(" 1 ", base=-1)

with assert_raises(ValueError):
    int(" 1 ", base=1000000000000000)

with assert_raises(ValueError):
    int(" 1 ", base=-1000000000000000)

with assert_raises(TypeError):
    int(base=2)

with assert_raises(TypeError):
    int(1, base=2)

with assert_raises(TypeError):
    # check that first parameter is truly positional only
    int(val_options=1)


class A(object):
    def __int__(self):
        return 10


assert int(A()) == 10


class B(object):
    pass


b = B()
b.__int__ = lambda: 20

with assert_raises(TypeError):
    assert int(b) == 20


class C(object):
    def __int__(self):
        return "str"


with assert_raises(TypeError):
    int(C())


class I(int):
    def __int__(self):
        return 3


assert int(I(1)) == 3


class F(float):
    def __int__(self):
        return 3


assert int(F(1.2)) == 3


class BadInt(int):
    def __int__(self):
        return 42.0


with assert_raises(TypeError):
    int(BadInt())

assert isinstance((0).__round__(), int)
assert isinstance((1).__round__(), int)
assert (0).__round__() == 0
assert (1).__round__() == 1
assert isinstance((0).__round__(0), int)
assert isinstance((1).__round__(0), int)
assert (0).__round__(0) == 0
assert (1).__round__(0) == 1
# Python 3.14+: __round__(None) is now allowed, same as __round__()
assert (0).__round__(None) == 0
assert (1).__round__(None) == 1
assert_raises(TypeError, lambda: (0).__round__(0.0))
assert_raises(TypeError, lambda: (1).__round__(0.0))

assert 00 == 0
assert 0_0 == 0

# Invalid syntax:
src = """
b = 02
"""

with assert_raises(SyntaxError):
    exec(src)

# Small int cache in [-5..256]
assert 1 is 1  # noqa
x = 6
assert 5 is (x - 1)  # noqa


# test issue3687
import math

big_int = 1000000
small_int = 3
assert big_int.real is big_int
assert big_int.numerator is big_int
assert math.trunc(big_int) is big_int
assert math.floor(big_int) is big_int
assert math.ceil(big_int) is big_int
assert small_int.real is small_int
assert small_int.numerator is small_int
assert math.trunc(small_int) is small_int
assert math.floor(small_int) is small_int
assert math.ceil(small_int) is small_int


# test subclassing int
class SubInt(int):
    pass


subint = int.__new__(SubInt, 11)
assert subint.real is not subint
assert type(subint.real) is int


# sys.set_int_max_str_digits enforced on int → str conversions (PEP 644).
# Decimal paths (str, repr, f-string, %d, format(d/n/empty)) raise ValueError;
# binary bases ('x', 'o', 'b') are exempt.
import sys

_orig_limit = sys.get_int_max_str_digits()
try:
    sys.set_int_max_str_digits(4000)
    huge = 10**4001  # 4002 decimal digits, well over the limit

    for fn in [
        lambda: str(huge),
        lambda: repr(huge),
        lambda: f"{huge}",
        lambda: "%d" % huge,
        lambda: b"%d" % huge,
        lambda: format(huge, ""),
        lambda: format(huge, "d"),
        lambda: format(huge, ",d"),
    ]:
        with assert_raises(ValueError):
            fn()

    # Binary bases must NOT raise.
    assert format(huge, "x")
    assert format(huge, "o")
    assert format(huge, "b")

    # The bit-length estimate can overstate the decimal length by one. Even
    # values whose leading digit is 9 must round-trip at the configured limit.
    for max_digits in (640, 4300, 5000):
        sys.set_int_max_str_digits(max_digits)
        digits = "9" * max_digits
        boundary = int(digits)
        assert str(boundary) == digits
        assert repr(boundary) == digits
        assert format(boundary, "d") == digits
        assert format(-boundary, "d") == "-" + digits
        assert "%d" % boundary == digits
        assert b"%d" % boundary == digits.encode()
        assert format(boundary, ",d").replace(",", "") == digits
        assert f"{boundary}" == digits
        if max_digits == 4300:
            assert len(str(2**14284)) == 4300

        for too_many in (10**max_digits, -(10**max_digits)):
            for formatter in (str, repr, lambda n: format(n, "d"), lambda n: "%d" % n):
                with assert_raises(ValueError):
                    formatter(too_many)

    # Limit disabled: no check.
    sys.set_int_max_str_digits(0)
    assert str(huge)
finally:
    sys.set_int_max_str_digits(_orig_limit)

# to_bytes is handed the length to allocate, so one that cannot be satisfied
# must raise. A length outside Py_ssize_t overflows before allocation.
# Zero and non-zero take different paths to the same buffer.
for value in (0, 1, -1):
    with assert_raises(MemoryError if sys.maxsize >= 2**60 else OverflowError):
        value.to_bytes(2**60, "big", signed=True)

# A shift beyond the platform's digit-count range overflows before allocation.
assert_raises(
    MemoryError
    if sys.maxsize * sys.int_info.bits_per_digit >= 2**62
    else OverflowError,
    lambda: 2**62 << 2**62,
)
assert_raises(
    MemoryError
    if sys.maxsize * sys.int_info.bits_per_digit >= 9223372036854775770
    else OverflowError,
    lambda: 1 << 9223372036854775770,
)
assert_raises(OverflowError, lambda: 1 << 9223372036854775771)
assert_raises(OverflowError, lambda: 1 << 2**64)
assert_raises(OverflowError, lambda: -5 << 10**30)
assert 0 << 2**64 == 0
assert pow(1, 2**63) == 1 and pow(-1, 2**63 + 1) == -1 and pow(0, 2**63) == 0

# Check the allocation boundary itself, including a carry digit for a partial
# shift and the digits already occupied by the left operand. CPython's 32-bit
# PyLong header has three pointer-sized fields before its u32 digit array.
_digit_bits = sys.int_info.bits_per_digit
_max_digits = (
    (sys.maxsize - 12) // sys.int_info.sizeof_digit
    if sys.maxsize < 2**32
    else (2**63 - 2) // _digit_bits
)
for _base in (1, -1, 2**30, -(2**30), 2**62, -(2**62)):
    _base_digits = (_base.bit_length() + _digit_bits - 1) // _digit_bits
    _last_shift = (_max_digits - _base_digits) * _digit_bits
    # On 32-bit CPython this could actually allocate approximately 2 GiB.
    if sys.maxsize > 2**32:
        with assert_raises(MemoryError):
            _base << _last_shift
    for _shift in (_last_shift + 1, _last_shift + _digit_bits, 2**63, 2**128):
        with assert_raises(OverflowError) as _error:
            _base << _shift
        assert str(_error.exception) == "too many digits in integer"

# Check the negative-count message even when zero or overflow could otherwise
# short-circuit the shift.
for _shift in (_max_digits * _digit_bits, 2**128):
    for _base in (0, 1, -1):
        with assert_raises(ValueError) as _error:
            _base << -_shift
        assert str(_error.exception) == "negative shift count"

# Native attributes keep their definition order in the class namespace.
assert [
    name
    for name, value in vars(int).items()
    if type(value).__name__ == "getset_descriptor"
] == ["real", "imag", "numerator", "denominator"]
