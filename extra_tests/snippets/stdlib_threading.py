import multiprocessing
import os
import signal
import sys
import threading
import time

from testutils import assert_raises


def import_in_thread(module_name):
    outcome = {}
    error = {}

    def worker():
        try:
            module = __import__(module_name, fromlist=["*"])
            outcome["name"] = module.__name__
        except Exception as exc:
            error["exc"] = exc

    thread = threading.Thread(target=worker)
    thread.start()
    thread.join(timeout=5)
    assert not thread.is_alive(), "thread did not finish in time"
    if "exc" in error:
        raise error["exc"]

    assert outcome["name"] == module_name


def run_exec(code):
    result = {}
    error = {}

    def worker():
        try:
            scope = {"__builtins__": __builtins__}
            exec(code, scope, scope)  # noqa: S102 - intentional threaded exec regression test
            result["scope"] = scope
        except Exception as exc:
            error["exc"] = exc

    thread = threading.Thread(target=worker)
    thread.start()
    thread.join(timeout=5)
    assert not thread.is_alive(), "thread did not finish in time"
    if "exc" in error:
        raise error["exc"]
    return result["scope"]


def child_process():
    return None


def start_fork_process_after_thread():
    if not hasattr(os, "fork"):
        return

    import_in_thread("multiprocessing.connection")

    ctx = multiprocessing.get_context("fork")
    process = ctx.Process(target=child_process)
    process.start()
    process.join(timeout=10)
    assert process.exitcode == 0, process.exitcode


def thread_join_ordering():
    output = []

    def thread_function(name):
        output.append((name, 0))
        time.sleep(2.0)
        output.append((name, 1))

    output.append((0, 0))
    x = threading.Thread(target=thread_function, args=(1,))
    output.append((0, 1))
    x.start()
    output.append((0, 2))
    x.join()
    output.append((0, 3))

    assert len(output) == 6, output
    # CPython has [(1, 0), (0, 2)] for the middle 2, but we have [(0, 2), (1, 0)]
    # TODO: maybe fix this, if it turns out to be a problem?
    # assert output == [(0, 0), (0, 1), (1, 0), (0, 2), (1, 1), (0, 3)]


def thread_exit_without_join():
    # Regression for https://github.com/RustPython/RustPython/issues/7813:
    # a thread started without ``.join()`` must exit cleanly even when the
    # captured target callable drops during teardown (which can fire
    # weakref callbacks that re-enter the VM).
    output = []

    def runner():
        output.append("runner done")

    threading.Thread(target=runner).start()
    time.sleep(1)
    output.append("main done")
    assert "runner done" in output, output
    assert "main done" in output, output


def dict_removal_while_compacting():
    # Reinserting a deleted key compacts the dict. A removal in another thread
    # must not take the key that compaction moved to the slots it looked up.
    class Key:
        def __hash__(self):
            return 1

    first, a, b = Key(), Key(), Key()
    d = {first: "first", a: "a", b: "b"}
    del d[first]
    barrier = threading.Barrier(2)
    errors = []
    finished = []

    def churn(key, value):
        barrier.wait()
        for _ in range(200_000):
            if (removed := d.pop(key, None)) != value:
                errors.append((value, removed))
                return
            d[key] = value
        finished.append(value)

    threads = [
        threading.Thread(target=churn, args=args) for args in ((a, "a"), (b, "b"))
    ]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert not errors, errors
    assert sorted(finished) == ["a", "b"]
    assert sorted(d.values()) == ["a", "b"]


thread_join_ordering()
thread_exit_without_join()
# WASI has no real threads: each one runs to its end inside start(), so the first
# would wait at the barrier forever.
if sys.platform != "wasi":
    for _ in range(3):
        dict_removal_while_compacting()

import_in_thread("functools")
import_in_thread("tempfile")
import_in_thread("multiprocessing.connection")
start_fork_process_after_thread()

scope = run_exec("import functools")
assert scope["functools"].__name__ == "functools"

scope = run_exec("from collections import namedtuple")
assert scope["namedtuple"].__name__ == "namedtuple"

scope = run_exec("module = __import__('multiprocessing.connection', fromlist=['*'])")
assert scope["module"].__name__ == "multiprocessing.connection"


class LocalWithProperty(threading.local):
    def __init__(self, value):
        self.name = value

    @property
    def name(self):
        return self._name

    @name.setter
    def name(self, value):
        self._name = value


local_with_property = LocalWithProperty("main")
assert local_with_property.name == "main"
assert "name" not in local_with_property.__dict__
assert local_with_property.__dict__["_name"] == "main"

local_property_results = []
local_property_thread = threading.Thread(
    target=lambda: local_property_results.append(local_with_property.name)
)
local_property_thread.start()
local_property_thread.join()
assert local_property_results == ["main"]


if hasattr(signal, "setitimer"):
    # A signal handler runs while join() waits, and its exception ends the wait.
    def interrupt(signum, frame):
        assert waiting_thread.is_alive()
        raise KeyboardInterrupt

    release_waiting_thread = threading.Event()
    waiting_thread = threading.Thread(target=release_waiting_thread.wait, args=(30,))
    waiting_thread.start()
    previous_handler = signal.signal(signal.SIGALRM, interrupt)
    try:
        for join_timeout in (None, 30):
            signal.setitimer(signal.ITIMER_REAL, 0.1)
            with assert_raises(KeyboardInterrupt):
                waiting_thread.join(join_timeout)
            assert waiting_thread.is_alive()
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous_handler)
        release_waiting_thread.set()
        waiting_thread.join()
