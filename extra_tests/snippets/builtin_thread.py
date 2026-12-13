import _thread
import contextvars

assert _thread.TIMEOUT_MAX in [9223372036.0, 4294967.0]

from testutils import assert_raises

# Reentrant calls must validate arguments before incrementing the count.
for error, kwargs in (
    (ValueError, {"blocking": False, "timeout": 1}),
    (ValueError, {"timeout": -2}),
    (OverflowError, {"timeout": _thread.TIMEOUT_MAX + 1}),
    (OverflowError, {"blocking": False, "timeout": 2**63 / 1e9}),
    (OverflowError, {"blocking": False, "timeout": -9_223_372_037}),
    (OverflowError, {"timeout": -9_223_372_037}),
    (OverflowError, {"blocking": False, "timeout": float("inf")}),
    (OverflowError, {"timeout": float("inf")}),
    (OverflowError, {"blocking": False, "timeout": float("-inf")}),
    (OverflowError, {"timeout": float("-inf")}),
    (ValueError, {"timeout": -(2**63) / 1e9}),
    (ValueError, {"blocking": False, "timeout": 4_294_968}),
    (ValueError, {"timeout": -4_294_968}),
):
    lock = _thread.RLock()
    assert lock.acquire()
    try:
        with assert_raises(error):
            lock.acquire(**kwargs)
        assert lock._recursion_count() == 1
    finally:
        while lock._is_owned():
            lock.release()

with assert_raises(OverflowError):
    _thread.stack_size(2**64)
with assert_raises(OverflowError):
    _thread.stack_size(2**63)
with assert_raises(OverflowError):
    _thread.stack_size(-(2**63) - 1)
assert _thread.stack_size() == 0

# CPython stops counting the worker after releasing its callable and before
# clearing thread state. A callback on the callable itself isn't a wait for
# this transition; observe the count in the two thread-state finalizers.


def check_count_during_thread_state_cleanup(*, joinable, system_exit):
    original_count = _thread._count()
    local = _thread._local()
    var = contextvars.ContextVar("worker_value")
    finalized = _thread.allocate_lock()
    finalized.acquire()
    counts = {}

    class RecordCount:
        def __init__(self, name):
            self.name = name

        def __del__(self):
            counts[self.name] = _thread._count() - original_count
            if "local" in counts and "context" in counts:
                finalized.release()

    def worker():
        counts["running"] = _thread._count() - original_count
        local.value = RecordCount("local")
        var.set(RecordCount("context"))
        if system_exit:
            raise SystemExit

    if joinable:
        handle = _thread.start_joinable_thread(worker)
        handle.join(5)
        assert handle.is_done()
    else:
        _thread.start_new_thread(worker, ())

    assert finalized.acquire(timeout=5), counts
    assert counts == {"running": 1, "local": 0, "context": 0}, counts
    assert _thread._count() == original_count


for joinable in (False, True):
    for system_exit in (False, True):
        check_count_during_thread_state_cleanup(
            joinable=joinable, system_exit=system_exit
        )
