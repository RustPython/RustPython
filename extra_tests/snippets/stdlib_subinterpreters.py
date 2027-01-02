import gc
import os
import subprocess
import sys
import tempfile
from pathlib import Path

import _interpchannels
import _interpreters


def roundtrip_buffer(view):
    cid = _interpchannels.create(3)
    try:
        _interpchannels.send_buffer(cid, view, blocking=False)
        received, unbound = _interpchannels.recv(cid)
        assert unbound is None
        return received
    finally:
        _interpchannels.destroy(cid)


data = bytearray(range(12))
for view in (memoryview(data)[2:10:2], memoryview(data).cast("I")):
    received = roundtrip_buffer(view)
    assert received.tolist() == view.tolist()
    assert received.shape == view.shape
    assert received.strides == view.strides
    assert received.format == view.format
    assert received.itemsize == view.itemsize


# A subinterpreter's finalizing thread need not be the process main thread.
# Keep a regression bounded: the old eval-breaker parked this worker forever.
subprocess.run(
    [
        sys.executable,
        "-c",
        """
from concurrent import interpreters
from threading import Thread

completed = []

def worker():
    interp = interpreters.create()
    interp.exec('''
import gc, weakref
gc.disable()
class C:
    pass
item = C()
item.cycle = item
ref = weakref.ref(item, lambda _: None)
del item
''')
    interp.close()
    completed.append(True)

thread = Thread(target=worker)
thread.start()
thread.join()
assert completed == [True]
""",
    ],
    check=True,
    timeout=30,
)


# Concurrent close requests share the process-wide eval breaker.
subprocess.run(
    [
        sys.executable,
        "-c",
        """
from concurrent import interpreters
import threading
a, b = interpreters.create(), interpreters.create()
barrier = threading.Barrier(3)
errors = []
def close(interp):
    try:
        barrier.wait(10)
        interp.close()
    except BaseException as exc:
        errors.append(exc)
threads = [threading.Thread(target=close, args=(interp,), daemon=True) for interp in (a,b)]
for t in threads:t.start()
barrier.wait(10)
for t in threads:
    t.join(15)
    assert not t.is_alive(), 'interpreter close did not return'
assert not errors, errors
assert a.id not in [i.id for i in interpreters.list_all()]
assert b.id not in [i.id for i in interpreters.list_all()]
""",
    ],
    check=True,
    timeout=30,
)


# Script globals persist in the isolated copy, without replacing worker __main__.
with tempfile.TemporaryDirectory() as directory:
    script = Path(directory) / "pool_main.py"
    script.write_text(
        """
from concurrent.futures import InterpreterPoolExecutor

counter = 0

def increment():
    global counter
    import __main__
    counter += 1
    return counter, hasattr(__main__, 'increment')

def inspect_state():
    import __main__
    return counter, hasattr(__main__, 'increment')

def consume(queue):
    from threading import Barrier, Thread
    barrier = Barrier(2)
    results = []
    def receive():
        barrier.wait()
        results.append(queue.get()())
    threads = [Thread(target=receive) for _ in range(2)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    return tuple(results)

if __name__ == '__main__':
    from concurrent import interpreters
    queue = interpreters.create_queue()
    queue.put(inspect_state)
    queue.put(inspect_state)
    interp = interpreters.create()
    try:
        assert interp.call(consume, queue) == ((0, False), (0, False))
    finally:
        interp.close()
    with InterpreterPoolExecutor(max_workers=1) as pool:
        assert pool.submit(increment).result() == (1, False)
        assert pool.submit(increment).result() == (2, False)
    assert counter == 0
""",
        encoding="utf-8",
    )
    subprocess.run([sys.executable, str(script)], check=True, timeout=30)


# Releasing queued buffers can run a finalizer which reenters the channel API.
subprocess.run(
    [
        sys.executable,
        "-c",
        """
import _interpchannels as channels
import _interpreters
import sys

released = []

class Exporter(bytearray):
    def __del__(self):
        channels.list_all()
        released.append(True)

for operation in ("destroy", "close", "drop", "timeout"):
    # CPython 3.14.6 also deadlocks when close/drop releases a reentrant exporter.
    if sys.implementation.name == "cpython" and operation in ("close", "drop"):
        continue
    channel = channels.create(3)
    released.clear()
    if operation == "timeout":
        try:
            channels.send_buffer(channel, Exporter(b"data"), timeout=0)
        except TimeoutError:
            pass
        else:
            raise AssertionError("send must time out without a receiver")
    else:
        channels.send_buffer(channel, Exporter(b"data"), blocking=False)
        assert not released
        if operation == "destroy":
            channels.destroy(channel)
        elif operation == "close":
            channels.close(channel, force=True)
        else:
            del channel
    assert released == [True], operation
""",
    ],
    check=True,
    timeout=30,
)


def check_preserve_exc_conversion():
    trace = []

    class Flag:
        def __init__(self, name, raises=False):
            self.name = name
            self.raises = raises

        def __bool__(self):
            trace.append(self.name)
            if self.raises:
                raise RuntimeError(self.name)
            return False

        def __del__(self):
            trace.append("del-" + self.name)

    class Id:
        def __index__(self):
            trace.append("id")
            return -1

    # Conversion is required even when preserve_exc's value is unused. It must
    # precede restrict conversion and the implementation's id lookup.
    try:
        _interpreters.call(
            Id(),
            None,
            preserve_exc=Flag("preserve", True),
            restrict=Flag("restrict", True),
        )
    except RuntimeError as exc:
        assert str(exc) == "preserve"
    else:
        raise AssertionError("preserve_exc was not converted")
    assert [event for event in trace if not event.startswith("del-")] == ["preserve"]

    trace.clear()
    try:
        _interpreters.call(
            Id(), None, preserve_exc=Flag("preserve"), restrict=Flag("restrict", True)
        )
    except RuntimeError as exc:
        assert str(exc) == "restrict"
    else:
        raise AssertionError("restrict was not converted")
    assert trace[:2] == ["preserve", "restrict"], trace

    # The original kwargs ownership must survive conversion. Both **dict
    # insertion orders retain the original inputs through id resolution.
    for reverse in (False, True):
        trace.clear()
        try:
            if reverse:
                _interpreters.call(
                    Id(),
                    None,
                    **{"restrict": Flag("restrict"), "preserve_exc": Flag("preserve")},
                )
            else:
                _interpreters.call(
                    Id(),
                    None,
                    **{"preserve_exc": Flag("preserve"), "restrict": Flag("restrict")},
                )
        except ValueError:
            pass
        else:
            raise AssertionError("negative id was accepted")
        cleanup = (
            ["del-restrict", "del-preserve"]
            if reverse
            else ["del-preserve", "del-restrict"]
        )
        assert trace == ["preserve", "restrict", "id"] + cleanup, trace

    # Existing tuple/dict conversions still take precedence over the flags.
    for bad in ({"args": None}, {"kwargs": None}):
        trace.clear()
        try:
            _interpreters.call(Id(), None, preserve_exc=Flag("preserve", True), **bad)
        except TypeError:
            pass
        else:
            raise AssertionError("invalid call arguments were accepted")
        assert [event for event in trace if not event.startswith("del-")] == [], trace


check_preserve_exc_conversion()


# Clinic binding must finish before module-specific id/config interpretation.
def check_interpreter_clinic():
    import inspect

    signatures = {
        "list_all": "(*, require_ready=False)",
        "create": "(config='isolated', *, reqrefs=False)",
        "destroy": "(id, *, restrict=False)",
        "is_running": "(id, *, restrict=False)",
        "whence": "(id)",
        "get_config": "(id, *, restrict=False)",
        "is_shareable": "(obj)",
        "exec": "(id, code, shared={}, *, restrict=False)",
        "run_string": "(id, script, shared={}, *, restrict=False)",
        "run_func": "(id, func, shared={}, *, restrict=False)",
        "call": "(id, callable, args=(), kwargs={}, *, preserve_exc=False, restrict=False)",
        "set___main___attrs": "(id, updates, *, restrict=False)",
        "incref": "(id, *, implieslink=False, restrict=False)",
        "decref": "(id, *, restrict=False)",
        "capture_exception": "(exc=None)",
    }
    for name, expected in signatures.items():
        func = getattr(_interpreters, name)
        assert str(inspect.signature(func)) == expected, name
        raw = " ".join(func.__text_signature__.split())
        assert raw == "($module, /, " + expected[1:], (name, raw)

    trace = []

    class Flag:
        def __init__(self, label, raises=False):
            self.label = label
            self.raises = raises

        def __bool__(self):
            trace.append(self.label)
            if self.raises:
                raise RuntimeError(self.label)
            return False

    class Id:
        def __index__(self):
            trace.append("id")
            return -1

        def __repr__(self):
            return "negative-id"

    def check_error(func, args, kwargs, error, message, expected_trace=()):
        trace.clear()
        try:
            func(*args, **kwargs)
        except error as exc:
            assert str(exc) == message, (func.__name__, str(exc), message)
        else:
            raise AssertionError(func.__name__)
        assert trace == list(expected_trace), (func.__name__, trace, expected_trace)

    for name, missing in [
        ("exec", "code"),
        ("run_string", "script"),
        ("run_func", "func"),
        ("call", "callable"),
        ("set___main___attrs", "updates"),
    ]:
        check_error(
            getattr(_interpreters, name),
            (),
            {"id": -1},
            TypeError,
            f"{name}() missing required argument '{missing}' (pos 2)",
        )

    # The unused preserve_exc flag still runs its Clinic bool converter, before id.
    check_error(
        _interpreters.call,
        (Id(), None),
        {"preserve_exc": Flag("preserve", True)},
        RuntimeError,
        "preserve",
        ["preserve"],
    )
    check_error(
        _interpreters.call,
        (Id(), None),
        {"preserve_exc": Flag("preserve"), "restrict": Flag("restrict", True)},
        RuntimeError,
        "restrict",
        ["preserve", "restrict"],
    )
    check_error(
        _interpreters.incref,
        (Id(),),
        {"implieslink": Flag("implieslink"), "restrict": Flag("restrict")},
        ValueError,
        "interpreter ID must be a non-negative int, got negative-id",
        ["implieslink", "restrict", "id"],
    )

    # Real typed arguments are checked in Clinic order, before later flags and id.
    for name, args, kwargs, parameter, expected_type in [
        ("exec", (Id(), None), {"shared": None}, "shared", "dict"),
        ("run_func", (Id(), None), {"shared": None}, "shared", "dict"),
        ("run_string", (Id(), None), {"shared": None}, "script", "str"),
        ("call", (Id(), None), {"args": None, "kwargs": None}, "args", "tuple"),
        ("call", (Id(), None), {"kwargs": None}, "kwargs", "dict"),
        ("set___main___attrs", (Id(), None), {}, "updates", "dict"),
    ]:
        kwargs["restrict"] = Flag("restrict", True)
        check_error(
            getattr(_interpreters, name),
            args,
            kwargs,
            TypeError,
            f"{name}() argument '{parameter}' must be {expected_type}, not None",
        )

    # Full keyword binding rejects duplicates/unknown names before conversion.
    check_error(
        _interpreters.call,
        (-1, None),
        {"id": 2, "preserve_exc": Flag("preserve", True)},
        TypeError,
        "argument for call() given by name ('id') and position (1)",
    )
    check_error(
        _interpreters.call,
        (-1, None),
        {"unexpected": 1, "preserve_exc": Flag("preserve", True)},
        TypeError,
        "call() got an unexpected keyword argument 'unexpected'",
    )

    # O! accepts subclasses without invoking user conversion protocols.
    class TupleSubclass(tuple):
        pass

    class DictSubclass(dict):
        pass

    class StrSubclass(str):
        pass

    for name, args, kwargs in [
        ("call", (-1, None), {"args": TupleSubclass(), "kwargs": DictSubclass()}),
        ("run_string", (-1, StrSubclass("pass")), {"shared": DictSubclass()}),
        ("exec", (-1, None), {"shared": DictSubclass()}),
        ("set___main___attrs", (-1, DictSubclass()), {}),
    ]:
        check_error(
            getattr(_interpreters, name),
            args,
            kwargs,
            ValueError,
            "interpreter ID must be a non-negative int, got -1",
        )
    assert _interpreters.capture_exception() is None
    assert _interpreters.capture_exception(None) is None
    assert _interpreters.is_shareable(obj=None)

    # The native wrapper keeps original owners, including failed conversions.
    class TemporaryFlag(Flag):
        def __del__(self):
            trace.append("del-" + self.label)

    for raises in (False, True):
        for mode in range(4):
            trace.clear()
            try:
                if mode == 0:
                    _interpreters.call(
                        Id(),
                        None,
                        preserve_exc=TemporaryFlag("preserve"),
                        restrict=TemporaryFlag("restrict", raises),
                    )
                elif mode == 1:
                    _interpreters.call(
                        Id(),
                        None,
                        restrict=TemporaryFlag("restrict", raises),
                        preserve_exc=TemporaryFlag("preserve"),
                    )
                elif mode == 2:
                    _interpreters.call(
                        Id(),
                        None,
                        **{
                            "preserve_exc": TemporaryFlag("preserve"),
                            "restrict": TemporaryFlag("restrict", raises),
                        },
                    )
                else:
                    _interpreters.call(
                        Id(),
                        None,
                        **{
                            "restrict": TemporaryFlag("restrict", raises),
                            "preserve_exc": TemporaryFlag("preserve"),
                        },
                    )
            except (ValueError, RuntimeError):
                pass
            else:
                raise AssertionError(mode)
            expected = ["preserve", "restrict"] + ([] if raises else ["id"])
            # Direct calls release the evaluation stack in reverse, whereas
            # expanded calls release the keyword mapping in insertion order.
            reverse = mode % 2 == 1
            if mode < 2:
                reverse = not reverse
            if raises:
                # The __bool__ traceback owns restrict until exception cleanup.
                reverse = False
            expected += (
                ["del-restrict", "del-preserve"]
                if reverse
                else ["del-preserve", "del-restrict"]
            )
            assert trace == expected, (mode, raises, trace)

    class TemporaryId(Id):
        def __del__(self):
            trace.append("del-id")

    class TemporaryValue:
        def __init__(self, name):
            self.name = name

        def __del__(self):
            trace.append("del-" + self.name)

    class TemporaryTuple(tuple):
        def __del__(self):
            trace.append("del-args")

    class TemporaryDict(dict):
        def __del__(self):
            trace.append("del-kwargs")

    # Positional values and borrowed payloads have the same owners as flags.
    # Binding failures must also release those owners without any conversion.
    for invoke, converted, destroyed in (
        (
            lambda: _interpreters.call(
                TemporaryId(),
                TemporaryValue("callable"),
                TemporaryTuple(),
                TemporaryDict(),
                preserve_exc=TemporaryFlag("preserve"),
                restrict=TemporaryFlag("restrict"),
            ),
            ["preserve", "restrict", "id"],
            ["restrict", "preserve", "kwargs", "args", "callable", "id"],
        ),
        (
            lambda: _interpreters.call(
                restrict=TemporaryFlag("restrict"),
                callable=TemporaryValue("callable"),
                id=TemporaryId(),
                kwargs=TemporaryDict(),
                preserve_exc=TemporaryFlag("preserve"),
                args=TemporaryTuple(),
            ),
            ["preserve", "restrict", "id"],
            ["args", "preserve", "kwargs", "id", "callable", "restrict"],
        ),
        (
            lambda: _interpreters.call(
                TemporaryId(),
                TemporaryValue("callable"),
                TemporaryTuple(),
                TemporaryDict(),
                **dict(
                    restrict=TemporaryFlag("restrict"),
                    preserve_exc=TemporaryFlag("preserve"),
                ),
            ),
            ["preserve", "restrict", "id"],
            ["restrict", "preserve", "kwargs", "args", "callable", "id"],
        ),
        (
            lambda: _interpreters.call(
                **dict(
                    id=TemporaryId(),
                    callable=TemporaryValue("callable"),
                    args=TemporaryTuple(),
                    kwargs=TemporaryDict(),
                    preserve_exc=TemporaryFlag("preserve"),
                    restrict=TemporaryFlag("restrict"),
                )
            ),
            ["preserve", "restrict", "id"],
            ["id", "callable", "args", "kwargs", "preserve", "restrict"],
        ),
        (
            lambda: _interpreters.call(
                TemporaryId(),
                TemporaryValue("callable"),
                preserve_exc=TemporaryFlag("preserve"),
                restrict=TemporaryFlag("restrict"),
                unexpected=TemporaryValue("unexpected"),
            ),
            [],
            ["unexpected", "restrict", "preserve", "callable", "id"],
        ),
        (
            lambda: _interpreters.call(
                TemporaryId(),
                TemporaryValue("callable"),
                **dict(
                    preserve_exc=TemporaryFlag("preserve"),
                    restrict=TemporaryFlag("restrict"),
                    unexpected=TemporaryValue("unexpected"),
                ),
            ),
            [],
            ["preserve", "restrict", "unexpected", "callable", "id"],
        ),
    ):
        for _ in range(32):
            trace.clear()
            try:
                invoke()
            except (TypeError, ValueError):
                pass
            else:
                raise AssertionError("invalid call succeeded")
            assert trace == converted + ["del-" + name for name in destroyed], trace

    class TemporaryCurrentId(TemporaryId):
        def __index__(self):
            trace.append("id")
            return _interpreters.get_current()[0]

    for invoke, destroyed in (
        (
            lambda: _interpreters.is_running(
                TemporaryCurrentId(), restrict=TemporaryFlag("restrict")
            ),
            ["restrict", "id"],
        ),
        (
            lambda: _interpreters.is_running(
                **dict(id=TemporaryCurrentId(), restrict=TemporaryFlag("restrict"))
            ),
            ["id", "restrict"],
        ),
    ):
        trace.clear()
        assert isinstance(invoke(), bool)
        assert trace == ["restrict", "id"] + ["del-" + name for name in destroyed]

    check_error(
        _interpreters.call,
        (-1, None),
        {"args": None, "unexpected": 1},
        TypeError,
        "call() got an unexpected keyword argument 'unexpected'",
    )


check_interpreter_clinic()


def names(xs):
    return {c.__name__ for c in xs}


# Heap subclasses of a static type stay on the creating interpreter's list.
main_before = names(int.__subclasses__())
interp = _interpreters.create()
try:
    res = _interpreters.exec(
        interp,
        """
class SubInt(int):
    pass
assert 'SubInt' in {c.__name__ for c in int.__subclasses__()}
""",
    )
    assert res is None, res
    assert "SubInt" not in names(int.__subclasses__())
    assert names(int.__subclasses__()) == main_before

    class MainSub(int):
        pass

    res = _interpreters.exec(
        interp,
        """
assert 'MainSub' not in {c.__name__ for c in int.__subclasses__()}
""",
    )
    assert res is None, res
finally:
    _interpreters.destroy(interp)
assert "SubInt" not in names(int.__subclasses__())
assert "MainSub" in names(int.__subclasses__())


# Static-to-static links are recreated for a fresh interpreter.
assert int in object.__subclasses__()
interp = _interpreters.create()
try:
    res = _interpreters.exec(
        interp,
        """
assert int in object.__subclasses__()
""",
    )
    assert res is None, res
finally:
    _interpreters.destroy(interp)


# Main still works after destroy.
list(int.__subclasses__())
int.__mro__
(1).__class__


# A queued ChannelID keeps the referenced mailbox alive, even after the
# sender drops its last local ID. An explicitly resolvable ID reconstructs
# the high-level endpoint without changing its direction.
def check_channel_transport():
    from concurrent import interpreters

    import _interpchannels as low
    from test.support import channels

    mailbox = low.create()
    receiver, sender = channels.create()
    try:
        assert interpreters.is_shareable(receiver)
        assert interpreters.is_shareable(sender)
        source = low._channel_id(int(sender.id), send=True, _resolve=True)
        low.send(mailbox, source, blocking=False)
        del source, sender
        got, unbound = low.recv(mailbox)
        assert type(got) is channels.SendChannel
        assert unbound is None
        got.send_nowait(b"resolved")
        assert receiver.recv_nowait() == b"resolved"

        payload = low.create()
        expected = int(payload)
        low.send(mailbox, payload, blocking=False)
        del payload
        received_id, unbound = low.recv(mailbox)
        assert int(received_id) == expected
        assert unbound is None
    finally:
        receiver.close()
        low.destroy(mailbox)


check_channel_transport()


# Per-interpreter static type namespace.
import ast

assert not hasattr(ast.AST, "_rp_marker")
interp = _interpreters.create()
try:
    res = _interpreters.exec(
        interp,
        """
import ast
ast.AST._rp_marker = 1
assert ast.AST._rp_marker == 1
""",
    )
    assert res is None, res
    assert not hasattr(ast.AST, "_rp_marker")
finally:
    _interpreters.destroy(interp)

main_add_id = id(int.__add__)
interp = _interpreters.create()
try:
    res = _interpreters.exec(
        interp,
        f"""
assert id(int.__add__) != {main_add_id}
""",
    )
    assert res is None, res
finally:
    _interpreters.destroy(interp)
assert int.__add__(1, 2) == 3


# Per-interpreter weakrefs to static types.
import weakref

main_int_ref = weakref.ref(int)
main_int_proxy = weakref.proxy(int)
main_ref_ids = [id(x) for x in weakref.getweakrefs(int)]
main_count = weakref.getweakrefcount(int)
assert main_int_ref() is int
assert weakref.ref(int) is main_int_ref
assert id(main_int_ref) in main_ref_ids

interp = _interpreters.create()
try:
    res = _interpreters.exec(
        interp,
        f"""
import os
import weakref

r = weakref.ref(int)
assert r() is int
assert r is weakref.ref(int)
assert id(r) != {id(main_int_ref)}
child_ids = [id(x) for x in weakref.getweakrefs(int)]
assert all(i not in child_ids for i in {main_ref_ids})
p = weakref.proxy(int)
assert id(p) != {id(main_int_proxy)}

def cb(wr, _exit=os._exit):
    _exit(3)
cb_ref = weakref.ref(int, cb)
assert any(
    x.__callback__ is cb
    for x in weakref.getweakrefs(int)
    if isinstance(x, weakref.ref)
)
""",
    )
    assert res is None, res
    assert weakref.ref(int) is main_int_ref
    assert weakref.getweakrefcount(int) == main_count
    assert [id(x) for x in weakref.getweakrefs(int)] == main_ref_ids
finally:
    _interpreters.destroy(interp)

assert weakref.ref(int) is main_int_ref
assert weakref.ref(int)() is int
assert weakref.getweakrefcount(int) == main_count
assert [id(x) for x in weakref.getweakrefs(int)] == main_ref_ids


# The public monitoring sentinels must match the objects used by dispatch
# in each interpreter, even after another interpreter imports sys.
from concurrent import interpreters

monitoring_source = """
import sys
m = sys.monitoring
disable, missing = m.DISABLE, m.MISSING
assert disable is not missing
assert sys.monitoring.DISABLE is disable
assert sys.monitoring.MISSING is missing
events = m.events.PY_START
calls = []

def target():
    return 5

def callback(code, offset):
    assert code is target.__code__
    assert m.DISABLE is disable and m.MISSING is missing
    calls.append(offset)
    return disable

def caller():
    return target()

seen = []

def on_call(code, offset, callee, arg):
    if code is caller.__code__ and callee is target:
        seen.append(arg is missing)

m.use_tool_id(4, "sentinel")
m.register_callback(4, m.events.CALL, on_call)
m.set_local_events(4, caller.__code__, m.events.CALL)
assert caller() == 5
assert seen == [True], ("MISSING in CALL", seen)
m.set_local_events(4, caller.__code__, 0)
m.register_callback(4, events, callback)
m.set_local_events(4, target.__code__, events)
try:
    assert target() == target() == 5
    assert len(calls) == 1, ("before restart", calls, m.get_local_events(4, target.__code__))
    m.restart_events()
    assert target() == target() == 5
    assert len(calls) == 2, ("after restart", calls, m.get_local_events(4, target.__code__))
finally:
    m.free_tool_id(4)
"""
exec(monitoring_source, {})
for _ in range(2):
    interp = interpreters.create()
    try:
        interp.exec(monitoring_source)
    finally:
        interp.close()
exec(monitoring_source, {})


# The collector of one interpreter counts, lists and freezes only its own objects.
interp = _interpreters.create()
gc_was_enabled = gc.isenabled()
gc.disable()
try:
    res = _interpreters.exec(
        interp,
        """
import gc
gc.disable()
count = sum(gc.get_count())
tracked = len(gc.get_objects())
""",
    )
    assert res is None, res

    main_tracked = len(gc.get_objects())
    main_objects = [[] for _ in range(20_000)]
    assert len(gc.get_objects()) - main_tracked >= 20_000
    gc.freeze()
    assert gc.get_freeze_count() >= 20_000

    res = _interpreters.exec(
        interp,
        """
# Running this code tracks a few objects of its own.
grown = sum(gc.get_count()) - count
assert abs(grown) < 1_000, grown
grown = len(gc.get_objects()) - tracked
assert abs(grown) < 1_000, grown

assert gc.get_freeze_count() == 0
gc.unfreeze()
gc.freeze()
frozen = gc.get_freeze_count()
assert 0 < frozen < tracked + 1_000, (frozen, tracked)
""",
    )
    assert res is None, res

    assert gc.get_freeze_count() >= 20_000
    gc.unfreeze()
    assert gc.get_freeze_count() == 0
    del main_objects

    res = _interpreters.exec(interp, "assert gc.get_freeze_count() > 0; gc.unfreeze()")
    assert res is None, res
finally:
    gc.unfreeze()
    if gc_was_enabled:
        gc.enable()
    _interpreters.destroy(interp)


# Adapters, converters and the callback traceback flag belong to one interpreter.
try:
    import sqlite3
except ImportError:
    sqlite3 = None

if sqlite3 is not None:
    sqlite_helpers = """
import sqlite3
import sys

def observe():
    reported = []
    hook = sys.unraisablehook
    sys.unraisablehook = lambda args: reported.append(args.exc_type)
    con = sqlite3.connect(":memory:", detect_types=sqlite3.PARSE_COLNAMES)
    try:
        con.create_function("fail", 0, lambda: 1 / 0)
        try:
            con.execute("select fail()")
        except sqlite3.OperationalError:
            pass
        else:
            raise AssertionError("fail() must raise")
        row = con.execute('select ?, ?, x\\'41\\' as "x [probe]"', (1, 1j)).fetchone()
    except sqlite3.ProgrammingError:
        row = con.execute('select ?, null, x\\'41\\' as "x [probe]"', (1,)).fetchone()
    finally:
        con.close()
        sys.unraisablehook = hook
    return row, reported

def configure(tag):
    sqlite3.register_adapter(int, lambda value: f"int {tag}")
    sqlite3.register_adapter(complex, lambda value: f"complex {tag}")
    sqlite3.register_converter("probe", lambda value: f"probe {tag}")
    sqlite3.enable_callback_tracebacks(True)

def check_default():
    assert observe() == ((1, None, b"A"), []), observe()
    assert (int, sqlite3.PrepareProtocol) not in sqlite3.adapters
    assert "PROBE" not in sqlite3.converters

def check_configured(tag):
    row = (f"int {tag}", f"complex {tag}", f"probe {tag}")
    assert observe() == (row, [ZeroDivisionError]), observe()
    assert sqlite3.adapt(1) == f"int {tag}"
    assert sqlite3.adapters[int, sqlite3.PrepareProtocol](1) == f"int {tag}"
    assert sqlite3.converters["PROBE"](b"") == f"probe {tag}"
"""

    def sqlite_exec(interp, source):
        res = _interpreters.exec(interp, source)
        assert res is None, res

    sqlite_main = {}
    exec(sqlite_helpers, sqlite_main)
    interp = _interpreters.create()
    try:
        sqlite_exec(interp, sqlite_helpers + "check_default(); configure('sub')")
        sqlite_main["check_default"]()
        sqlite_main["configure"]("main")
        sqlite_exec(interp, "check_configured('sub')")
        sqlite_main["check_configured"]("main")
    finally:
        _interpreters.destroy(interp)
    sqlite_main["check_configured"]("main")

    interp = _interpreters.create()
    try:
        sqlite_exec(interp, sqlite_helpers + "check_default()")
    finally:
        _interpreters.destroy(interp)
        sqlite3.enable_callback_tracebacks(False)


# The interpreter that exported a buffer releases it, whoever used it last: the
# exporter's finalizer runs there.
class Exporter(bytearray):
    def __del__(self):
        released_in.append(_interpreters.get_current()[0])


released_in = []
interp = _interpreters.create()
try:
    exporter = Exporter(b"data")
    res = _interpreters.exec(interp, "", shared={"view": memoryview(exporter)})
    assert res is None, res
    del exporter
    assert released_in == [], released_in
    res = _interpreters.exec(interp, "assert bytes(view) == b'data'; del view")
    assert res is None, res
    # Released at the next safepoint.
    for _ in range(10):
        pass
    assert released_in == [_interpreters.get_current()[0]], released_in
finally:
    _interpreters.destroy(interp)


# Once that interpreter is gone, nobody does: its code must not run in another one.
reader, writer = os.pipe()
try:
    channel = _interpchannels.create(1)
    interp = _interpreters.create()
    try:
        res = _interpreters.exec(
            interp,
            f"""
import _interpchannels
import os

class Exporter:
    def __buffer__(self, flags):
        return memoryview(b"data")

    def __release_buffer__(self, view, write=os.write):
        write({writer}, b"released")

    def __del__(self, write=os.write):
        write({writer}, b"deleted")

_interpchannels.send_buffer({int(channel)}, Exporter(), blocking=False)
""",
        )
        assert res is None, res
        view, _ = _interpchannels.recv(channel)
        assert bytes(view) == b"data"
    finally:
        _interpreters.destroy(interp)
    del view
    os.write(writer, b".")
    data = os.read(reader, 100)
    assert data == b".", data
    _interpchannels.destroy(channel)
finally:
    os.close(reader)
    os.close(writer)


# Each interpreter has its own exception types: a special method that one of them
# defines is not looked up by another.
interp = _interpreters.create()
try:
    for source in (
        "import struct; exc_type = struct.error; exc = exc_type()",
        "import io; exc_type = io.UnsupportedOperation; exc = exc_type()",
        "import zlib; exc_type = zlib.error; exc = exc_type()",
        "exc_type = ExceptionGroup; exc = exc_type('', [ValueError()])",
    ):
        namespace = {}
        exec(source, namespace)
        exc_type = namespace["exc_type"]
        exc_type.__len__ = lambda self: 0
        exc_type.__call__ = lambda self: None
        try:
            assert not namespace["exc"]
            assert callable(namespace["exc"])
            res = _interpreters.exec(
                interp, source + "; assert exc; assert not callable(exc)"
            )
            assert res is None, (source, res)
        finally:
            del exc_type.__len__, exc_type.__call__
finally:
    _interpreters.destroy(interp)


# A finalizer that runs in the last collection still gets the exception types that
# it kept from before. A warning filter may never be collected.
for keep, expected in (
    ("struct.error.late = late", {b"same."}),
    (
        "warnings.simplefilter('ignore', type('W', (Warning,), {'late': late}))",
        {b"same.", b"."},
    ),
):
    reader, writer = os.pipe()
    try:
        interp = _interpreters.create()
        try:
            res = _interpreters.exec(
                interp,
                f"""
import os
import struct
import warnings

class Late:
    def __del__(
        self,
        unpack=struct.Struct("i").unpack,
        error=struct.error,
        any_error=BaseException,
        write=os.write,
    ):
        try:
            unpack(b"")
        except error:
            write({writer}, b"same")
        except any_error:
            write({writer}, b"different")

late = Late()
late.cycle = late
{keep}
del late
""",
            )
            assert res is None, res
        finally:
            _interpreters.destroy(interp)
        os.write(writer, b".")
        data = os.read(reader, 100)
        assert data in expected, (keep, data)
    finally:
        os.close(reader)
        os.close(writer)


# A finalizer that runs when `sys` is cleared can still use every codec function.
reader, writer = os.pipe()
try:
    interp = _interpreters.create()
    try:
        res = _interpreters.exec(
            interp,
            f"""
import _codecs
import os
import sys

class Late:
    def __del__(self, build=_codecs.charmap_build, write=os.write):
        build("ab")
        write({writer}, b"built")

_codecs.charmap_build("ab")
sys.late = Late()
""",
        )
        assert res is None, res
    finally:
        _interpreters.destroy(interp)
    os.write(writer, b".")
    data = os.read(reader, 100)
    assert data == b"built.", data
finally:
    os.close(reader)
    os.close(writer)


# A fork waits for the collections in progress in other interpreters, so that the
# child can collect in all of them. The child crashes in CPython 3.15.2.
if hasattr(os, "fork") and sys.implementation.name == "rustpython":
    subprocess.run(
        [
            sys.executable,
            "-c",
            """
import gc
import os
import warnings

import _interpreters

warnings.simplefilter("ignore", DeprecationWarning)
interps = [_interpreters.create("legacy") for _ in range(2)]

def run(interp, source):
    res = _interpreters.exec(interp, source)
    assert res is None, res

for interp in interps:
    run(interp, '''
import gc
import threading

def garbage():
    node = []
    node.append(node)

def loop():
    while not stop:
        garbage()
        gc.collect()

stop = False
live = [[i] for i in range(20000)]
worker = threading.Thread(target=loop)
worker.start()
''')

for _ in range(20):
    pid = os.fork()
    if pid == 0:
        try:
            for interp in interps:
                run(interp, "garbage(); assert gc.collect() >= 1; assert len(live) == 20000")
            gc.collect()
        except BaseException as exc:
            print(exc, flush=True)
            os._exit(1)
        os._exit(0)
    _, status = os.waitpid(pid, 0)
    assert status == 0, status

for interp in interps:
    run(interp, "stop = True; worker.join()")
    _interpreters.destroy(interp)
""",
        ],
        check=True,
        timeout=300,
    )
