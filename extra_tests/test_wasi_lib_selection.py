import shutil
import subprocess
import sys
from pathlib import Path
from unittest.mock import patch

import pytest
import run_wasi_lib_tests as runner


def test_discovery_normalizes_package_names(monkeypatch, tmp_path):
    monkeypatch.setattr(runner, "copy_sources", lambda snapshot, stdlib: snapshot)

    def run(command, **kwargs):
        assert command[-1] == "--list-tests"
        return subprocess.CompletedProcess(
            command, 0, "test_int\ntest.test_io.test_io\n"
        )

    monkeypatch.setattr(runner.subprocess, "run", run)
    assert runner.discover(tmp_path, Path("Lib")) == ["test_int", "test_io.test_io"]


@pytest.mark.parametrize("output", ["", "warning\n", "test_int\ntest.test_int\n"])
def test_rejects_invalid_discovery(monkeypatch, tmp_path, output):
    monkeypatch.setattr(runner, "copy_sources", lambda snapshot, stdlib: snapshot)
    monkeypatch.setattr(
        runner.subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a, 0, output),
    )
    with pytest.raises(ValueError):
        runner.discover(tmp_path, Path("Lib"))


@pytest.mark.parametrize(
    "entry", ["test_io\n", "test_io # x\ntest_io # y\n", "test_missing # x\n"]
)
def test_rejects_unsound_blocklist_entries(tmp_path, entry):
    blocklist = tmp_path / "blocklist.txt"
    blocklist.write_text(entry, encoding="utf-8")
    with pytest.raises(ValueError):
        runner.read_blocklist(blocklist, {"test_io"})


def test_blocklist_is_exact(tmp_path):
    blocklist = tmp_path / "blocklist.txt"
    blocklist.write_text("test_io # missing API\n", encoding="utf-8")
    assert runner.read_blocklist(blocklist, {"test_io", "test_io_extra"}) == {
        "test_io": "missing API"
    }


def write_required_suites(root, suites):
    (root / "extra_tests").mkdir()
    (root / "extra_tests/wasi_lib_required.txt").write_text(
        "# Retained suites\n" + suites, encoding="utf-8"
    )


@pytest.mark.parametrize(
    ("names", "blocked", "message"),
    [
        ({"test_old", "test_new"}, {}, None),
        ({"test_new"}, {}, "missing WASI baseline suites: test_old"),
        (
            {"test_old"},
            {"test_old": "unsupported"},
            "blocked WASI baseline suites: test_old",
        ),
    ],
)
def test_discovery_keeps_required_baseline(tmp_path, names, blocked, message):
    write_required_suites(tmp_path, "test_old\n")
    path = tmp_path / "extra_tests/wasi_lib_required.txt"
    if message:
        with pytest.raises(ValueError, match=message):
            runner.check_required_suites(path, names, blocked)
    else:
        runner.check_required_suites(path, names, blocked)


def test_dotted_blocklist_uses_full_name(tmp_path):
    blocklist = tmp_path / "blocklist.txt"
    blocklist.write_text(
        "test_asyncio.test_context # known failure\n", encoding="utf-8"
    )
    names = {
        "test_asyncio.test_context",
        "test_context",
        "test_free_threading.test_context",
    }
    assert names - runner.read_blocklist(blocklist, names).keys() == {
        "test_context",
        "test_free_threading.test_context",
    }


@pytest.mark.parametrize(
    ("script", "timeout", "expected"),
    [
        ("print('Total tests: run=1')", 5, "failed (missing test execution evidence)"),
        ("print('Result: SUCCESS')", 5, "failed (missing test totals)"),
        (
            "print('Total tests: run=0'); print('WASI_LIB_TEST_EXECUTED=0')",
            5,
            "no tests ran",
        ),
        (
            "print('Total tests: run=1 skipped=1'); print('WASI_LIB_TEST_EXECUTED=1')",
            5,
            "passed",
        ),
        (
            "import atexit; atexit.register(print, 'shutdown output'); "
            "print('Total tests: run=1'); print('WASI_LIB_TEST_EXECUTED=1')",
            5,
            "passed",
        ),
        (
            "print('Total tests: run=1 skipped=1'); "
            "print('WASI_LIB_TEST_EXECUTED=0'); print('shutdown output')",
            5,
            "no tests ran",
        ),
        (
            "print('Total tests: run=1'); "
            "print('WASI_LIB_TEST_EXECUTED=1'); print('WASI_LIB_TEST_EXECUTED=0')",
            5,
            "failed (ambiguous test execution evidence)",
        ),
        ("print('Result: NO TESTS RAN'); raise SystemExit(4)", 5, "no tests ran"),
        (
            "print('Result: \x1b[1;33mNO TESTS RAN\x1b[0m'); raise SystemExit(4)",
            5,
            "no tests ran",
        ),
        ("raise SystemExit(4)", 5, "failed (4)"),
        ("print('bad'); raise SystemExit(2)", 5, "failed (2)"),
        ("import time; time.sleep(20)", 1, "timeout"),
    ],
)
def test_real_subprocess_result(tmp_path, script, timeout, expected):
    with (
        patch.object(runner, "copy_sources", lambda snapshot, stdlib: snapshot),
        patch.object(
            runner, "isolated_command", return_value=[sys.executable, "-c", script]
        ),
    ):
        state, _ = runner.run_suite("test_example", tmp_path, timeout, Path("Lib"))
    assert state == expected
    assert list(Path(tmp_path).iterdir()) == []


@pytest.mark.skipif(
    not shutil.which("wasmer")
    or not (
        runner.ROOT / "target/wasm32-wasip1/wasm-release/rustpython.wasm"
    ).is_file(),
    reason="requires the WASI build and Wasmer",
)
@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (
            "class TestEmptySkip(unittest.TestCase):\n"
            "    @unittest.skip('')\n"
            "    def test_skip(self):\n"
            "        raise AssertionError('skipped test body ran')\n",
            "no tests ran",
        ),
        (
            "class TestPass(unittest.TestCase):\n"
            "    def test_pass(self): pass\n"
            "class TestClassSkip(unittest.TestCase):\n"
            "    @classmethod\n"
            "    def setUpClass(cls): raise unittest.SkipTest('unsupported')\n"
            "    def test_skip(self):\n"
            "        raise AssertionError('skipped test body ran')\n",
            "passed",
        ),
        (
            "class TestSubtests(unittest.TestCase):\n"
            "    def test_subtests(self):\n"
            "        with self.subTest('run'): pass\n"
            "        with self.subTest('skip'): self.skipTest('')\n",
            "passed",
        ),
    ],
)
def test_actual_regrtest_execution_report(tmp_path, source, expected):
    state, output = runner.run_suite(
        "test_outcomes",
        tmp_path,
        60,
        runner.guest_stdlib_layout(tmp_path),
        fixture="import atexit\nimport unittest\n"
        "atexit.register(print, 'shutdown output')\n" + source,
    )
    assert "Total tests: run=1 skipped=1" in runner.ANSI_COLOR.sub("", output)
    assert output.index("WASI_LIB_TEST_EXECUTED=") < output.index("shutdown output")
    assert state == expected


@pytest.mark.parametrize("required_skips", [False, True])
def test_new_suites_run_after_a_failure(tmp_path, monkeypatch, capsys, required_skips):
    blocklist = tmp_path / "blocklist.txt"
    blocklist.write_text("test_blocked # known hang\n", encoding="utf-8")
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner, "guest_stdlib_layout", lambda _: Path("Lib"))
    write_required_suites(tmp_path, "test_skip\n" if required_skips else "test_new\n")
    monkeypatch.setattr(sys, "argv", ["runner", "--blocklist", str(blocklist)])
    monkeypatch.setattr(
        runner,
        "discover",
        lambda *_: ["test_bad", "test_blocked", "test_new", "test_skip"],
    )
    outcomes = {
        "test_bad": "failed (2)",
        "test_new": "passed",
        "test_skip": "no tests ran",
    }
    monkeypatch.setattr(
        runner, "run_suite", lambda name, work, timeout, stdlib: (outcomes[name], "")
    )
    assert runner.main() is True
    output = capsys.readouterr().out
    expected = (
        "1 passed, 0 no tests ran, 2 failed, 1 blocked"
        if required_skips
        else "1 passed, 1 no tests ran, 1 failed, 1 blocked"
    )
    assert f"WASI suites: {expected}" in output
    assert ("failed (required suite ran no tests)" in output) is required_skips


@pytest.mark.parametrize(
    ("retry_state", "exit_failed"), [("passed", False), ("no tests ran", True)]
)
def test_parallel_timeout_is_retried_after_other_suites(
    tmp_path, monkeypatch, capsys, retry_state, exit_failed
):
    from collections import Counter

    blocklist = tmp_path / "blocklist.txt"
    blocklist.write_text("", encoding="utf-8")
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(runner, "guest_stdlib_layout", lambda _: Path("Lib"))
    write_required_suites(tmp_path, "test_normal\n")
    monkeypatch.setattr(
        sys,
        "argv",
        [
            "runner",
            "--blocklist",
            str(blocklist),
            "--jobs",
            "2",
        ],
    )
    monkeypatch.setattr(runner, "discover", lambda *_: ["test_slow", "test_normal"])
    calls = Counter()

    def run(name, work, timeout, stdlib):
        calls[name] += 1
        if name == "test_slow":
            if calls[name] == 1:
                return "timeout", ""
            assert calls["test_normal"] == 1
            assert timeout == 240
            return retry_state, ""
        return "passed", ""

    monkeypatch.setattr(runner, "run_suite", run)
    assert runner.main() is exit_failed
    output = capsys.readouterr().out
    if exit_failed:
        assert "timeout (retry ran no tests): test_slow" in output
    else:
        assert "Serial timeout retries: 1/1 passed" in output


def test_isolated_command_mounts_only_private_snapshot(tmp_path):
    snapshot = tmp_path / "snapshot"
    work = snapshot / "work"
    command = runner.isolated_command(snapshot, work, "-m", "test")
    mounts = [command[i + 1] for i, value in enumerate(command) if value == "--volume"]
    assert mounts == [str(snapshot)]
    assert f"PWD={work}" in command
    assert f"PYTHONHOME={snapshot}" in command
    assert not any("RUSTPYTHONPATH=" in part for part in command)


@pytest.mark.parametrize(
    "name", ["test_calendar", "test_platform", "test_strptime", "test_time"]
)
def test_executable_readers_receive_private_executable(tmp_path, monkeypatch, name):
    source = tmp_path / "source"
    source.mkdir()
    module = source / runner.WASI_MODULE
    module.parent.mkdir(parents=True)
    module.write_bytes(b"executable")
    monkeypatch.setattr(runner, "ROOT", source)
    monkeypatch.setattr(runner, "copy_sources", lambda snapshot, stdlib: snapshot)

    def run(command, **kwargs):
        snapshot = kwargs["cwd"]
        executable = snapshot / runner.WASI_MODULE.name
        assert str(executable) in command
        assert executable.read_bytes() == module.read_bytes()
        assert executable != module
        assert [
            command[i + 1] for i, value in enumerate(command) if value == "--volume"
        ] == [str(snapshot)]
        return subprocess.CompletedProcess(
            command, 0, "Total tests: run=1\nWASI_LIB_TEST_EXECUTED=1\n"
        )

    monkeypatch.setattr(runner.subprocess, "run", run)
    state, _ = runner.run_suite(name, tmp_path, 60, Path("Lib"))
    assert state == "passed"
    assert sorted(tmp_path.iterdir()) == [source]


def test_disposable_sources_are_not_shared(tmp_path, monkeypatch):
    source = tmp_path / "source"
    (source / "Lib").mkdir(parents=True)
    (source / "extra_tests").mkdir()
    original = source / "Lib" / "example.py"
    original.write_text("original", encoding="utf-8")
    (source / "extra_tests/wasi_regrtest_report.py").write_text("", encoding="utf-8")
    monkeypatch.setattr(runner, "ROOT", source)

    for name in ("first", "second"):
        snapshot = tmp_path / name
        assert (
            runner.copy_sources(snapshot, Path("lib/python3.15t")) == snapshot / "work"
        )
        private = snapshot / "lib/python3.15t" / "example.py"
        assert private.read_text(encoding="utf-8") == "original"
        private.write_text("changed", encoding="utf-8")
        assert original.read_text(encoding="utf-8") == "original"
