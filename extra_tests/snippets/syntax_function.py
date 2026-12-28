from testutils import assert_raises

def no_args():
    pass

no_args()

assert_raises(TypeError, no_args, 'one_arg', _msg='1 arg to no_args')
assert_raises(TypeError, no_args, kw='should fail', _msg='kwarg to no_args')


def one_arg(arg):
    return arg

one_arg('one_arg')
assert "arg" == one_arg(arg="arg")

assert_raises(TypeError, one_arg, _msg='no args to one_arg')
assert_raises(TypeError,
              lambda: one_arg(wrong_arg='wont work'),
              'incorrect kwarg to one_arg')
assert_raises(TypeError,
              lambda: one_arg('one_arg', 'two_arg'),
              'two args to one_arg')
assert_raises(TypeError,
              lambda: one_arg('one_arg', extra_arg='wont work'),
              'no TypeError raised: extra kwarg to one_arg')

assert_raises(TypeError,
              lambda: one_arg('one_arg', arg='duplicate'),
              'same pos and kwarg to one_arg')


def one_default_arg(arg="default"):
    return arg

assert 'default' == one_default_arg()
assert 'arg' == one_default_arg('arg')
assert 'kwarg' == one_default_arg(arg='kwarg')

assert_raises(TypeError,
              lambda: one_default_arg('one_arg', 'two_arg'),
              'two args to one_default_arg')


def one_normal_one_default_arg(pos, arg="default"):
    return pos, arg

assert ('arg', 'default') == one_normal_one_default_arg('arg')
assert ('arg', 'arg2') == one_normal_one_default_arg('arg', 'arg2')

assert_raises(TypeError,
              lambda: one_normal_one_default_arg(),
              'no args to one_normal_one_default_arg')

assert_raises(TypeError,
              lambda: one_normal_one_default_arg('one', 'two', 'three'),
              'three args to one_normal_one_default_arg')


def two_pos(a, b):
    return (a, b)

assert ('a', 'b') == two_pos('a', 'b')
assert ('a', 'b') == two_pos(b='b', a='a')


def kwargs_are_variable(x=[]):
    x.append(1)
    return x

assert [1] == kwargs_are_variable()
assert [1, 1] == kwargs_are_variable()


# Direct constructor calls must retain original argument owners during errors.
# Eager conversion of a later argument must not finalize earlier arguments
# before formatting its error. Do not assert the later cleanup order: that
# order differs between CPython versions.
def check_function_constructor_error_owners():
    import types

    class BadGlobals:
        pass

    class CodeConstant:
        def __del__(self):
            BadGlobals.__name__ = "FinalizedGlobals"

    try:
        types.FunctionType.__new__(
            types.FunctionType,
            (lambda: None).__code__.replace(co_consts=(CodeConstant(),)),
            BadGlobals(),
        )
    except TypeError as exc:
        assert str(exc) == (
            "function() argument 'globals' must be dict, not BadGlobals"
        ), str(exc)
    else:
        assert False, "invalid globals accepted"


check_function_constructor_error_owners()


def check_prepared_call_monitoring_unwind():
    import dis
    import sys

    def leaf(exc):
        if exc is not None:
            raise exc
        return 42

    def middle(exc):
        return leaf(exc)

    def outer(exc):
        try:
            return middle(exc)
        except ValueError:
            return 0

    for _ in range(100):
        assert outer(None) == 42

    def call_event_offset(func):
        return next(
            op.offset - 2 for op in dis.get_instructions(func) if op.opname == "CALL"
        )

    leaf_offset = next(
        op.offset for op in dis.get_instructions(leaf) if op.opname == "RAISE_VARARGS"
    )
    events = []
    failure = ValueError("prepared call")
    monitored = {leaf.__code__, middle.__code__, outer.__code__}
    monitor = sys.monitoring
    tool = 3

    def record(kind):
        def callback(code, offset, exc):
            if code in monitored:
                assert exc is failure
                events.append((kind, code.co_name, offset))

        return callback

    expected = [
        ("raise", "leaf", leaf_offset),
        ("unwind", "leaf", leaf_offset),
        ("raise", "middle", call_event_offset(middle)),
        ("unwind", "middle", call_event_offset(middle)),
        ("raise", "outer", call_event_offset(outer)),
    ]

    monitor.use_tool_id(tool, "prepared call unwind")
    try:
        monitor.register_callback(tool, monitor.events.RAISE, record("raise"))
        monitor.register_callback(tool, monitor.events.PY_UNWIND, record("unwind"))
        monitor.set_events(tool, monitor.events.RAISE | monitor.events.PY_UNWIND)
        assert outer(failure) == 0
        assert events == expected, events

        # Invalidate the warm call target without changing the executed body.
        leaf.__code__ = leaf.__code__.replace()
        monitored.add(leaf.__code__)
        events.clear()
        assert outer(failure) == 0
        assert events == expected, events
    finally:
        monitor.set_events(tool, 0)
        monitor.register_callback(tool, monitor.events.RAISE, None)
        monitor.register_callback(tool, monitor.events.PY_UNWIND, None)
        monitor.free_tool_id(tool)


check_prepared_call_monitoring_unwind()


# A monitoring callback that cannot take its arguments fails before any Python
# frame runs. Its error still has the exception being handled as its context.
def check_monitoring_callback_error_context():
    import sys

    monitor = sys.monitoring
    tool = 3

    def leaf(exc):
        if exc is not None:
            raise exc

    def caller(exc):
        try:
            try:
                raise KeyError
            except KeyError:
                leaf(exc)
        except (TypeError, ValueError, RuntimeError, ExceptionGroup) as error:
            return error

    def broken():
        pass

    def clear_context(code, offset, exc):
        monitor.register_callback(tool, event, None)
        try:
            raise RuntimeError
        except RuntimeError as error:
            error.__traceback__ = error.__context__ = None
            raise

    # `except*` raises a new group with the attributes of the original.
    def clear_group_context(code, offset, exc):
        monitor.register_callback(tool, event, None)
        try:
            try:
                raise ExceptionGroup("", [RuntimeError(), OSError()])
            except ExceptionGroup as error:
                error.__traceback__ = error.__context__ = None
                raise
        except* OSError:
            pass

    # `except*` wraps a new error and an unhandled part in a new group, which
    # has no context.
    def raise_new_group(code, offset, exc):
        monitor.register_callback(tool, event, None)
        try:
            raise ExceptionGroup("", [ValueError(), OSError()])
        except* ValueError:
            raise RuntimeError

    # Only the event of the suspended caller reaches the failing callback.
    def after_leaf(failing):
        def callback(code, offset, exc):
            if code is leaf.__code__:
                monitor.register_callback(tool, event, failing)

        return callback

    for _ in range(100):
        assert caller(None) is None

    monitor.use_tool_id(tool, "callback error context")
    try:
        for event, callback, error_type, context_type in (
            (monitor.events.RAISE, after_leaf(broken), TypeError, KeyError),
            (monitor.events.PY_UNWIND, broken, TypeError, KeyError),
            (monitor.events.PY_UNWIND, len, TypeError, KeyError),
            # A context that the callback dropped stays dropped.
            (
                monitor.events.RAISE,
                after_leaf(clear_context),
                RuntimeError,
                type(None),
            ),
            (
                monitor.events.RAISE,
                after_leaf(raise_new_group),
                ExceptionGroup,
                type(None),
            ),
            (
                monitor.events.RAISE,
                after_leaf(clear_group_context),
                ExceptionGroup,
                type(None),
            ),
            (monitor.events.PY_UNWIND, clear_context, RuntimeError, type(None)),
        ):
            monitor.register_callback(tool, event, callback)
            monitor.set_events(tool, event)
            try:
                error = caller(ValueError())
            finally:
                monitor.set_events(tool, 0)
                monitor.register_callback(tool, event, None)
            assert type(error) is error_type, (event, callback, error)
            assert type(error.__context__) is context_type, (
                event,
                callback,
                error.__context__,
            )
    finally:
        monitor.free_tool_id(tool)


check_monitoring_callback_error_context()


# Looking up a keyword-only default can run Python code. Its error keeps the
# context it was raised with.
def check_kwdefaults_lookup_error_context():
    class Key(str):
        __hash__ = str.__hash__

        def __eq__(self, other):
            try:
                raise ValueError
            except ValueError:
                raise RuntimeError

    def func(*, key):
        pass

    func.__kwdefaults__ = {Key("key"): 1}
    try:
        try:
            raise KeyError
        except KeyError:
            func()
    except RuntimeError as error:
        assert type(error.__context__) is ValueError, error.__context__
        assert type(error.__context__.__context__) is KeyError
    else:
        assert False, "RuntimeError not raised"


check_kwdefaults_lookup_error_context()


def check_trampoline_tracer_cleanup():
    import sys

    events = []

    def tracer(frame, event, arg):
        if frame.f_code is caller.__code__ and event == "exception":
            events.append(("trace", type(arg[1]).__name__))
            raise LookupError("tracer failure")
        return tracer

    def leaf(fail):
        if fail:
            sys.settrace(tracer)
            sys._getframe(1).f_trace = tracer
            raise ValueError("callee failure")
        return 1

    def caller(fail):
        try:
            return leaf(fail)
        except LookupError as exc:
            events.append(("caught", str(exc)))
            return 2
        finally:
            if fail:
                events.append(("finally", None))

    for _ in range(1000):
        assert next(map(caller, (False,))) == 1
    try:
        assert next(map(caller, (True,))) == 2
    finally:
        sys.settrace(None)
    assert events == [
        ("trace", "ValueError"),
        ("caught", "tracer failure"),
        ("finally", None),
    ], events


check_trampoline_tracer_cleanup()


# A call site specialized for one closure also runs later closures of the same
# code, and methods bound to them, without using the native stack.
def check_deep_calls_through_new_closures():
    import sys
    import threading
    import types

    def make_function():
        def walk(depth, func):
            return depth and 1 + func(depth - 1, func)

        return walk

    def make_method():
        def walk(self, depth, func):
            return depth and 1 + func(depth - 1, func)

        return types.MethodType(walk, "self")

    if sys.platform == "wasi":
        return  # no threads

    depth = sys.getrecursionlimit() - 100
    results = []

    def run():
        for make in (make_function, make_method):
            first = make()
            for _ in range(100):
                first(3, first)
            second = make()
            try:
                results.append(second(depth, second))
            except RecursionError as exc:
                results.append(exc)

    old_size = threading.stack_size(1024 * 1024)
    try:
        thread = threading.Thread(target=run)
        thread.start()
        thread.join()
    finally:
        threading.stack_size(old_size)
    assert results == [depth, depth], results


check_deep_calls_through_new_closures()


# While a callee runs, `f_lasti` of its caller names the CALL.
def check_caller_lasti_during_call():
    import dis
    import sys

    def observe(fail):
        lasti = sys._getframe(2).f_lasti
        if fail:
            raise ValueError(lasti)
        return lasti

    def make_function():
        def callee(fail):
            return observe(fail)

        return callee

    def make_method():
        class Owner:
            def method(self, fail):
                return observe(fail)

        return Owner().method

    def caller(func, fail):
        return func(fail)

    (call,) = [i.offset for i in dis.get_instructions(caller) if i.opname == "CALL"]
    for make in (make_function, make_method):
        warm = make()
        assert {caller(warm, False) for _ in range(100)} == {call}
        for func in (warm, make()):
            assert caller(func, False) == call
            try:
                caller(func, True)
            except ValueError as exc:
                assert exc.args == (call,)
                assert exc.__traceback__.tb_next.tb_frame.f_lasti == call
            else:
                assert False, "ValueError expected"


check_caller_lasti_during_call()


# A running frame keeps its code when `__code__` is assigned.
def check_code_assignment_during_call():
    import gc
    import sys
    import types
    import weakref

    # Compiled one by one, so that only the function owns the code it runs.
    def new_code(tag):
        source = f"""
def target(arg):
    values = [arg]
    swap()
    for i in range({tag}):
        values.append(i)
    return {tag}, len(values)
"""
        module = compile(source, "<target>", "exec")
        return next(c for c in module.co_consts if isinstance(c, types.CodeType))

    def swap():
        if pending:
            target.__code__ = pending.pop()

    def call(count):
        return [target(None) for _ in range(count)]

    pending = []
    target = types.FunctionType(new_code(1000), {"swap": swap})
    call(100)
    for tags in (range(30), range(30)):
        pending = [new_code(tag) for tag in tags]
        results = call(40)
        for (tag, length), after in zip(results[1:], [*reversed(tags), *[0] * 10]):
            assert (tag, length) == (after, after + 1), results
        assert results[0][1] == results[0][0] + 1, results

    # A replaced code goes away once nothing runs it.
    replaced = []
    for tag in range(100):
        code = new_code(tag)
        replaced.append(weakref.ref(code))
        target.__code__ = code
        del code
        assert call(3) == [(tag, tag + 1)] * 3
    gc.collect()
    assert sum(ref() is not None for ref in replaced) == 1

    # A running call holds on to its code once, however often it is replaced.
    def swap():
        for _ in range(100):
            target.__code__ = second
            target.__code__ = first
        counts.append(sys.getrefcount(first))

    first, second = new_code(1), new_code(2)
    target = types.FunctionType(first, {"swap": swap})
    counts = [sys.getrefcount(first)]
    assert call(3) == [(1, 2)] * 3
    assert max(counts) < counts[0] + 10, counts


def check_code_assignment_while_preparing_call():
    import types

    def new_code(tag, parameters="arg"):
        source = f"""
def target({parameters}):
    value = {chr(ord("a") + tag % 26) * 300!r}
    values = [value] * 3
    return value, len(values)
"""
        module = compile(source, "<target>", "exec")
        return next(c for c in module.co_consts if isinstance(c, types.CodeType))

    def check(parameters, call):
        replaced = 0

        def replace():
            nonlocal replaced
            replaced += 1
            target.__code__ = new_code(replaced, parameters)
            [bytes(size) for size in range(100, 2000, 100)]

        class Finalized:
            def __del__(self):
                replace()

        target = types.FunctionType(new_code(0, parameters), {})
        for _ in range(100):
            value, length = call(target, Finalized)
            assert (len(value), len(set(value)), length) == (300, 1, 3)
        assert replaced

    def after_exception(target, Finalized):
        def fail():
            local = Finalized()
            raise ValueError

        try:
            fail()
        except ValueError:
            pass
        return target(1)

    check("arg", after_exception)
    check("arg", lambda target, Finalized: target(Finalized()))
    check("a, b", lambda target, Finalized: target(b=Finalized(), a=1))
    check("a, *, b", lambda target, Finalized: target(1, b=Finalized()))
    check("**kwargs", lambda target, Finalized: target(b=Finalized()))


def check_exception_released_after_handler():
    events = []

    class Finalized:
        def __del__(self):
            events.append("finalized")

    def fail():
        local = Finalized()
        raise ValueError

    def handle():
        try:
            fail()
        except ValueError:
            pass
        events.append("handled")

    for _ in range(100):
        handle()
    assert events == ["finalized", "handled"] * 100, events[:4]


check_code_assignment_during_call()
check_code_assignment_while_preparing_call()
check_exception_released_after_handler()
