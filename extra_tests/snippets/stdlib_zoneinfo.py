import io
import os
import struct
import sys
import sysconfig
from zoneinfo import ZoneInfo, reset_tzpath

from testutils import assert_raises

# Minimal TZif v3 data with no transitions and a POSIX rule in the footer.
header = (b"TZif3" + b"\0" * 15 + struct.pack(">6l", 0, 0, 0, 0, 0, 0)) * 2


def zone_from_rule(rule):
    return ZoneInfo.from_file(io.BytesIO(header + b"\n" + rule + b"\n"))


for rule in (b"<>5", b"AAA4<>,M3.2.0/2,M11.1.0/3"):
    assert_raises(ValueError, zone_from_rule, rule)

# Quoting still permits nonempty numeric abbreviations.
assert zone_from_rule(b"<+05>-5").tzname(None) == "+05"

if os.name == "posix" and sys.implementation.name == "rustpython":
    default_tzpath = sysconfig.get_config_var("TZPATH").split(":")
    assert "/usr/share/zoneinfo" in default_tzpath
    if os.path.exists("/usr/share/zoneinfo/Europe/Berlin"):
        # Do not depend on PYTHONTZPATH.
        reset_tzpath(default_tzpath)
        assert str(ZoneInfo("Europe/Berlin")) == "Europe/Berlin"
        reset_tzpath()
