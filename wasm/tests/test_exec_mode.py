def test_eval_mode(wdriver):
    assert wdriver.execute_script("return window.rp.pyEval('1+1')") == 2


def test_exec_mode(wdriver):
    assert wdriver.execute_script("return window.rp.pyExec('1+1')") is None


def test_exec_single_mode(wdriver):
    assert wdriver.execute_script("return window.rp.pyExecSingle('1+1')") == 2
    stdout = wdriver.execute_script(
        """
        let output = "";
        save_output = function(text) {{
            output += text
        }};
        window.rp.pyExecSingle('1+1\\n2+2',{stdout: save_output});
        return output;
        """
    )
    assert stdout == "2\n4\n"


def test_exec_stderr_option(wdriver):
    stderr = wdriver.execute_script(
        """
        let output = "";
        save_output = function(text) {
            output += text
        };
        window.rp.pyExec('import sys; print("err", file=sys.stderr)', {stderr: save_output});
        return output;
        """
    )
    assert stderr == "err\n"


def test_monotonic_clocks_use_browser_time_origin(wdriver):
    result = wdriver.execute_script(
        """
        const first = performance.now();
        const values = window.rp.pyEval(
            "__import__('time').monotonic(), __import__('time').perf_counter(), "
            + "__import__('time').monotonic_ns() / 1e9, "
            + "__import__('time').perf_counter_ns() / 1e9"
        );
        const last = performance.now();
        return [first / 1000, values, last / 1000];
        """
    )
    first, values, last = result
    assert len(values) == 4
    # Allow for the conversion between milliseconds, seconds and nanoseconds.
    assert all(first - 1e-9 <= value <= last + 1e-9 for value in values)
    assert values == sorted(values)


def test_wall_clocks_use_browser_unix_time(wdriver):
    first, values, last = wdriver.execute_script(
        """
        const first = Date.now();
        const values = window.rp.pyEval(
            "(__import__('time').time() * 1000, "
            + "__import__('time').time_ns() // 1000000, "
            + "__import__('time').time_ns() % 1000000 == 0)"
        );
        return [first, values, Date.now()];
        """
    )
    milliseconds, ns_as_milliseconds, whole_milliseconds = values
    # Allow sub-millisecond float rounding and no monotonic-order assumption.
    low, high = sorted((first, last))
    assert low - 1 <= milliseconds <= high + 1
    assert low <= ns_as_milliseconds <= high
    assert whole_milliseconds


def test_buffered_io_retries_python_eintr_callbacks(wdriver):
    wdriver.execute_script(
        "window.rp.pyExec(arguments[0])",
        """
from errno import EINTR, EIO
from io import BufferedReader, BufferedWriter, RawIOBase


class Raw(RawIOBase):
    def __init__(self, error):
        self.error = error
        self.calls = 0
        self.written = bytearray()

    def readable(self):
        return True

    def writable(self):
        return True

    def access(self):
        self.calls += 1
        if self.calls == 1:
            raise self.error

    def readinto(self, buffer):
        self.access()
        buffer[:3] = b"abc"
        return 3

    def write(self, data):
        self.access()
        self.written.extend(data)
        return len(data)


reader_raw = Raw(InterruptedError(EINTR, "retry"))
with BufferedReader(reader_raw, 4) as reader:
    assert reader.read(3) == b"abc"
    assert reader_raw.calls == 2

writer_raw = Raw(InterruptedError(EINTR, "retry"))
with BufferedWriter(writer_raw, 4) as writer:
    assert writer.write(b"abcdef") == 6
    assert writer_raw.calls == 2
assert writer_raw.written == b"abcdef"

error = OSError(EIO, "propagate")
failing_raw = Raw(error)
with BufferedReader(failing_raw, 4) as reader:
    try:
        reader.read(3)
    except OSError as caught:
        assert caught is error
    else:
        raise AssertionError("non-EINTR error was swallowed")
    assert failing_raw.calls == 1
""",
    )
