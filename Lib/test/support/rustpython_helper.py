"""RustPython-specific test markers, not part of the public unittest API."""

import sys
import unittest


def expectedFailureIf(condition, reason):
    assert reason.startswith("TODO: RUSTPYTHON")
    if condition:
        return unittest.expectedFailure
    return lambda x: x


def expectedFailureIfWindows(reason):
    return expectedFailureIf(sys.platform == "win32", reason)


def expectedSuccess(test_item):
    test_item.__unittest_expecting_failure__ = False
    return test_item
