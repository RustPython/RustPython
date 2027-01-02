from collections.abc import Hashable
from types import MethodWrapperType, WrapperDescriptorType

from testutils import assert_raises

# These native __str__ implementations use #[pymethod]. They must install
# tp_str and expose its slot wrapper, not an ordinary method descriptor.
for cls, expected in [(bytes, "b'abc'"), (bytearray, "bytearray(b'abc')")]:
    descriptor = cls.__dict__["__str__"]
    assert type(descriptor) is WrapperDescriptorType
    assert descriptor.__objclass__ is cls
    assert descriptor.__name__ == "__str__"
    value = cls(b"abc")
    assert type(value.__str__) is MethodWrapperType
    assert str(value) == descriptor(value) == value.__str__() == expected
    with assert_raises(TypeError):
        descriptor(object())

    class Subclass(cls):
        def __repr__(self):
            return "overridden repr"

    value = Subclass(b"abc")
    expected = "b'abc'" if cls is bytes else "Subclass(b'abc')"
    # Inherit the native str slot, rather than object.__str__ calling repr.
    assert str(value) == expected
    assert descriptor(value) == expected
    # Implicit str dispatch must use the type's slot, ignoring an instance
    # attribute that is visible to an ordinary explicit method call.
    value.__str__ = lambda: "instance shadow"
    assert value.__str__() == "instance shadow"
    assert str(value) == expected

    # Changing the Python class method must update its str slot. Removing it
    # must restore the inherited native slot, not the instance's attribute.
    Subclass.__str__ = lambda self: "class override"
    assert str(value) == "class override"
    assert descriptor(value) == expected
    del Subclass.__str__
    assert str(value) == expected

# The migrated native repr slots keep their wrapper descriptors and results.
for value in (
    True,
    False,
    b"abc",
    bytearray(b"abc"),
    [1],
    (1,),
    {"a": 1},
    range(2),
    chr(0xD800),
):
    cls = type(value)
    descriptor = cls.__dict__["__repr__"]
    assert type(descriptor) is WrapperDescriptorType
    assert descriptor.__objclass__ is cls
    assert descriptor.__text_signature__ == "($self, /)"
    assert repr(value) == descriptor(value) == value.__repr__()
    with assert_raises(TypeError):
        descriptor(object())


class ReprList(list):
    pass


values = ReprList([1])
values.__repr__ = lambda: "instance shadow"
assert values.__repr__() == "instance shadow"
assert repr(values) == "[1]"
ReprList.__repr__ = lambda self: "class override"
assert repr(values) == "class override"
assert list.__repr__(values) == "[1]"
del ReprList.__repr__
assert repr(values) == "[1]"


# The native __repr__ method is installed as tp_repr, not as a method entry.
descriptor = BaseExceptionGroup.__dict__["__repr__"]
assert type(descriptor) is WrapperDescriptorType
assert descriptor.__objclass__ is BaseExceptionGroup
assert descriptor.__doc__ == "Return repr(self)."
assert descriptor.__text_signature__ == "($self, /)"
group = BaseExceptionGroup("problem", [TypeError("detail")])
assert type(group.__repr__) is MethodWrapperType
assert descriptor(group) == group.__repr__() == repr(group)
with assert_raises(TypeError):
    descriptor(object())

# Direct __hash__ uses tp_hash and builds the named wrapper from SLOT_DEFS.
for cls, value in [(bytes, b"abc"), (range, range(2, 6, 2))]:
    descriptor = cls.__dict__["__hash__"]
    assert type(descriptor) is WrapperDescriptorType
    assert descriptor.__objclass__ is cls
    assert descriptor.__name__ == "__hash__"
    assert descriptor.__doc__ == "Return hash(self)."
    assert descriptor.__text_signature__ == "($self, /)"
    assert type(value.__hash__) is MethodWrapperType
    assert hash(value) == descriptor(value) == value.__hash__()
    with assert_raises(TypeError):
        descriptor(object())

# Distinct range arguments may denote the same sequence and must hash alike.
assert hash(range(2, 6, 2)) == hash(range(2, 5, 2))
assert hash(range(3, 3)) == hash(range(1, 1, 2))

descriptor = bytes.__dict__["__hash__"]


class HashSubclass(bytes):
    pass


derived = HashSubclass(b"abc")
native = descriptor(derived)
assert hash(derived) == native

derived.__hash__ = lambda: 123
assert derived.__hash__() == 123
assert hash(derived) == native

HashSubclass.__hash__ = lambda self: 456
assert hash(derived) == 456
assert descriptor(derived) == native

HashSubclass.__hash__ = None
with assert_raises(TypeError):
    hash(derived)
del HashSubclass.__hash__
assert hash(derived) == native


class EqualitySubclass(bytes):
    def __eq__(self, other):
        return super().__eq__(other)


assert EqualitySubclass.__hash__ is None
with assert_raises(TypeError):
    hash(EqualitySubclass(b"abc"))

# Moving native hash slots out of the Rust trait must not change the
# public wrappers, including for numeric and cached container hashes.
for value in (None, 123, 1.25, 1 + 2j, "abc", (1, 2), frozenset({1, 2})):
    cls = type(value)
    descriptor = cls.__dict__["__hash__"]
    assert type(descriptor) is WrapperDescriptorType
    assert descriptor.__objclass__ is cls
    assert hash(value) == descriptor(value) == value.__hash__()
    with assert_raises(TypeError):
        descriptor(object())

assert hash(int | str) == hash(frozenset({int, str}))


# A native slot that hashes contained Python objects must preserve errors.
class UnhashableElement:
    def __hash__(self):
        raise LookupError("element hash")


with assert_raises(LookupError):
    hash((UnhashableElement(),))

# A disabled slot and an enabled slot that rejects a contained value differ.
for value in ([], {}, set()):
    assert type(value).__hash__ is None
    assert not isinstance(value, Hashable)
    with assert_raises(TypeError):
        hash(value)

for value in (slice(1, 5, 2), frozenset({1, 2})):
    descriptor = type(value).__dict__["__hash__"]
    assert type(descriptor) is WrapperDescriptorType
    assert isinstance(value, Hashable)
    assert hash(value) == descriptor(value)

value = slice([], None)
assert isinstance(value, Hashable)
with assert_raises(TypeError):
    hash(value)


class InitiallyUnhashable(frozenset):
    __hash__ = None


value = InitiallyUnhashable({1, 2})
assert InitiallyUnhashable.__dict__["__hash__"] is None
assert not isinstance(value, Hashable)
with assert_raises(TypeError):
    hash(value)
del InitiallyUnhashable.__hash__
assert hash(value) == frozenset.__hash__(value)


class ExplicitHash(frozenset):
    def __eq__(self, other):
        return super().__eq__(other)

    __hash__ = frozenset.__hash__


value = ExplicitHash({1, 2})
assert isinstance(value, Hashable)
assert hash(value) == frozenset.__hash__(value)


# Native initializers use tp_init and its slot wrapper.
assert list.__text_signature__ == "(iterable=(), /)"
init_descriptor = list.__dict__["__init__"]
assert type(init_descriptor) is WrapperDescriptorType
assert init_descriptor.__objclass__ is list
assert init_descriptor.__text_signature__ == "($self, /, *args, **kwargs)"
items = [0]
assert type(items.__init__) is MethodWrapperType
assert init_descriptor(items, [1]) is None
assert items == [1]
with assert_raises(TypeError):
    init_descriptor(object())


class InheritedListInit(list):
    pass


assert InheritedListInit((1, 2)) == [1, 2]
with assert_raises(TypeError):
    InheritedListInit(iterable=(1, 2))

InheritedListInit.__init__ = lambda self, value: list.__init__(self, [value])
assert InheritedListInit(3) == [3]
del InheritedListInit.__init__
assert InheritedListInit((4, 5)) == [4, 5]


# Typed initializer still installs the native wrapper and can reinitialize.
def _static_initial():
    return "initial"


def _static_updated():
    return "updated"


_static_method = staticmethod(_static_initial)
assert staticmethod.__text_signature__ == "(function, /)"
assert staticmethod.__init__.__text_signature__ == "($self, /, *args, **kwargs)"
assert isinstance(staticmethod.__dict__["__init__"], WrapperDescriptorType)
assert isinstance(_static_method.__init__, MethodWrapperType)
assert staticmethod.__dict__["__init__"](_static_method, _static_updated) is None
assert _static_method.__func__ is _static_updated
try:
    _static_method.__init__(function=_static_initial)
except TypeError:
    pass
else:
    raise AssertionError("staticmethod.__init__ accepted a positional-only keyword")
assert _static_method.__func__ is _static_updated


# Finalizers remain native slot wrappers, with the same callable identity and
# ownership semantics when called directly or inherited.
def test_native_finalizer_slots():
    import _io
    import types

    events = []

    def generator():
        try:
            yield 1
        finally:
            events.append("generator")

    gen = generator()
    assert next(gen) == 1
    finalizer = types.GeneratorType.__dict__["__del__"]
    assert type(finalizer) is WrapperDescriptorType
    assert type(gen.__del__) is MethodWrapperType
    assert finalizer.__objclass__ is types.GeneratorType
    assert finalizer(gen) is None
    assert gen.__del__() is None
    assert events == ["generator"]
    with assert_raises(TypeError):
        finalizer(object())

    class Stream(_io.BytesIO):
        def close(self):
            events.append("stream")
            return super().close()

    stream = Stream()
    base_del = _io._IOBase.__dict__["__del__"]
    assert type(base_del) is WrapperDescriptorType
    assert base_del(stream) is None
    assert stream.closed
    base_del(stream)
    assert events == ["generator", "stream"]
    with assert_raises(TypeError):
        base_del(object())


test_native_finalizer_slots()
