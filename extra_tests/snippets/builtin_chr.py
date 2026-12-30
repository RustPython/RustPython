from testutils import assert_raises

assert "a" == chr(97)
assert "é" == chr(233)
assert "🤡" == chr(129313)

for args in ((), (97, 98)):
    with assert_raises(TypeError) as caught:
        chr(*args)
    assert (
        str(caught.exception) == f"chr() takes exactly one argument ({len(args)} given)"
    )
assert_raises(
    ValueError, chr, 0x110005, _msg="ValueError: chr() arg not in range(0x110000)"
)
