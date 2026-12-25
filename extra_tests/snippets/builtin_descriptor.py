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
    (str.__dict__["upper"], "upper", "str"),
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
