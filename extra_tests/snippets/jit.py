import sys


def foo():
    a = 5
    return 10 + a


def bar():
    a = 1e6
    return a / 5.0


def baz(a: int, b: int):
    return a + b + 12


def tests():
    assert foo() == 15
    assert bar() == 2e5
    assert baz(17, 20) == 49
    assert baz(17, 22.5) == 51.5


tests()

if hasattr(foo, "__jit__"):
    print("Has jit")
    foo.__jit__()
    bar.__jit__()
    baz.__jit__()
    tests()


# Code that the compiled version can't finish continues in the interpreter
# where it stopped, so the results have to be the same as without the JIT.

MAX = 2**63 - 1


def add(a: int, b: int):
    return a + b


def sub(a: int, b: int):
    return a - b


def mul(a: int, b: int):
    return a * b


def neg(a: int):
    return -a


def div(a: int, b: int):
    return a / b


def shift(a: int, b: int):
    return a >> b


def operands_below(a: int, b: int):
    return a - (b + a * 2)


def in_loop(a: int, n: int):
    i = 0
    while i < n:
        a = a * 3
        if i > 2:
            late = a + i
            a = late - 1
        i = i + 1
    return a


def catches(a: int, b: int):
    try:
        x = a / b
    except:
        x = -1.0
    return x


def factorial(n: int) -> int:
    if n < 2:
        return 1
    return n * factorial(n - 1)


def small_result(n: int, a: int) -> int:
    if n == 0:
        x = a * 4
        return x // a
    return small_result(n - 1, a) + 1


def two_calls(n: int, a: int) -> int:
    if n < 2:
        return a + n
    return two_calls(n - 1, a) + two_calls(n - 2, a) - a


def nested_call(n: int) -> int:
    if n > 1000:
        return n * 1099511627776
    if n > 100:
        return n * 1000
    return nested_call(nested_call(n + 50))


def raises(n: int, d: int) -> float:
    if n == 0:
        return 1 / d
    return raises(n - 1, d) + 1.0


def catches_from_callee(n: int, d: int) -> float:
    if n == 0:
        return 1 / d
    x = 0.0
    try:
        x = catches_from_callee(n - 1, d)
    except:
        x = 7.0
    return x + 1.0


def replacement(n: int) -> int:
    return 100


def replaces_code(n: int) -> int:
    if n > 0:
        return replaces_code(n - 1) + replaces_code(n - 1)
    x = 0.0
    try:
        x = 1 / n
    except:
        replaces_code.__code__ = replacement.__code__
        return 0
    return 1


def replaces_global(n: int) -> int:
    global replaces_global
    if n > 0:
        return replaces_global(n - 1) + replaces_global(n - 1)
    x = 0.0
    try:
        x = 1 / n
    except:
        replaces_global = replacement
        return 0
    return 1


# Calls of this are observed, from the start or from its handler on.
def observed(n: int, d: int) -> float:
    if n > 0:
        return observed(n - 1, d) + observed(n - 1, d)
    x = 0.0
    try:
        x = 1 / d
    except:
        in_handler()
    return x


# The events that `start` and `stop` turn on and off, while `observed` runs.
def events_of(start, stop, from_handler):
    global in_handler
    events = []

    def on_event(frame, event, arg):
        if frame.f_code is observed.__code__:
            events.append((event, frame.f_lineno))
        return on_event

    def on_monitoring_event(code, *args):
        if code is observed.__code__:
            events.append(args)

    callback = on_monitoring_event if start is start_monitoring else on_event
    in_handler = (lambda: start(callback)) if from_handler else (lambda: None)
    if not from_handler:
        start(callback)
    try:
        observed(2, 0)
    finally:
        stop(None)
    return events


def start_monitoring(callback):
    monitoring = sys.monitoring
    if monitoring.get_tool(monitoring.PROFILER_ID) is None:
        monitoring.use_tool_id(monitoring.PROFILER_ID, "jit test")
    events = monitoring.events.PY_START | monitoring.events.PY_RETURN
    for event in (monitoring.events.PY_START, monitoring.events.PY_RETURN):
        monitoring.register_callback(monitoring.PROFILER_ID, event, callback)
    monitoring.set_events(monitoring.PROFILER_ID, events)


def stop_monitoring(_):
    sys.monitoring.set_events(sys.monitoring.PROFILER_ID, 0)
    sys.monitoring.free_tool_id(sys.monitoring.PROFILER_ID)


# The type and value that a call returns, or the type, message and traceback entries
# of the exception it raises. Used to compare compiled calls with interpreted ones.
def outcome(func, args):
    try:
        result = func(*args)
    except Exception as exc:
        entries = []
        tb = exc.__traceback__.tb_next
        while tb is not None:
            entries.append((tb.tb_frame.f_code.co_name, tb.tb_lineno, tb.tb_lasti))
            tb = tb.tb_next
        return type(exc), str(exc), entries
    return type(result), result


bailouts = [
    (add, [(1, 2), (MAX, 1), (-MAX, -MAX)]),
    (sub, [(1, 2), (-MAX, 2)]),
    (mul, [(3, 4), (MAX, 2), (MAX, -1), (-MAX - 1, -1)]),
    (neg, [(1,), (-MAX - 1,)]),
    (div, [(1, 2), (1, 0)]),
    (shift, [(9, 1), (9, -1)]),
    (operands_below, [(1, 2), (MAX, 2), (2, MAX)]),
    (in_loop, [(1, 2), (1, 100), (MAX, 1)]),
    (catches, [(1, 2), (1, 0)]),
    (factorial, [(5,), (20,), (21,), (30,)]),
    (small_result, [(5, 3), (0, MAX), (1, MAX), (50, MAX)]),
    (two_calls, [(7, 1), (0, MAX), (7, MAX), (7, MAX - 3)]),
    (nested_call, [(0,), (99,), (2000,), (MAX,)]),
    (raises, [(3, 2), (0, 0), (1, 0), (3, 0)]),
    (catches_from_callee, [(3, 2), (0, 0), (1, 0), (3, 0)]),
]

if hasattr(add, "__jit__"):
    expected = [[outcome(func, args) for args in calls] for func, calls in bailouts]
    for func, _ in bailouts:
        func.__jit__()
    # Twice, to check that a bailout doesn't affect later calls.
    for _ in range(2):
        for (func, calls), results in zip(bailouts, expected):
            for args, result in zip(calls, results):
                assert outcome(func, args) == result, (func.__name__, args)

    # A callee that replaces the function's code after a bailout: its compiled
    # callers have to call the new code from then on.
    original = replaces_code.__code__
    for n, result in [(0, 0), (1, 100), (3, 300)]:
        for compiled in (False, True):
            replaces_code.__code__ = original
            if compiled:
                replaces_code.__jit__()
            assert replaces_code(n) == result, (n, compiled)

    # The same for a callee that lets the function's name refer to another function.
    original = replaces_global
    for compiled in (False, True):
        if compiled:
            original.__jit__()
        for n, result in [(0, 0), (1, 100), (3, 300)]:
            replaces_global = original
            assert original(n) == result, (n, compiled)

    # Profilers and tracers get the same events for compiled functions.
    observers = [
        (start, stop, from_handler)
        for start, stop in [
            (sys.setprofile, sys.setprofile),
            (sys.settrace, sys.settrace),
            (start_monitoring, stop_monitoring),
        ]
        for from_handler in (False, True)
    ]
    expected = [events_of(*observer) for observer in observers]
    assert all(expected)
    observed.__jit__()
    for observer, events in zip(observers, expected):
        assert events_of(*observer) == events, observer
