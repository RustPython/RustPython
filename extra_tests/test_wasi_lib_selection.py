import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from unittest.mock import patch

import pytest
import run_wasi_lib_tests as runner


def test_discovery_normalizes_package_names(monkeypatch):
    def run(command, **kwargs):
        assert command[-1] == "--list-tests"
        return subprocess.CompletedProcess(
            command, 0, "test_int\ntest.test_io.test_io\n"
        )

    monkeypatch.setattr(runner.subprocess, "run", run)
    assert runner.discover() == ["test_int", "test_io.test_io"]


@pytest.mark.parametrize("output", ["", "warning\n", "test_int\ntest.test_int\n"])
def test_rejects_invalid_discovery(monkeypatch, output):
    monkeypatch.setattr(
        runner.subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a, 0, output),
    )
    with pytest.raises(ValueError):
        runner.discover()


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
        (
            "print('Total tests: run=1')",
            5,
            "failed (missing or invalid test report)",
        ),
        ("print('Result: SUCCESS')", 5, "failed (missing test totals)"),
        ("print('Total tests: run=0')", 5, "no tests ran"),
        ("print('Total tests: run=0 skipped=1')", 5, "no tests ran"),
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
    with patch.object(runner, "REGRTEST", [sys.executable, "-c", script]):
        state, _ = runner.run_suite("test_example", tmp_path, timeout)
    assert state == expected
    assert list(Path(tmp_path).iterdir()) == []


@pytest.mark.parametrize(
    ("totals", "cases", "state"),
    [
        ("run=2 skipped=2", "<testcase><skipped/></testcase>" * 2, "no tests ran"),
        (
            "run=2 \x1b[33mskipped=1\x1b[0m",
            "<testcase/><testcase><skipped/></testcase>",
            "passed",
        ),
        ("run=1 skipped=1", "<testcase/>", "failed (ambiguous skip report)"),
        (
            "run=2 skipped=3",
            "<testcase/><testcase><skipped/></testcase>",
            "failed (ambiguous skip report)",
        ),
        ("run=1,200", "<testcase/>" * 1200, "passed"),
        ("run=2", "<testcase/>", "failed (incomplete test report)"),
        ("run=1", "</bad>", "failed (missing or invalid test report)"),
    ],
)
def test_case_report(tmp_path, totals, cases, state):
    xml = f"<testsuites><testsuite>{cases}</testsuite></testsuites>"
    script = (
        "import sys; from pathlib import Path; "
        f"Path(sys.argv[sys.argv.index('--junit-xml') + 1]).write_text({xml!r}); "
        f"print({'Total tests: ' + totals!r})"
    )
    with patch.object(runner, "REGRTEST", [sys.executable, "-c", script]):
        result, _ = runner.run_suite("test_example", tmp_path, 5)
    assert result == state


@pytest.mark.skipif(
    not shutil.which("wasmer")
    or not (
        runner.ROOT / "target/wasm32-wasip1/wasm-release/rustpython.wasm"
    ).is_file(),
    reason="requires the WASI build and Wasmer",
)
def test_empty_skip_from_regrtest():
    with tempfile.TemporaryDirectory(dir=runner.ROOT) as root:
        Path(root, "test_empty_skip.py").write_text(
            "import unittest\n"
            "class TestEmptySkip(unittest.TestCase):\n"
            "    @unittest.skip('')\n"
            "    def test_skip(self):\n"
            "        raise AssertionError('skipped test body ran')\n",
            encoding="utf-8",
        )
        regrtest = [*runner.REGRTEST, "--testdir", root]
        with patch.object(runner, "REGRTEST", regrtest):
            state, output = runner.run_suite("test_empty_skip", root, 60)
    assert "Total tests: run=1 skipped=1" in runner.ANSI_COLOR.sub("", output)
    assert state == "failed (ambiguous skip report)"


def test_new_suites_run_after_a_failure(tmp_path, monkeypatch, capsys):
    blocklist = tmp_path / "blocklist.txt"
    blocklist.write_text("test_blocked # known hang\n", encoding="utf-8")
    monkeypatch.setattr(runner, "ROOT", tmp_path)
    monkeypatch.setattr(sys, "argv", ["runner", "--blocklist", str(blocklist)])
    monkeypatch.setattr(
        runner,
        "discover",
        lambda: ["test_bad", "test_blocked", "test_new", "test_skip"],
    )
    outcomes = {
        "test_bad": "failed (2)",
        "test_new": "passed",
        "test_skip": "no tests ran",
    }
    monkeypatch.setattr(
        runner, "run_suite", lambda name, work, timeout: (outcomes[name], "")
    )
    assert runner.main() is True
    assert (
        "WASI suites: 1 passed, 1 no tests ran, 1 failed, 1 blocked"
        in capsys.readouterr().out
    )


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
    monkeypatch.setattr(
        sys, "argv", ["runner", "--blocklist", str(blocklist), "--jobs", "2"]
    )
    monkeypatch.setattr(runner, "discover", lambda: ["test_slow", "test_normal"])
    calls = Counter()

    def run(name, work, timeout):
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
