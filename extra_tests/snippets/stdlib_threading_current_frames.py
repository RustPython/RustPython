"""Take sys._current_frames() while other threads are running Python.

The frame each thread is executing is published for cross-thread readers, and
_current_frames() takes a reference to it with the world stopped. A reader that
disagrees with the publisher about what the published pointer addresses reads
and reference-counts the wrong memory, which corrupts a neighbouring object
rather than failing at the read: the damage surfaces later, in the thread that
owns it, as a crash or a wedge.

Workers therefore run ordinary Python calls (which publish a frame) in a tight
loop while the main thread hammers _current_frames().
"""

import gc
import sys
import threading
import time
import weakref

DURATION = 1.5


def leaf():
    return sum(range(8))


def nest(n):
    if n:
        return nest(n - 1)
    return leaf()


def worker(stop):
    while not stop.is_set():
        nest(16)


def frames_are_sane(frames):
    # Every key is a thread id, every value a frame of this process.
    for tid, frame in frames.items():
        assert isinstance(tid, int), tid
        assert tid > 0, tid
        assert type(frame).__name__ == "frame", frame
        assert isinstance(frame.f_lineno, int), frame
        assert isinstance(frame.f_code.co_name, str), frame


# The main thread sees itself where it stands.
me = sys._current_frames()[threading.get_ident()]
assert me is sys._getframe(), me

stop = threading.Event()
threads = [threading.Thread(target=worker, args=(stop,)) for _ in range(4)]
for t in threads:
    t.start()

deadline = time.time() + DURATION
calls = 0
while time.time() < deadline:
    frames_are_sane(sys._current_frames())
    calls += 1
stop.set()
for t in threads:
    t.join()

assert calls > 0, calls


# A thread parked in a call the main thread can name is reported inside it,
# with its callers reachable through f_back.
entered = threading.Event()
leave = threading.Event()
seen = []


def g456():
    seen.append(threading.get_ident())
    entered.set()
    leave.wait()


def f123():
    g456()


t = threading.Thread(target=f123)
t.start()
entered.wait()
try:
    chain = []
    frame = sys._current_frames()[seen[0]]
    while frame is not None:
        chain.append(frame.f_code.co_name)
        frame = frame.f_back
    assert "g456" in chain, chain
    assert "f123" in chain, chain
    assert chain.index("g456") < chain.index("f123"), chain
finally:
    leave.set()
    t.join()


def release_deep_snapshot():
    # Detached snapshots can own a deep chain of untracked frames. Releasing
    # one on a small native stack must not recurse through the entire chain.
    depth = 5000
    ready = threading.Event()
    release = threading.Event()
    disposed = threading.Event()

    def recurse(n):
        if n:
            recurse(n - 1)
        else:
            ready.set()
            release.wait()

    def inspect():
        frame = sys._current_frames()[worker.ident]
        del frame
        disposed.set()

    old_limit = sys.getrecursionlimit()
    old_stack = threading.stack_size()
    worker = threading.Thread(target=recurse, args=(depth,), daemon=True)
    try:
        sys.setrecursionlimit(depth + 100)
        worker.start()
        assert ready.wait(30), "worker did not reach the bottom of its stack"
        threading.stack_size(256 * 1024)
        observer = threading.Thread(target=inspect, daemon=True)
        observer.start()
        observer.join(30)
        assert not observer.is_alive(), "snapshot disposal did not finish"
        assert disposed.is_set(), "snapshot disposal failed"
    finally:
        threading.stack_size(old_stack)
        release.set()
        worker.join(30)
        sys.setrecursionlimit(old_limit)
    assert not worker.is_alive(), "worker did not finish"


release_deep_snapshot()


# Module and class code has fast locals only while an inlined comprehension
# runs. Before and after it, `f_locals` is the namespace.
def foreign_locals(source, name):
    ready = threading.Event()
    hold = threading.Event()
    namespace = {"ready": ready, "hold": hold}
    t = threading.Thread(target=exec, args=(source, namespace))
    t.start()
    try:
        assert ready.wait(30), "worker did not start"
        f = sys._current_frames()[t.ident]
        while f.f_code.co_name != name:
            f = f.f_back
        found = f.f_locals
        return found, dict(found), namespace
    finally:
        hold.set()
        t.join(30)
        assert not t.is_alive(), "worker did not finish"


found, values, namespace = foreign_locals(
    "y = [i for i in range(3)]\nready.set()\nhold.wait(30)\n", "<module>"
)
assert found is namespace, found
assert values["y"] == [0, 1, 2], values

_, values, _ = foreign_locals(
    "class C:\n    y = [i for i in range(3)]\n    ready.set()\n    hold.wait(30)\n",
    "C",
)
assert values["y"] == [0, 1, 2], values

_, values, _ = foreign_locals(
    "y = [(i, ready.set(), hold.wait(30)) for i in (7,)]\n", "<module>"
)
assert values["i"] == 7, values


# A frame taken for another still-running thread follows that thread's
# position, and is the same object the owner gets from sys._getframe().
step = threading.Event()
go = threading.Event()
done = threading.Event()
owned = []


def worker_live_lineno():
    owned.append(sys._getframe())
    step.set()
    go.wait()
    done.set()
    time.sleep(0.5)


t = threading.Thread(target=worker_live_lineno)
t.start()
step.wait()
time.sleep(0.1)
f = sys._current_frames()[t.ident]
while f.f_code.co_name != "worker_live_lineno":
    f = f.f_back
assert f is owned[0], (f, owned[0])
l1 = f.f_lineno
go.set()
done.wait()
time.sleep(0.1)
l2 = f.f_lineno
assert l1 != l2, (l1, l2)
t.join()


# A still-running thread's frame reports its fast locals to another thread.
ready = threading.Event()
hold = threading.Event()


def worker_locals():
    secret = 123
    ready.set()
    hold.wait()


t = threading.Thread(target=worker_locals)
t.start()
ready.wait()
time.sleep(0.05)
f = sys._current_frames()[t.ident]
while f.f_code.co_name != "worker_locals":
    f = f.f_back
assert f.f_locals.get("secret") == 123, f.f_locals
hold.set()
t.join()


# Looking at a running generator from another thread must not tie the
# generator to the caller it had at that moment.
class Token:
    pass


def paused_generator():
    ready.set()
    hold.wait(30)
    yield
    yield


def resume_once():
    token = Token()
    tokens.append(weakref.ref(token))
    generator = paused_generator()
    generators.append(generator)
    next(generator)


ready = threading.Event()
hold = threading.Event()
tokens = []
generators = []
t = threading.Thread(target=resume_once)
t.start()
try:
    assert ready.wait(30), "generator did not start"
    f = sys._current_frames()[t.ident]
    while f.f_code.co_name != "paused_generator":
        f = f.f_back
    assert f.f_back.f_code.co_name == "resume_once", f.f_back
finally:
    hold.set()
    t.join(30)
assert not t.is_alive(), "generator did not suspend"
assert f is generators[0].gi_frame
assert f.f_back is None, f.f_back
gc.collect()
assert tokens[0]() is None, "a suspended generator kept its old caller alive"

print("ok")
