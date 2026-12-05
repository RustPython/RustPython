import sys


def check_startup_options():
    import os
    import subprocess

    def run(option, env_name, env_value, values, code):
        args = [sys.executable]
        for value in values:
            args.extend(("-X", f"{option}={value}"))
        return subprocess.run(
            [*args, "-c", code],
            env=dict(os.environ, **{env_name: env_value}),
            text=True,
            capture_output=True,
        )

    cpu = "import os; print(os.cpu_count(), os.process_cpu_count())"
    result = run("cpu_count", "PYTHON_CPU_COUNT", "", ["  +2", "3"], cpu)
    assert result.returncode == 0 and result.stdout.strip() == "2 2", result
    result = run("cpu_count", "PYTHON_CPU_COUNT", "3", ["2", "invalid"], cpu)
    assert result.returncode == 0 and result.stdout.strip() == "2 2", result

    context = "import sys; print(int(sys.flags.thread_inherit_context))"
    result = run(
        "thread_inherit_context",
        "PYTHON_THREAD_INHERIT_CONTEXT",
        "1",
        ["0", "1"],
        context,
    )
    assert result.returncode == 0 and result.stdout.strip() == "0", result
    result = run(
        "thread_inherit_context",
        "PYTHON_THREAD_INHERIT_CONTEXT",
        "",
        [" +1", "invalid"],
        context,
    )
    assert result.returncode == 0 and result.stdout.strip() == "1", result
    result = run(
        "thread_inherit_context",
        "PYTHON_THREAD_INHERIT_CONTEXT",
        "invalid",
        ["1"],
        context,
    )
    assert result.returncode == 1, result
    assert "PYTHON_THREAD_INHERIT_CONTEXT=N" in result.stderr, result


if sys.platform not in ("emscripten", "wasi"):
    check_startup_options()
