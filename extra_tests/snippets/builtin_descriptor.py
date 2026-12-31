from collections import deque

from testutils import assert_raises


class Slotted:
    __slots__ = ("value",)


def assert_rejected(descriptor, operation, message):
    with assert_raises(TypeError) as cm:
        operation(descriptor)
    assert str(cm.exception) == message, str(cm.exception)


# A descriptor only binds to an instance of the type that defines it.
for descriptor, name, owner in [
    (str.__dict__["__add__"], "__add__", "str"),
    (int.__dict__["real"], "real", "int"),
    (type.__dict__["__mro__"], "__mro__", "type"),
    (deque.__dict__["maxlen"], "maxlen", "collections.deque"),
    (Slotted.__dict__["value"], "value", "Slotted"),
]:
    message = (
        f"descriptor '{name}' for '{owner}' objects doesn't apply to a 'float' object"
    )
    assert_rejected(descriptor, lambda d: d.__get__(1.5), message)
    assert_rejected(descriptor, lambda d: d.__get__(1.5, float), message)
    if hasattr(descriptor, "__set__"):
        assert_rejected(descriptor, lambda d: d.__set__(1.5, None), message)
        assert_rejected(descriptor, lambda d: d.__delete__(1.5), message)

assert_rejected(
    deque.__dict__["__len__"],
    lambda d: d(1.5),
    "descriptor '__len__' requires a 'collections.deque' object but received a 'float'",
)

# Subclass instances are accepted.
assert str.__dict__["__add__"].__get__(type("S", (str,), {})("a"))("b") == "ab"
assert int.__dict__["real"].__get__(True) == 1

# Without an instance, the descriptor returns itself.
for descriptor in (str.__dict__["__add__"], int.__dict__["real"]):
    assert descriptor.__get__(None, int) is descriptor

# The error names the type that defines the attribute, not the type of the object.
with assert_raises(AttributeError) as cm:
    int.__dict__["real"].__set__(True, 1)
assert str(cm.exception) == "attribute 'real' of 'int' objects is not writable"


def test_sequence_wrapper_index_conversion():
    import sys
    from array import array

    class Index:
        def __init__(self, value):
            self.value = value

        def __index__(self):
            return self.value

    class IntSubclass(int):
        pass

    error = RuntimeError("index failed")

    class BadIndex:
        def __index__(self):
            raise error

    huge = sys.maxsize + 1
    values = (huge, -huge - 1, IntSubclass(huge), Index(huge), Index(-huge - 1))
    for factory in (
        lambda: "a",
        lambda: b"a",
        lambda: ("a",),
        lambda: ["a"],
        lambda: bytearray(b"a"),
        lambda: array("i", [1]),
        lambda: deque([1]),
    ):
        for method in ("__mul__", "__rmul__", "__imul__"):
            if not hasattr(factory(), method):
                continue
            for value in values:
                obj = factory()
                with assert_raises(OverflowError) as caught:
                    getattr(obj, method)(value)
                assert str(caught.exception) == (
                    f"cannot fit '{type(value).__name__}' into an index-sized integer"
                )
                assert obj == factory()
            obj = factory()
            with assert_raises(RuntimeError) as caught:
                getattr(obj, method)(BadIndex())
            assert caught.exception is error
            obj = factory()
            assert getattr(obj, method)(Index(2)) == factory() * 2

    # deque exposes the sequence item/assignment wrapper rather than
    # a mapping slot. Its direct methods use the same size conversion.
    for method, extra in (
        ("__getitem__", ()),
        ("__setitem__", (2,)),
        ("__delitem__", ()),
    ):
        for value in values:
            obj = deque([1])
            with assert_raises(OverflowError) as caught:
                getattr(obj, method)(value, *extra)
            assert str(caught.exception) == (
                f"cannot fit '{type(value).__name__}' into an index-sized integer"
            )
            assert obj == deque([1])
        obj = deque([1])
        with assert_raises(RuntimeError) as caught:
            getattr(obj, method)(BadIndex(), *extra)
        assert caught.exception is error
        assert obj == deque([1])
    obj = deque([1, 2])
    assert obj.__getitem__(Index(-1)) == 2
    obj.__setitem__(Index(-1), 3)
    obj.__delitem__(Index(-2))
    assert obj == deque([3])


test_sequence_wrapper_index_conversion()
