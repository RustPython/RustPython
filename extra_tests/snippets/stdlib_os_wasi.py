import sys

if sys.platform != "wasi":
    sys.exit(0)

import os
import tempfile
import unittest

from test.test_os.test_posix import PosixTester

# Run canonical cases because the full test_os.test_posix module is not enabled in WASI CI yet.
suite = unittest.TestSuite(
    PosixTester(name) for name in ("test_confstr", "test_sysconf", "test_sched_yield")
)
result = unittest.TextTestRunner(verbosity=2).run(suite)
assert result.wasSuccessful() and result.testsRun == 3 and not result.skipped

# File-descriptor dispatch and the actual return value of sched_yield().
assert os.pathconf in os.supports_fd
with tempfile.TemporaryDirectory() as directory:
    name_max = os.pathconf(directory, "PC_NAME_MAX")
    assert name_max > 0
    assert name_max == os.pathconf(directory, os.pathconf_names["PC_NAME_MAX"])
    with open(os.path.join(directory, "file"), "wb") as file:
        fd = file.fileno()
        assert os.pathconf(fd, "PC_NAME_MAX") == name_max
        assert os.fpathconf(fd, "PC_NAME_MAX") == name_max
try:
    os.pathconf(".", "PC_missing")
except ValueError:
    pass
else:
    raise AssertionError("unrecognized pathconf name accepted")
assert os.sched_yield() is None


def test_wasi_uname():
    import platform

    info = os.uname()
    assert type(info) is os.uname_result
    assert len(info) == 5
    assert tuple(info) == (
        info.sysname,
        info.nodename,
        info.release,
        info.version,
        info.machine,
    )
    assert all(isinstance(field, str) for field in info)
    assert info.sysname.lower() == sys.platform
    assert platform.uname()[:5] == tuple(info)


test_wasi_uname()
