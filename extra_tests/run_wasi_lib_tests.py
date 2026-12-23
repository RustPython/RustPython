"""Discover Lib/test suites in the WASI guest and run them in isolation."""

import argparse
import re
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RUNNER = [str(ROOT / "extra_tests/rustpython_wasi.sh"), "-X", "frozen_modules=off"]
REGRTEST = [*RUNNER, "-m", "test", "-u", "none"]
RUN_REGRTEST = [
    *RUNNER,
    str(ROOT / "extra_tests/wasi_regrtest_report.py"),
    "-u",
    "none",
]
ANSI_COLOR = re.compile(r"\x1b\[[0-9;]*m")
SUITE_NAME = re.compile(r"(?:test\.)?test_[a-zA-Z0-9_]+(?:\.[a-zA-Z0-9_]+)*")
TEST_TOTALS = re.compile(r"^Total tests: run=[0-9,]+(?:\s|$)", re.M)


def discover():
    result = subprocess.run(
        [*REGRTEST, "--list-tests"],
        cwd=ROOT,
        check=True,
        stdout=subprocess.PIPE,
        text=True,
        timeout=120,
    )
    names = result.stdout.splitlines()
    if not names or not all(SUITE_NAME.fullmatch(name) for name in names):
        raise ValueError(f"invalid regrtest discovery output: {result.stdout[:500]}")
    names = [name.removeprefix("test.") for name in names]
    if len(set(names)) != len(names):
        raise ValueError("duplicate suites in regrtest discovery")
    return names


def read_blocklist(path, names):
    blocked = {}
    for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        name, _, reason = line.partition("#")
        name, reason = name.strip(), reason.strip()
        if not name:
            continue
        if name not in names or name in blocked or not reason:
            raise ValueError(
                f"{path}:{lineno}: unknown, duplicate, or unexplained suite: {name}"
            )
        blocked[name] = reason
    return blocked


def check_required_suites(path, names, blocked):
    required = {
        entry
        for line in path.read_text(encoding="utf-8").splitlines()
        if (entry := line.partition("#")[0].strip())
    }
    if not required:
        raise ValueError("empty WASI baseline")
    missing = required.difference(names)
    if missing:
        raise ValueError(f"missing WASI baseline suites: {', '.join(sorted(missing))}")
    excluded = required.intersection(blocked)
    if excluded:
        raise ValueError(f"blocked WASI baseline suites: {', '.join(sorted(excluded))}")


def run_suite(name, root, timeout):
    with tempfile.TemporaryDirectory(dir=root) as work:
        try:
            result = subprocess.run(
                [*RUN_REGRTEST, "--tempdir", work, name],
                cwd=ROOT,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                encoding="utf-8",
                errors="replace",
                timeout=timeout,
            )
        except subprocess.TimeoutExpired as error:
            output = (error.stdout or b"").decode("utf-8", errors="replace")
            return "timeout", output
        summary = ANSI_COLOR.sub("", result.stdout)
        if result.returncode == 0:
            return successful_suite_state(summary), result.stdout
    # libregrtest can also exit 4 when no cases were selected or run.
    # Do not mistake an unrelated Wasmer exit with status 4 for a skip.
    if result.returncode == 4 and re.search(
        r"^Result: NO TESTS RAN\s*$", summary, re.M
    ):
        return "no tests ran", result.stdout
    return f"failed ({result.returncode})", result.stdout


def successful_suite_state(summary):
    if not TEST_TOTALS.search(summary):
        return "failed (missing test totals)"
    # An atexit callback can still write output after the guest report.
    evidence = re.findall(r"^WASI_LIB_TEST_EXECUTED=([01])$", summary, re.M)
    match evidence:
        case ["1"]:
            return "passed"
        case ["0"]:
            return "no tests ran"
        case []:
            return "failed (missing test execution evidence)"
        case _:
            return "failed (ambiguous test execution evidence)"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--blocklist",
        type=Path,
        default=ROOT / "extra_tests/wasi_lib_exclude.txt",
    )
    parser.add_argument("--jobs", type=int, default=1)
    parser.add_argument("--timeout", type=int, default=120, help="seconds per suite")
    args = parser.parse_args()
    if args.jobs < 1 or args.timeout < 1:
        parser.error("--jobs and --timeout must be positive")

    names = discover()
    blocked = read_blocklist(args.blocklist, set(names))
    check_required_suites(ROOT / "extra_tests/wasi_lib_required.txt", names, blocked)
    for name, reason in sorted(blocked.items()):
        print(f"Blocked {name}: {reason}")
    selected = [name for name in names if name not in blocked]
    if not selected:
        raise ValueError("blocklist removed every discovered suite")
    print(
        f"Discovered {len(names)} suites; running {len(selected)}, blocked {len(blocked)}"
    )

    passed = 0
    skipped = []
    failures = []
    timeouts = []
    retried = 0

    def report(name, state, output, *, retry=False):
        nonlocal passed
        label = "WASI retry" if retry else "WASI"
        print(f"::group::{label} {name}: {state}")
        print(output.rstrip())
        print("::endgroup::", flush=True)
        if state == "passed":
            passed += 1
        elif state == "no tests ran":
            skipped.append(name)
        elif state == "timeout" and not retry and args.jobs > 1:
            timeouts.append(name)
        else:
            failures.append((name, state))

    # Wasmer mounts the checkout, so suite work directories must be in it.
    # These directories separate test state, not privileges; only use trusted tests.
    with tempfile.TemporaryDirectory(dir=ROOT, prefix=".wasi-test-") as work:
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            futures = {
                pool.submit(run_suite, name, work, args.timeout): name
                for name in selected
            }
            for future in as_completed(futures):
                report(futures[future], *future.result())
        # Distinguish slow work on a loaded host from a reproducible hang.
        # Do not retry failed tests or traps.
        for name in sorted(timeouts):
            state, output = run_suite(name, work, 2 * args.timeout)
            if state == "no tests ran":
                state = "timeout (retry ran no tests)"
            report(name, state, output, retry=True)
            retried += state == "passed"

    print(
        f"WASI suites: {passed} passed, {len(skipped)} no tests ran, "
        f"{len(failures)} failed, {len(blocked)} blocked"
    )
    if timeouts:
        print(
            f"Serial timeout retries: {retried}/{len(timeouts)} passed (limit {2 * args.timeout}s)"
        )
    for name in sorted(skipped):
        print(f"No tests ran: {name}")
    for name, state in sorted(failures):
        print(f"{state}: {name}")
    return bool(failures) or not passed


if __name__ == "__main__":
    sys.exit(main())
