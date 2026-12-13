"""Native SimpleQueue constructor slots and ring buffer allocation."""

from _queue import SimpleQueue


class Inherited(SimpleQueue):
    pass


class CustomInit(SimpleQueue):
    def __init__(self, value, *, unit):
        self.result = value, unit


for cls in (SimpleQueue, Inherited):
    for args, kwargs, kind in [
        ((1,), {"unit": 2}, "positional"),
        ((), {"unit": 2}, "keyword"),
    ]:
        try:
            cls(*args, **kwargs)
        except TypeError as exc:
            assert str(exc) == f"SimpleQueue() takes no {kind} arguments", exc
        else:
            raise AssertionError("unexpected constructor arguments were accepted")

q = CustomInit(3, unit=4)
assert q.result == (3, 4)
q.put("marker")
assert q.get_nowait() == "marker"
assert repr(q).startswith(f"<{__name__}.CustomInit object at ")
assert "__repr__" not in SimpleQueue.__dict__

q = SimpleQueue()
initial = q.__sizeof__()
for i in range(64):
    q.put(i)
assert q.__sizeof__() > initial
assert [q.get_nowait() for _ in range(64)] == list(range(64))
# Shrinking may give back unused space, but must not shrink below the
# minimum or depend on CPython's object header layout.
assert q.__sizeof__() >= initial
for i in range(16):
    q.put(i)
    assert q.get_nowait() == i
    assert q.__sizeof__() == initial
