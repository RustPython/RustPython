import sys

value = 189
locals_dict = sys._getframe().f_locals
assert locals_dict["value"] == 189
foo = "bar"
assert locals_dict["foo"] == foo


def test_function():
    x = 17
    assert sys._getframe().f_locals is not locals_dict
    assert sys._getframe().f_locals["x"] == 17
    assert sys._getframe(1).f_locals["foo"] == "bar"


test_function()


class TestClass:
    def __init__(self):
        assert sys._getframe().f_locals["self"] == self


TestClass()


# A frame entered from a generator expression's eager iterator prefix sees
# the creating function as its caller.
iterator_frames = []


class Iterable:
    def __iter__(self):
        iterator_frames.append((sys._getframe(), sys._getframe(1)))
        return iter([7])


def create():
    return (value for value in Iterable())


generator = create()
frame, caller = iterator_frames[0]
assert caller.f_code.co_name == "create"
assert frame.f_back is caller
assert generator.gi_frame.f_back is None
assert list(generator) == [7]


def walk_frame_names(fr):
    names = []
    while fr is not None:
        names.append(fr.f_code.co_name)
        fr = fr.f_back
    return names


def module_level_one():
    return sys._getframe()


def module_level_two():
    return module_level_one()


assert walk_frame_names(module_level_one()) == ["module_level_one", "<module>"]
assert walk_frame_names(module_level_two()) == [
    "module_level_one",
    "module_level_two",
    "<module>",
]
# Specialized CALL uses the trampoline; the module frame must still appear.
assert walk_frame_names(module_level_one()) == ["module_level_one", "<module>"]
assert walk_frame_names(module_level_two()) == [
    "module_level_one",
    "module_level_two",
    "<module>",
]

_mod_fr = module_level_one()
_mod_me = sys._getframe()
assert _mod_fr.f_back is _mod_me
assert _mod_fr.f_back.f_lineno == _mod_me.f_lineno
_mod_x = 1
assert _mod_fr.f_back.f_lineno == sys._getframe().f_lineno


def identity_func_caller():
    fr = module_level_one()
    me = sys._getframe()
    assert fr.f_back is me
    assert fr.f_back.f_lineno == me.f_lineno
    y = 1
    assert fr.f_back.f_lineno == sys._getframe().f_lineno
    fr.f_back.f_locals


identity_func_caller()

_ident_ns = {}
exec(
    """
import sys
def f():
    return sys._getframe()
fr = f()
me = sys._getframe()
same = fr.f_back is me
lineno_eq = fr.f_back.f_lineno == me.f_lineno
x = 1
live_pair = fr.f_back.f_lineno, sys._getframe().f_lineno
""",
    _ident_ns,
)
assert _ident_ns["same"]
assert _ident_ns["lineno_eq"]
assert _ident_ns["live_pair"][0] == _ident_ns["live_pair"][1]

exec_ns = {}
exec(
    "def f():\n"
    "    return __import__('sys')._getframe()\n"
    "def g():\n"
    "    return f()\n"
    "one = f()\n"
    "two = g()\n",
    exec_ns,
)
assert walk_frame_names(exec_ns["one"]) == ["f", "<module>", "<module>"]
assert walk_frame_names(exec_ns["two"]) == ["f", "g", "<module>", "<module>"]

eval_frame = eval("(lambda: __import__('sys')._getframe())()")
assert walk_frame_names(eval_frame) == ["<lambda>", "<module>", "<module>"]

import importlib.util
import os
import tempfile

_src = "def f():\n    return __import__('sys')._getframe()\nfr = f()\n"
_fd, _path = tempfile.mkstemp(suffix=".py")
try:
    os.write(_fd, _src.encode())
    os.close(_fd)
    _fd = None
    _spec = importlib.util.spec_from_file_location("stdlib_sys_getframe_mod", _path)
    _mod = importlib.util.module_from_spec(_spec)
    _spec.loader.exec_module(_mod)
    _import_names = walk_frame_names(_mod.fr)
    assert _import_names[0] == "f"
    assert _import_names[1] == "<module>"
finally:
    if _fd is not None:
        os.close(_fd)
    os.remove(_path)


# Enabling a profiler inside an initially untraced exact call must still
# deliver the exceptional return. Exercise both a native caller (map) and
# a warmed Python call site.
def check_late_profile_unwind(call):
    events = []

    def profiler(frame, event, arg):
        if frame.f_code is callback.__code__:
            events.append((event, arg))

    def callback(enabled):
        if enabled:
            sys.setprofile(profiler)
            raise ValueError
        return 42

    for _ in range(64):
        assert call(callback, False) == 42
    try:
        call(callback, True)
    except ValueError:
        pass
    else:
        raise AssertionError("callback did not raise")
    finally:
        sys.setprofile(None)
    assert events == [("return", None)], events


def call_exact(callback, enabled):
    return callback(enabled)


check_late_profile_unwind(lambda callback, enabled: next(map(callback, (enabled,))))
check_late_profile_unwind(call_exact)


# After specialization the traceback should identify CALL, not its caches.
def check_call_traceback_offset():
    import dis

    def forward(callback, should_raise):
        return callback(should_raise)

    def make_callback():
        def callback(should_raise):
            if should_raise:
                raise ValueError
            return 42

        return callback

    first = make_callback()
    for _ in range(64):
        assert forward(first, False) == 42
    # Cover both the cached function and another closure using the same code.
    for callback in (first, make_callback()):
        try:
            forward(callback, True)
        except ValueError as exc:
            caller = exc.__traceback__.tb_next
            assert caller.tb_frame.f_code is forward.__code__
            offset = next(
                i.offset for i in dis.get_instructions(forward) if i.opname == "CALL"
            )
            assert caller.tb_lasti == offset, (caller.tb_lasti, offset)
        else:
            raise AssertionError("callback did not raise")


check_call_traceback_offset()
