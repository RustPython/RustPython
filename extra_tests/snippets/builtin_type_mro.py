class X:
    pass


class Y:
    pass


class A(X, Y):
    pass


assert (A, X, Y, object) == A.__mro__


class B(X, Y):
    pass


assert (B, X, Y, object) == B.__mro__


class C(A, B):
    pass


assert (C, A, B, X, Y, object) == C.__mro__

assert type.__mro__ == (type, object)


# Publication after a custom mro preserves identity and order, including
# a successful base update while the class is being initialized.
def test_custom_mro_subclass_publication():
    class Base:
        pass

    class Other:
        pass

    class Meta(type):
        updated = False

        def mro(cls):
            if cls.__name__ == "Reparented" and not Meta.updated:
                Meta.updated = True
                cls.__bases__ += ()
            return type.mro(cls)

    keep = [Meta(f"Peer{i}", (Base,), {}) for i in range(30)]
    assert Base.__subclasses__() == keep
    reentrant = Meta("Reparented", (object,), {})
    assert reentrant.__bases__ == (object,)
    assert object.__subclasses__().count(reentrant) == 1
    reparented = keep.pop()
    reparented.__bases__ = (Other,)
    assert Other.__subclasses__() == [reparented]
    assert Base.__subclasses__() == keep


test_custom_mro_subclass_publication()
