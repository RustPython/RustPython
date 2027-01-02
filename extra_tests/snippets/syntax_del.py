from testutils import assert_raises

a = 1
del a

class MyObject: pass
foo = MyObject()
foo.bar = 2
assert hasattr(foo, 'bar')
del foo.bar

assert not hasattr(foo, 'bar')

x = 1
y = 2
del (x, y)
assert_raises(NameError, lambda: x)  # noqa: F821
assert_raises(NameError, lambda: y)  # noqa: F821

with assert_raises(NameError):
    del y  # noqa: F821

# see https://github.com/RustPython/RustPython/issues/4863

class MyTest:
    def __del__(self):
        type(self)()

def test_del_panic():
    mytest = MyTest()
    del mytest

# see https://github.com/RustPython/RustPython/issues/4910

def f():
    del b # noqa

b = 'a'
assert_raises(UnboundLocalError, f)


def test_delete_empty_cell():
    def empty_local_cell():
        def capture():
            return x

        del x

    def twice_local_cell():
        def capture():
            return x

        x = 1
        del x
        del x

    def nonlocal_deleter(initialized):
        if initialized:
            x = 1

        def delete():
            nonlocal x
            del x

        return delete

    local_message = "cannot access local variable 'x' where it is not associated with a value"
    for delete in (empty_local_cell, twice_local_cell):
        with assert_raises(UnboundLocalError) as caught:
            delete()
        assert str(caught.exception) == local_message
        assert caught.exception.name is None

    free_message = (
        "cannot access free variable 'x' where it is not associated with a value in enclosing scope"
    )
    first = nonlocal_deleter(True)
    first()
    for delete in (nonlocal_deleter(False), first):
        with assert_raises(NameError) as caught:
            delete()
        assert type(caught.exception) is NameError
        assert str(caught.exception) == free_message
        assert caught.exception.name == "x"

    # Clear the slot before decref, and do not hold a cell lock while a
    # finalizer observes the empty slot and stores a new value.
    observed = []

    def observe():
        nonlocal x
        with assert_raises(NameError):
            x
        observed.append("empty")
        x = "replacement"

    class Finalizer:
        def __del__(self):
            observe()

    x = Finalizer()
    del x
    assert x == "replacement"
    assert observed == ["empty"]


test_delete_empty_cell()


def test_unbound_fast_and_cell_load_messages():
    def fast():
        if False:
            x = 1
        return x

    def cell():
        def capture():
            return x

        if False:
            x = 1
        return x

    for load in (fast, cell):
        with assert_raises(UnboundLocalError) as caught:
            load()
        assert str(caught.exception) == (
            "cannot access local variable 'x' where it is not associated with a value"
        )
        assert caught.exception.name is None


test_unbound_fast_and_cell_load_messages()
