import os
import shutil
import subprocess
import sys
import tempfile
import warnings
from pathlib import Path

from testutils import assert_raises

print("python executable:", sys.executable)
print(sys.argv)
assert sys.argv[0].endswith(".py")

assert (
    sys.platform == "linux"
    or sys.platform == "darwin"
    or sys.platform == "win32"
    or sys.platform == "unknown"
)

if hasattr(sys, "_framework"):
    assert type(sys._framework) is str

assert isinstance(sys.builtin_module_names, tuple)
assert "sys" in sys.builtin_module_names

assert isinstance(sys.implementation.name, str)
assert isinstance(sys.implementation.cache_tag, str)

major, minor, micro = sys.version_info[:3]
assert (major, minor) == (3, 15)
assert sys.hexversion >> 8 == (major << 16) | (minor << 8) | micro
assert sys.version.startswith(f"{major}.{minor}.{micro}")
assert sys.implementation.cache_tag == (
    f"{sys.implementation.name}-{sys.version_info.major}{sys.version_info.minor}"
)

assert sys.getfilesystemencoding() == "utf-8"
assert sys.getfilesystemencodeerrors().startswith("surrogate")

assert sys.byteorder == "little" or sys.byteorder == "big"

assert isinstance(sys.flags, tuple)
assert type(sys.flags).__name__ == "flags"
assert type(sys.flags.optimize) is int
assert sys.flags[3] == sys.flags.optimize
assert sys.maxunicode == 1114111


# Tracing:

events = []


def trc(frame, event, arg):
    fn_name = frame.f_code.co_name
    events.append((fn_name, event, arg))
    print("trace event:", fn_name, event, arg)


def demo(x):
    if x > 0:
        demo(x - 1)


sys.settrace(trc)
demo(5)
sys.settrace(None)

assert ("demo", "call", None) in events

# The eager iterator prefix of a generator expression is not traced, but
# monitoring still reports the error it raises.


class GoodIterable:
    def __iter__(self):
        return iter([1])


class BadIterable:
    def __iter__(self):
        raise ValueError("eager iterator")


def create_genexpr(iterable):
    return (value for value in iterable)


events = []


def trc(frame, event, arg):
    if frame.f_code.co_name in ("create_genexpr", "<genexpr>", "__iter__"):
        events.append((frame.f_code.co_name, event))
    return trc


sys.settrace(trc)
try:
    create_genexpr(GoodIterable()).close()
    try:
        create_genexpr(BadIterable())
    except ValueError as error:
        tb_names = []
        tb = error.__traceback__
        while tb is not None:
            tb_names.append(tb.tb_frame.f_code.co_name)
            tb = tb.tb_next
    else:
        raise AssertionError("expected eager iterator error")
finally:
    sys.settrace(None)
assert events == [
    ("create_genexpr", "call"),
    ("create_genexpr", "line"),
    ("__iter__", "call"),
    ("__iter__", "line"),
    ("__iter__", "return"),
    ("create_genexpr", "return"),
    ("create_genexpr", "call"),
    ("create_genexpr", "line"),
    ("__iter__", "call"),
    ("__iter__", "line"),
    ("__iter__", "exception"),
    ("__iter__", "return"),
    ("create_genexpr", "exception"),
    ("create_genexpr", "return"),
    ("create_genexpr", "exception"),
    ("create_genexpr", "return"),
], events
assert tb_names == ["<module>", "create_genexpr", "__iter__"], tb_names

monitoring = sys.monitoring
event_names = ("PY_START", "PY_RESUME", "PY_UNWIND", "RAISE", "LINE", "INSTRUCTION")
records = []
monitoring.use_tool_id(2, "genexpr-prefix")
try:
    for name in event_names:

        def callback(code, *args, name=name):
            if code.co_name == "<genexpr>":
                records.append(name)

        monitoring.register_callback(2, getattr(monitoring.events, name), callback)
    monitoring.set_events(
        2, sum(getattr(monitoring.events, name) for name in event_names)
    )
    create_genexpr(GoodIterable()).close()
    assert records == [], records
    with assert_raises(ValueError):
        create_genexpr(BadIterable())
finally:
    monitoring.set_events(2, 0)
    monitoring.free_tool_id(2)
assert records == ["RAISE", "PY_UNWIND"], records


# Unlike starred calls, ordinary monitored calls expand a bound method before
# reporting the callable and first argument.
def test_monitored_bound_methods():
    from types import MethodType

    class Receiver:
        def method(self, x=1):
            if x < 0:
                raise ValueError("negative")
            return x

    class Callable:
        def __call__(self, receiver):
            assert receiver is instance
            return 1

    instance = Receiver()
    receiver = [1]
    bound = instance.method
    native = MethodType(len, receiver)
    wrapped = Callable()
    bound_callable = MethodType(wrapped, instance)

    cases = (
        (lambda: instance.method(1), Receiver.method, instance, ()),
        (lambda: bound(), Receiver.method, instance, ()),
        (lambda: bound(x=1), Receiver.method, instance, ()),
        (lambda: bound(-1), Receiver.method, instance, ()),
        (lambda: native(), len, receiver, ("C_RETURN",)),
        (lambda: native(1), len, receiver, ("C_RAISE",)),
        (lambda: bound_callable(), wrapped, instance, ("C_RETURN",)),
    )

    events = monitoring.events
    records = []
    monitoring.use_tool_id(2, "bound-method")
    try:
        for name in ("CALL", "C_RETURN", "C_RAISE"):

            def callback(code, offset, func, arg, name=name):
                records.append((name, func, arg))

            monitoring.register_callback(2, getattr(events, name), callback)

        for index, (invoke, func, arg, returns) in enumerate(cases):
            records.clear()
            monitoring.set_local_events(2, invoke.__code__, events.CALL)
            try:
                if index == 3:
                    with assert_raises(ValueError):
                        invoke()
                elif index == 5:
                    with assert_raises(TypeError):
                        invoke()
                else:
                    assert invoke() == 1
            finally:
                monitoring.set_local_events(2, invoke.__code__, 0)
            assert tuple(name for name, _, _ in records) == ("CALL", *returns), records
            assert all(f is func and a is arg for _, f, a in records), records
    finally:
        for name in ("CALL", "C_RETURN", "C_RAISE"):
            monitoring.register_callback(2, getattr(events, name), None)
        monitoring.free_tool_id(2)


test_monitored_bound_methods()


def test_monitored_keyword_values():
    first = object()
    second = object()

    def keyword_values(*, later, earlier):
        return later, earlier

    def mixed_values(value, *, option):
        return value, option

    cases = (
        (lambda: keyword_values(earlier=first, later=second), keyword_values, ()),
        (lambda: mixed_values(first, option=second), mixed_values, ()),
        (lambda: mixed_values(value=first, option=second), mixed_values, ()),
        (lambda: dict(value=first), dict, ("C_RETURN",)),
        (lambda: round(number=first), round, ("C_RAISE",)),
    )
    seen = []

    monitoring.use_tool_id(2, "keyword-values")
    try:
        for name in ("CALL", "C_RETURN", "C_RAISE"):

            def callback(code, offset, func, arg, name=name):
                seen.append((name, func, arg))

            monitoring.register_callback(2, getattr(monitoring.events, name), callback)
        for invoke, func, returns in cases:
            seen.clear()
            monitoring.set_local_events(2, invoke.__code__, monitoring.events.CALL)
            try:
                if returns == ("C_RAISE",):
                    with assert_raises(TypeError):
                        invoke()
                else:
                    invoke()
            finally:
                monitoring.set_local_events(2, invoke.__code__, 0)
            assert seen == [(name, func, first) for name in ("CALL", *returns)], seen
    finally:
        monitoring.free_tool_id(2)


test_monitored_keyword_values()

# A loop body large enough to require EXTENDED_ARG on its jump targets.
namespace = {}
exec(
    "def large_loop(skip=False):\n if skip:\n  return 'done'\n"
    " total = 0\n for x in (1, 2):\n" + "  total += x\n" * 100 + " return total\n",
    namespace,
)
large_loop = namespace["large_loop"]


def jump_out_of_large_loop(code, line):
    global loop_hits
    if code is large_loop.__code__ and line == 5:
        loop_hits += 1
        if loop_hits == 2:
            sys._getframe(1).f_lineno = 3


def jump_after_large_loop(code, line):
    if code is large_loop.__code__ and line == 5:
        sys._getframe(1).f_lineno = 106


monitoring.use_tool_id(2, "extended-arg")
try:
    for event in (monitoring.events.LINE, monitoring.events.INSTRUCTION):
        monitoring.register_callback(2, event, lambda *args: None)
    for events in (
        monitoring.events.LINE,
        monitoring.events.LINE | monitoring.events.INSTRUCTION,
    ):
        monitoring.set_local_events(2, large_loop.__code__, events)
        assert large_loop() == 300
    loop_hits = 0
    monitoring.register_callback(2, monitoring.events.LINE, jump_out_of_large_loop)
    monitoring.set_local_events(2, large_loop.__code__, monitoring.events.LINE)
    assert large_loop() == "done"
    assert loop_hits == 2
    monitoring.register_callback(2, monitoring.events.LINE, jump_after_large_loop)
    assert large_loop() == 0
finally:
    monitoring.set_local_events(2, large_loop.__code__, 0)
    for event in (monitoring.events.LINE, monitoring.events.INSTRUCTION):
        monitoring.register_callback(2, event, None)
    monitoring.free_tool_id(2)


# Combined instruction events must preserve loop-header line events.
def monitored_loop():
    total = 0
    for value in (1, 2):
        total += value
    return total


lines = []
monitoring.use_tool_id(2, "combined-lines")
try:
    monitoring.register_callback(
        2,
        monitoring.events.LINE,
        lambda code, line: lines.append(line - code.co_firstlineno),
    )
    monitoring.register_callback(2, monitoring.events.INSTRUCTION, lambda *args: None)
    monitoring.set_local_events(
        2,
        monitored_loop.__code__,
        monitoring.events.LINE | monitoring.events.INSTRUCTION,
    )
    assert monitored_loop() == 3
    assert lines == [1, 2, 3, 2, 3, 2, 4]
finally:
    monitoring.set_local_events(2, monitored_loop.__code__, 0)
    for event in (monitoring.events.LINE, monitoring.events.INSTRUCTION):
        monitoring.register_callback(2, event, None)
    monitoring.free_tool_id(2)

assert sys.exc_info() == (None, None, None)

try:
    1 / 0
except ZeroDivisionError as exc:
    exc_info = sys.exc_info()
    assert exc_info[0] == type(exc) == ZeroDivisionError
    assert exc_info[1] == exc


# Recursion:


def recursive_call(n):
    if n > 0:
        recursive_call(n - 1)


sys.setrecursionlimit(200)
assert sys.getrecursionlimit() == 200

with assert_raises(RecursionError):
    recursive_call(300)

if sys.platform.startswith("win"):
    winver = sys.getwindowsversion()
    print(f"winver: {winver} {winver.platform_version}")

    # the biggest value of wSuiteMask (https://docs.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-osversioninfoexa#members).
    all_masks = (
        0x00000004
        | 0x00000400
        | 0x00004000
        | 0x00000080
        | 0x00000002
        | 0x00000040
        | 0x00000200
        | 0x00000100
        | 0x00000001
        | 0x00000020
        | 0x00002000
        | 0x00000010
        | 0x00008000
        | 0x00020000
    )

    # We really can't test if the results are correct, so it just checks for meaningful value
    assert winver.major > 6
    assert winver.minor >= 0
    assert winver.build > 0
    assert winver.platform == 2
    assert isinstance(winver.service_pack, str)
    assert 0 <= winver.suite_mask <= all_masks
    assert 1 <= winver.product_type <= 3

    # XXX if platform_version is implemented correctly, this'll break on compatibility mode or a build without manifest
    # these fields can mismatch in CPython
    assert winver.major == winver.platform_version[0]
    assert winver.minor == winver.platform_version[1]
    # assert winver.build == winver.platform_version[2]

# test int_max_str_digits getter and setter

assert sys.get_int_max_str_digits() == 4300
sys.set_int_max_str_digits(640)
assert sys.get_int_max_str_digits() == 640
sys.set_int_max_str_digits(0)
assert sys.get_int_max_str_digits() == 0

with assert_raises(ValueError):
    sys.set_int_max_str_digits(1)

sys.set_int_max_str_digits(1000)
assert sys.get_int_max_str_digits() == 1000

# Test the PYTHONSAFEPATH environment variable
code = "import sys; print(sys.flags.safe_path)"
env = dict(os.environ)
env.pop("PYTHONSAFEPATH", None)
args = (sys.executable, "-P", "-c", code)

proc = subprocess.run(args, stdout=subprocess.PIPE, universal_newlines=True, env=env)
assert proc.stdout.rstrip() == "True", proc
assert proc.returncode == 0, proc

env["PYTHONSAFEPATH"] = "1"
proc = subprocess.run(args, stdout=subprocess.PIPE, universal_newlines=True, env=env)
assert proc.stdout.rstrip() == "True"
assert proc.returncode == 0, proc

# Native environment paths must survive startup before the codecs are imported.
if os.name == "posix" and sys.platform not in ("wasi", "emscripten"):
    with tempfile.TemporaryDirectory() as directory:
        native_paths = [
            os.fsencode(directory) + b"/first-\xff",
            os.fsencode(directory) + b"/second-\xfe",
        ]
        path_env = dict(os.environ)
        path_env.pop("RUSTPYTHONPATH", None)
        path_env["PYTHONPATH"] = os.fsdecode(os.pathsep.encode().join(native_paths))
        for mode in ("0", "1"):
            for flag in (None, "-E", "-I"):
                code = (
                    "import os, sys; "
                    f"expected = {native_paths!r}; "
                    "actual = [os.fsencode(p) for p in sys.path]; "
                    f"assert all((p in actual) == {flag is None} for p in expected)"
                )
                args = [sys.executable, "-S", "-X", f"utf8={mode}"]
                if flag is not None:
                    args.append(flag)
                subprocess.run(args + ["-c", code], env=path_env, check=True)


# -S must prevent the site import itself, not just its customizations.
subprocess.run(
    [
        sys.executable,
        "-S",
        "-c",
        "import sys; assert sys.flags.no_site; assert 'site' not in sys.modules",
    ],
    check=True,
)

assert sys._getframemodulename() == "__main__", sys._getframemodulename()


def test_getframemodulename():
    return sys._getframemodulename()


test_getframemodulename.__module__ = "awesome_module"

assert test_getframemodulename() == "awesome_module"

# An unimportable $PYTHONBREAKPOINT warns, and the hook has to survive that
# warning being turned into an exception.
saved_breakpoint_env = os.environ.get("PYTHONBREAKPOINT")
os.environ["PYTHONBREAKPOINT"] = "nonexistent_xyz.foo"
try:
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        with assert_raises(RuntimeWarning):
            sys.breakpointhook()
finally:
    if saved_breakpoint_env is None:
        del os.environ["PYTHONBREAKPOINT"]
    else:
        os.environ["PYTHONBREAKPOINT"] = saved_breakpoint_env


# A venv's symlink target takes precedence over home/<invoked name>.
if os.name == "posix" and sys.platform not in ("wasi", "emscripten"):
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory).resolve()
        interpreter = Path(sys.executable).resolve()
        # A framework build can also run its embedded app directly. Match the
        # installed launcher's file identity before applying launcher semantics.
        framework_base = (
            Path(sys.base_prefix)
            / "bin"
            / f"python{sys.version_info.major}.{sys.version_info.minor}"
        )
        framework_launcher = (
            sys.platform == "darwin"
            and bool(getattr(sys, "_framework", ""))
            and framework_base.is_file()
            and interpreter.samefile(framework_base)
        )
        home = root / "home"
        home.mkdir()
        venv_env = dict(os.environ)
        for name in ("PYTHONHOME", "PYTHONEXECUTABLE", "__PYVENV_LAUNCHER__"):
            venv_env.pop(name, None)
        # Keep startup imports available even with the synthetic home directory.
        venv_env["PYTHONPATH"] = os.pathsep.join(sys.path)
        path_code = (
            "import sys; print(sys.executable); "
            "print(sys._base_executable); print(sys.prefix)"
        )

        def executable_paths(executable, *, cwd=None, env=venv_env):
            result = subprocess.run(
                [str(executable), "-B", "-S", "-c", path_code],
                cwd=cwd,
                env=env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            assert result.returncode == 0, result.stderr
            return result.stdout.splitlines()

        for kind in ("absolute", "relative", "chain"):
            bin_dir = root / kind / "bin"
            bin_dir.mkdir(parents=True)
            # Exercise both parent and adjacent pyvenv.cfg discovery.
            prefix = bin_dir if kind == "chain" else bin_dir.parent
            (prefix / "pyvenv.cfg").write_text(f"home = {home}\n")
            executable = bin_dir / kind
            # This regular file must never be preferred to a symlink's target.
            (home / kind).touch()
            if kind == "absolute":
                executable.symlink_to(interpreter)
            elif kind == "relative":
                executable.symlink_to(os.path.relpath(interpreter, bin_dir))
            else:
                (bin_dir / "target").symlink_to(interpreter)
                executable.symlink_to("target")
            invocation = f"./bin/{kind}" if kind == "relative" else executable
            assert executable_paths(invocation, cwd=bin_dir.parent) == [
                str(executable),
                str(framework_base if framework_launcher else interpreter),
                str(prefix),
            ]

        # Framework launchers preset their base; ordinary binaries keep argv[0].
        plain = root / "plain" / "python"
        plain.parent.mkdir()
        plain.symlink_to(interpreter)
        assert executable_paths(plain)[:2] == [
            str(plain),
            str(framework_base if framework_launcher else plain),
        ]

        # Without a launcher preset, copies fall back to home/<invoked name>.
        copied = root / "copied" / "python"
        copied.parent.mkdir()
        shutil.copy2(interpreter, copied)
        (home / copied.name).touch()
        (copied.parent / "pyvenv.cfg").write_text(f"home = {home}\n")
        assert executable_paths(copied) == [
            str(copied),
            str(framework_base if framework_launcher else home / copied.name),
            str(copied.parent),
        ]

        # A directory alias does not turn a copied executable into a symlink.
        directory_alias = root / "directory-alias"
        directory_alias.symlink_to(copied.parent, target_is_directory=True)
        aliased_copy = directory_alias / copied.name
        # The framework launcher canonicalizes its directory before dispatch.
        assert executable_paths(aliased_copy) == [
            str(copied if framework_launcher else aliased_copy),
            str(framework_base if framework_launcher else home / copied.name),
            str(copied.parent if framework_launcher else directory_alias),
        ]

        # Without a launcher preset, final-link resolution preserves target aliases.
        target_link = root / "linked" / "python"
        target_link.parent.mkdir()
        (target_link.parent / "pyvenv.cfg").write_text(f"home = {home}\n")
        target_link.symlink_to("../directory-alias/python")
        assert executable_paths(target_link) == [
            str(target_link),
            str(framework_base if framework_launcher else aliased_copy),
            str(target_link.parent),
        ]

        # macOS framework builds use a framework-derived base for overrides.
        if sys.platform == "linux":
            # Relative targets also preserve a double-leading-slash directory.
            double_target = root / "double-target"
            double_target.symlink_to("directory-alias/python")
            target_link.unlink()
            target_link.symlink_to("/" + str(double_target))
            assert executable_paths(target_link) == [
                str(target_link),
                "/" + str(aliased_copy),
                str(target_link.parent),
            ]

            override_env = dict(venv_env, __PYVENV_LAUNCHER__=str(executable))
            assert executable_paths(plain, env=override_env) == [
                str(executable),
                str(plain),
                str(prefix),
            ]

            # A moved installation reached through a public launcher supplies
            # the base prefixes when the resolved executable has landmarks.
            install = root / "relocated"
            base_python = install / "bin" / "python"
            base_python.parent.mkdir(parents=True)
            os.link(copied, base_python)
            version = f"{sys.version_info.major}.{sys.version_info.minor}"
            lib = install / sys.platlibdir / f"python{version}{sys.abiflags}"
            (lib / "lib-dynload").mkdir(parents=True)
            (lib / "os.py").touch()

            public_python = root / "public" / "bin" / "python"
            public_python.parent.mkdir(parents=True)
            public_python.symlink_to(base_python)
            venv_python = root / "relocated-venv" / "bin" / "python"
            venv_python.parent.mkdir(parents=True)
            venv_python.symlink_to(public_python)
            (venv_python.parent.parent / "pyvenv.cfg").write_text(
                f"home = {public_python.parent}\n"
            )

            def base_install_paths():
                result = subprocess.run(
                    [
                        str(venv_python),
                        "-B",
                        "-S",
                        "-c",
                        "import sys; print(sys._base_executable); "
                        "print(sys.base_prefix); print(sys.base_exec_prefix)",
                    ],
                    env=venv_env,
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                assert result.returncode == 0, result.stderr
                return result.stdout.splitlines()

            assert base_install_paths() == [
                str(base_python),
                str(install),
                str(install),
            ]

            # CPython keeps the resolved executable as a platform library
            # search origin even when the pure stdlib is found through home.
            public_prefix = public_python.parent.parent
            public_lib = public_prefix / lib.relative_to(install)
            public_lib.mkdir(parents=True)
            (lib / "os.py").rename(public_lib / "os.py")
            assert base_install_paths() == [
                str(base_python),
                str(public_prefix),
                str(install),
            ]

            # If both installations provide lib-dynload, prefer the one
            # under the pure stdlib prefix.
            (public_lib / "lib-dynload").mkdir()
            assert base_install_paths() == [
                str(base_python),
                str(public_prefix),
                str(public_prefix),
            ]


# sys.call_tracing explicitly re-enters tracing/profile callbacks, then restores
# callback suppression on both normal returns and Python exceptions.


def _exercise_call_tracing(set_hook, get_hook, fail):
    events = []

    def nested():
        if fail:
            raise LookupError("nested")
        return 42

    def suppressed():
        return 0

    def trigger():
        return 0

    def hook(frame, event, arg):
        name = frame.f_code.co_name
        if name in ("nested", "suppressed"):
            events.append((name, event))
        if name == "trigger" and event == "call":
            try:
                result = sys.call_tracing(nested, ())
                assert result == 42
            except LookupError as e:
                assert fail and str(e) == "nested"
            suppressed()
        return hook

    old = get_hook()
    try:
        set_hook(hook)
        trigger()
        assert get_hook() is hook
    finally:
        set_hook(old)
    assert ("nested", "call") in events, events
    assert ("nested", "return") in events, events
    assert not any(name == "suppressed" for name, _ in events), events
    return events


for set_hook, get_hook in [
    (sys.settrace, sys.gettrace),
    (sys.setprofile, sys.getprofile),
]:
    for fail in [False, True]:
        _exercise_call_tracing(set_hook, get_hook, fail)

    def hook(*args):
        return hook

    old = get_hook()
    try:
        sys.call_tracing(set_hook, (hook,))
        assert get_hook() is hook
        sys.call_tracing(set_hook, (None,))
        assert get_hook() is None
    finally:
        set_hook(old)
assert sys.call_tracing(lambda x: x + 1, (41,)) == 42

# Changes made by an explicitly traced callback remain installed, without
# allowing ordinary callback code to recursively trace itself afterward.
for set_hook, get_hook in [
    (sys.settrace, sys.gettrace),
    (sys.setprofile, sys.getprofile),
]:
    for replace_hook in (False, True):
        changed_events = []

        def replacement(frame, event, arg):
            if frame.f_code.co_name in ("later", "suppressed_after_change"):
                changed_events.append((frame.f_code.co_name, event))
            return replacement

        selected_hook = replacement if replace_hook else None

        def suppressed_after_change():
            pass

        def trigger_change():
            pass

        def later():
            pass

        def original(frame, event, arg):
            if frame.f_code.co_name == "trigger_change" and event == "call":
                sys.call_tracing(set_hook, (selected_hook,))
                assert get_hook() is selected_hook
                suppressed_after_change()
            return original

        old = get_hook()
        try:
            set_hook(original)
            trigger_change()
            assert get_hook() is selected_hook
            later()
        finally:
            set_hook(old)
        assert not any(name == "suppressed_after_change" for name, _ in changed_events)
        assert (("later", "call") in changed_events) == replace_hook

# Shutdown must not import threading for a program that never did.
proc = subprocess.run(
    [
        sys.executable,
        "-S",
        "-c",
        "import atexit, sys; atexit.register(lambda: print('threading' in sys.modules))",
    ],
    stdout=subprocess.PIPE,
    universal_newlines=True,
)
assert proc.stdout == "False\n", proc.stdout

# Shutdown waits for a threading import still running in another thread: the
# finder holds that import open until the main thread is on its way out.
proc = subprocess.run(
    [
        sys.executable,
        "-S",
        "-c",
        """
import _thread, sys, time

importing = _thread.allocate_lock()
importing.acquire()


class SlowFinder:
    def find_spec(self, name, path=None, target=None):
        if name == "_weakrefset":
            importing.release()
            time.sleep(0.5)
        return None


def worker():
    import threading

    threading.main_thread().join()
    print("joined")


sys.modules.pop("_weakrefset", None)
sys.meta_path.insert(0, SlowFinder())
_thread.start_joinable_thread(worker, daemon=False)
importing.acquire()
""",
    ],
    stdout=subprocess.PIPE,
    universal_newlines=True,
    timeout=60,
)
assert proc.stdout == "joined\n", proc.stdout

# An exit callback that is the first to import threading can start a thread
# that joins the main thread.
proc = subprocess.run(
    [
        sys.executable,
        "-S",
        "-c",
        """
import atexit


def worker():
    import threading

    threading.main_thread().join()
    print("joined")


def callback():
    import threading

    threading.Thread(target=worker).start()


atexit.register(callback)
""",
    ],
    stdout=subprocess.PIPE,
    universal_newlines=True,
    timeout=60,
)
assert proc.stdout == "joined\n", proc.stdout

# Shutdown finds threading in the interpreter's own module registry, so an idle
# executor's worker is still woken after sys.modules is rebound.
proc = subprocess.run(
    [
        sys.executable,
        "-S",
        "-c",
        """
import concurrent.futures, sys

executor = concurrent.futures.ThreadPoolExecutor(1)
executor.submit(print, "ran").result()
sys.modules = {}
""",
    ],
    stdout=subprocess.PIPE,
    universal_newlines=True,
    timeout=60,
)
assert proc.stdout == "ran\n", proc.stdout

# A subinterpreter's threading atexit callbacks run once.
proc = subprocess.run(
    [
        sys.executable,
        "-S",
        "-c",
        """
from concurrent import interpreters

interp = interpreters.create()
interp.exec("import threading; threading._register_atexit(print, 'callback')")
interp.close()
""",
    ],
    stdout=subprocess.PIPE,
    universal_newlines=True,
    timeout=60,
)
assert proc.stdout == "callback\n", proc.stdout

# Shutdown releases installed trace and profile hooks, also the ones that a
# destroyed subinterpreter left on another thread.
for code in [
    "import sys; sys.settrace(lambda *args: None)",
    "import sys; sys.setprofile(lambda *args: None)",
    "import threading; threading.settrace_all_threads(lambda *args: None)",
    "import threading; threading.setprofile_all_threads(lambda *args: None)",
    """
import threading
from concurrent import interpreters

interp = interpreters.create()
interp.exec("import sys; sys.settrace(lambda *args: None)")
thread = threading.Thread(target=interp.close)
thread.start()
thread.join()
""",
]:
    proc = subprocess.run(
        [sys.executable, "-S", "-c", code], stderr=subprocess.PIPE, timeout=60
    )
    # An exception in the other thread shows only in stderr.
    assert (proc.returncode, proc.stderr) == (0, b""), (code, proc)


# Legacy profiling excludes constructors and callable instances, and binds a
# method descriptor independently for each event (legacy_tracing.c).
def check_profile_callables():
    class Constructor:
        pass

    class CallableInstance:
        def __call__(self):
            pass

    import _lsprof

    # cProfile's table width includes the profiler's disable descriptor label.
    assert (
        repr(_lsprof.Profiler.disable)
        == "<method 'disable' of '_lsprof.Profiler' objects>"
    )

    events = []

    def record(frame, event, arg):
        if event.startswith("c_") and arg is not sys.setprofile:
            events.append((event, arg))

    def capture(func):
        events.clear()
        sys.setprofile(record)
        try:
            func()
        except TypeError:
            pass
        finally:
            sys.setprofile(None)
        return list(events)

    assert capture(Constructor) == []
    assert capture(list) == []
    assert capture(CallableInstance()) == []
    assert capture(lambda: list.append()) == []
    assert capture(lambda: list.append(1, 2)) == []
    receiver = []
    result = capture(lambda: list.append(receiver, 1))
    assert [event for event, _ in result] == ["c_call", "c_return"]
    assert all(type(arg) is type(len) and arg.__self__ is receiver for _, arg in result)
    assert result[0][1] is not result[1][1]
    result = capture(lambda: list.append(receiver))
    assert [event for event, _ in result] == ["c_call", "c_exception"]
    assert all(type(arg) is type(len) and arg.__self__ is receiver for _, arg in result)
    result = capture(lambda: len(1))
    assert result == [("c_call", len), ("c_exception", len)]

    class NativeMethod:
        select = classmethod(max)

    method = NativeMethod.select
    assert capture(lambda: method(1)) == [("c_call", max), ("c_exception", max)]
    assert capture(lambda: method(*(1,))) == []

    def key_with_native_call(value):
        return len(())

    # EX suppresses only the wrapped native dispatch, not calls in callbacks.
    assert capture(lambda: method(*(1,), key=key_with_native_call)) == [
        ("c_call", len),
        ("c_return", len),
        ("c_call", len),
        ("c_return", len),
    ]

    def native_calls():
        values = []
        for value in range(20):
            values.append(value)
            len(values)
            isinstance(value, int)
            values.count(value)
            "aaa".replace("a", "b")
            values.sort(reverse=True)
            values.sort()
            values.clear()

    native_calls()  # Warm native-call specializations before profiling.
    for _ in range(3):
        result = capture(native_calls)
        assert len(result) == 320
        assert [event for event, _ in result] == ["c_call", "c_return"] * 160
        native_calls()  # Disable/re-enable must preserve warmed call sites.

    # Enabling profiling inside an unprofiled native call must not invent an
    # unmatched c_return, even when sys.settrace was already active.
    events.clear()

    def enable_profile(value):
        sys.setprofile(record)
        return value

    sys.settrace(lambda *args: None)
    try:
        sorted([1], key=enable_profile)
    finally:
        sys.setprofile(None)
        sys.settrace(None)
    assert not any(arg is sorted for _, arg in events)


check_profile_callables()


def check_profile_callback_failures():
    class ProfileFailure(Exception):
        pass

    for target_event in (
        "control",
        "call",
        "return",
        "unwind",
        "c_call",
        "c_return",
        "c_exception",
    ):
        seen = []

        def leaf():
            seen.append("body")
            if target_event == "unwind":
                raise ValueError("leaf")
            return 42

        def run():
            if target_event in ("c_call", "c_return"):
                return len([0])
            if target_event == "c_exception":
                return len(None)
            return leaf()

        def profiler(frame, event, arg):
            if frame.f_code is leaf.__code__:
                if target_event == "control" and event == "call":
                    seen.append("profile:call")
                elif target_event == "unwind" and event == "return" and arg is None:
                    seen.append(("observer", event))
                    raise ProfileFailure("unwind")
                elif target_event in ("call", "return") and event == target_event:
                    seen.append(("observer", event))
                    raise ProfileFailure(event)
            elif frame.f_code is run.__code__ and event == target_event:
                seen.append(("observer", event))
                raise ProfileFailure(event)

        sys.setprofile(profiler)
        try:
            try:
                result = ("return", run())
            except (ProfileFailure, ValueError, TypeError) as exc:
                result = (type(exc).__name__, str(exc), type(exc.__context__).__name__)
            removed = sys.getprofile() is None
        finally:
            sys.setprofile(None)
        if target_event == "control":
            assert (seen, result, removed) == (
                ["profile:call", "body"],
                ("return", 42),
                False,
            ), (seen, result, removed)
        else:
            event = "return" if target_event == "unwind" else target_event
            expected = ["body"] if target_event in ("return", "unwind") else []
            expected.append(("observer", event))
            assert (seen, result, removed) == (
                expected,
                ("ProfileFailure", target_event, "NoneType"),
                True,
            ), (target_event, seen, result, removed)


check_profile_callback_failures()


def check_bound_ex_monitoring():
    class NativeMethod:
        select = classmethod(max)

    def success():
        return NativeMethod.select(*(1,), key=lambda value: 0)

    def failure():
        return NativeMethod.select(*(1,))

    monitoring.use_tool_id(2, "bound-ex")
    try:
        for function in (success, failure):
            events = []
            for name in ("CALL", "C_RETURN", "C_RAISE"):

                def callback(code, offset, callee, arg, name=name):
                    if (
                        code is function.__code__
                        and getattr(callee, "__func__", None) is max
                    ):
                        events.append(name)

                monitoring.register_callback(
                    2, getattr(monitoring.events, name), callback
                )
            monitoring.set_events(
                2,
                monitoring.events.CALL
                | monitoring.events.C_RETURN
                | monitoring.events.C_RAISE,
            )
            try:
                if function is success:
                    assert function() is NativeMethod
                else:
                    try:
                        function()
                    except TypeError:
                        pass
                    else:
                        raise AssertionError(
                            "bound max must reject incomparable operands"
                        )
            finally:
                monitoring.set_events(2, 0)
            assert events == ["CALL"], events
    finally:
        monitoring.free_tool_id(2)


check_bound_ex_monitoring()


def check_ex_keyword_monitoring():
    def keyword_only():
        return round(**{"number": 1.25})

    def non_string_key():
        return round(**{1: 2})

    def non_string_key_with_positional():
        return round(*(1.25,), **{1: 2})

    def duplicate_key():
        return round(**{"number": 1.25}, **{"number": 2.5})

    event = monitoring.events
    missing = monitoring.MISSING
    monitoring.use_tool_id(2, "unpacked-keywords")
    try:
        for func, expected, error in (
            (keyword_only, [("CALL", missing), ("C_RETURN", missing)], None),
            (
                non_string_key,
                [("CALL", missing), ("C_RAISE", missing)],
                "keywords must be strings",
            ),
            (
                non_string_key_with_positional,
                [("CALL", 1.25), ("C_RAISE", 1.25)],
                "keywords must be strings",
            ),
            (duplicate_key, [], "multiple values for keyword argument"),
        ):
            events = []
            for name in ("CALL", "C_RETURN", "C_RAISE"):

                def callback(code, offset, callee, arg, name=name):
                    if code is func.__code__ and callee is round:
                        events.append((name, arg))

                monitoring.register_callback(2, getattr(event, name), callback)
            monitoring.set_local_events(2, func.__code__, event.CALL)
            try:
                if error is None:
                    assert func() == 1
                else:
                    try:
                        func()
                    except TypeError as exc:
                        assert error in str(exc), exc
                    else:
                        raise AssertionError("call must reject invalid keywords")
                assert events == expected, (func.__name__, events)
            finally:
                monitoring.set_local_events(2, func.__code__, 0)
    finally:
        monitoring.free_tool_id(2)


check_ex_keyword_monitoring()


# setswitchinterval converts its argument like PyFloat_AsDouble
def check_setswitchinterval_float_conversion():
    from decimal import Decimal
    from fractions import Fraction

    orig = sys.getswitchinterval()
    try:
        for value in (Fraction(1, 500), Decimal("0.002")):
            sys.setswitchinterval(value)
            assert sys.getswitchinterval() == 0.002, (value, sys.getswitchinterval())
        with assert_raises(ValueError):
            sys.setswitchinterval(Fraction(-1, 500))
        with assert_raises(ValueError):
            sys.setswitchinterval(Decimal(0))
        with assert_raises(TypeError):
            sys.setswitchinterval("0.002")
    finally:
        sys.setswitchinterval(orig)


check_setswitchinterval_float_conversion()


# Assigning f_lineno must not leave a stack that the target line cannot run with.
def check_f_lineno_jumps():
    import threading

    # fmt: off
    def comprehensions(items):
        a = {
            x
            for x in items
            if called(x)
        }
        b = [
            x
            for x in items
        ]
        return a, b
    # fmt: on

    def called(x):
        return True

    def resumed(items):
        for i in items:
            yield i
        yield {i for i in items if i}

    def lines(func):
        first = func.__code__.co_firstlineno
        last = max(line for *_, line in func.__code__.co_lines() if line)
        return range(first, last + 1)

    def refused(frame, line):
        try:
            frame.f_lineno = line
        except ValueError as exc:
            return str(exc)
        return None

    def on_first_line(func, action):
        """Run `func` and `action`, which is called at its first line."""
        done = False

        def trace(frame, event, arg):
            nonlocal done
            if event == "line" and frame.f_code is func.__code__ and not done:
                done = True
                action(frame)
            return trace

        sys.settrace(trace)
        try:
            return func(1)
        finally:
            sys.settrace(None)
            assert done

    # From the set comprehension into the list comprehension: the same depth, but
    # another collection.
    messages = []

    def trace(frame, event, arg):
        if frame.f_code is comprehensions.__code__:
            first = frame.f_code.co_firstlineno
            if event == "line" and frame.f_lineno == first + 2:
                messages.append(refused(frame, first + 7))
            return trace
        return None

    sys.settrace(trace)
    try:
        assert comprehensions([1, 2]) == ({1, 2}, [1, 2])
    finally:
        sys.settrace(None)
    assert messages and set(messages) == {"incompatible stacks"}, messages

    # A caller of the traced frame
    for line in lines(comprehensions):
        messages.clear()

        def jump_caller(frame):
            messages.append(refused(frame.f_back, line))

        original = called
        called = lambda x: on_first_line(original, jump_caller)
        try:
            # The direct caller is on_first_line here, and it is refused as well.
            assert comprehensions([1]) == ({1}, [1])
        finally:
            called = original
        assert messages == ["can't jump during a call"], messages

    # Suspended generators, at a `yield` and before the first line
    for steps in (0, 1, 3):
        for line in lines(resumed):
            generator = resumed([1, 2])
            values = [next(generator) for _ in range(steps)]
            messages.clear()
            on_first_line(
                called,
                lambda frame: messages.append(refused(generator.gi_frame, line)),
            )
            assert messages == ["f_lineno can only be set in a trace function"]
            assert values + list(generator) == [1, 2, {1, 2}]

    # A frame that runs in another thread
    started, finish = threading.Event(), threading.Event()

    def worker():
        started.set()
        finish.wait()
        return None

    thread = threading.Thread(target=worker)
    thread.start()
    try:
        started.wait()
        frame = sys._current_frames()[thread.ident]
        while frame.f_code is not worker.__code__:
            frame = frame.f_back
        messages.clear()
        on_first_line(
            called,
            lambda _: messages.append(
                refused(frame, worker.__code__.co_firstlineno + 1)
            ),
        )
        assert messages == ["can't jump during a call"], messages
    finally:
        finish.set()
        thread.join()

    # From each event that allows it to each line, and with a callback that
    # raises after the assignment
    tool = monitoring.DEBUGGER_ID

    def jump_from(func, event, line, error):
        jumped = False

        def callback(code, *args):
            nonlocal jumped
            if not jumped:
                jumped = True
                sys._getframe(1).f_lineno = line
                if error is not None:
                    raise error

        monitoring.use_tool_id(tool, "jump")
        monitoring.register_callback(tool, event, callback)
        monitoring.set_local_events(tool, func.__code__, event)
        try:
            for _ in func([1, 2]):
                pass
        except (KeyError, TypeError, ValueError):
            # The jump is refused, or None takes the place of a value.
            pass
        finally:
            monitoring.set_local_events(tool, func.__code__, 0)
            monitoring.register_callback(tool, event, None)
            monitoring.free_tool_id(tool)

    for func in (comprehensions, resumed):
        for event in (
            monitoring.events.PY_RESUME,
            monitoring.events.PY_YIELD,
            monitoring.events.JUMP,
            monitoring.events.BRANCH_LEFT,
            monitoring.events.BRANCH_RIGHT,
            monitoring.events.LINE,
        ):
            for line in lines(func):
                for error in (None, KeyError()):
                    jump_from(func, event, line, error)


if sys.implementation.name == "rustpython":
    with warnings.catch_warnings():
        # None is assigned to unbound locals.
        warnings.simplefilter("ignore", RuntimeWarning)
        check_f_lineno_jumps()
