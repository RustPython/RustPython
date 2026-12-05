from types import MethodWrapperType, WrapperDescriptorType

from testutils import assert_raises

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
