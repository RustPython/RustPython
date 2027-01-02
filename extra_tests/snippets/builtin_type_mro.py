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

    class RepeatedBaseMeta(type):
        def mro(cls):
            return [cls, Base, object]

    repeated = RepeatedBaseMeta("Repeated", (Base, Base), {})
    assert repeated.__bases__ == (Base, Base)
    assert Base.__subclasses__() == keep + [repeated]
    for bases in ((Base,), (Base, Base)):
        repeated.__bases__ = bases
        assert repeated.__bases__ == bases
        assert Base.__subclasses__() == keep + [repeated]

    class RollbackMeta(type):
        level = 0

        def mro(cls):
            if RollbackMeta.level == 0:
                RollbackMeta.level = 1
                try:
                    try:
                        cls.__bases__ = cls.__bases__
                    except ValueError:
                        pass
                finally:
                    RollbackMeta.level = 0
            elif RollbackMeta.level == 1:
                RollbackMeta.level = 2
                try:
                    cls.__bases__ = cls.__bases__
                    raise ValueError("custom mro failure")
                finally:
                    RollbackMeta.level = 1
            return type.mro(cls)

    restored = RollbackMeta("Restored", (object,), {})
    assert restored.__bases__ == (object,)
    assert object.__subclasses__().count(restored) == 1


test_custom_mro_subclass_publication()
