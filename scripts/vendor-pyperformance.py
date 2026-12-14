#!/usr/bin/env python3
"""Copy the benchmark programs listed in BENCHMARKS, unmodified, from the
pinned python/pyperformance release into benches/pyperformance/, along with
the release's license.

    python3 scripts/vendor-pyperformance.py

CI runs this and fails if it changes anything, so the checked-in ``bm_*``
directories cannot drift from the release. benches/pyperformance/README.md
says why the other upstream benchmarks are absent.
"""

import hashlib
import io
import shutil
import tarfile
import tempfile
import urllib.request
from pathlib import Path

DEST = Path(__file__).resolve().parent.parent / "benches" / "pyperformance"
TAG = "1.14.0"
ARCHIVE = f"https://github.com/python/pyperformance/archive/refs/tags/{TAG}.tar.gz"
ARCHIVE_SHA256 = "2eb90812292522297bb046e589e0876c00ec5b5f49e8653eca39f8fd942840ed"

# Directory names without their ``bm_`` prefix.
BENCHMARKS = (
    "argparse",
    "async_generators",
    "async_tree",
    "asyncio_tcp",
    "barnes_hut",
    "base64",
    "chaos",
    "comprehensions",
    "coroutines",
    "deepcopy",
    "deltablue",
    "fannkuch",
    "float",
    "gc_collect",
    "gc_traversal",
    "generators",
    "go",
    "hexiom",
    "json_dumps",
    "json_loads",
    "logging",
    "mdp",
    "meteor_contest",
    "nbody",
    "nqueens",
    "pathlib",
    "pickle",
    "pidigits",
    "pprint",
    "pyflate",
    "raytrace",
    "regex_compile",
    "regex_dna",
    "regex_effbot",
    "regex_v8",
    "richards",
    "richards_super",
    "scimark",
    "spectral_norm",
    "telco",
    "typing_runtime_protocols",
    "unpack_sequence",
    "xml_etree",
)

# The asyncio_tcp_ssl variant is too slow to measure; drop it and the
# certificate and key only it uses.
EXCLUDED_FILES = (
    "bm_asyncio_tcp/bm_asyncio_tcp_ssl.toml",
    "bm_asyncio_tcp/ssl_cert.pem",
    "bm_asyncio_tcp/ssl_key.pem",
)


def main() -> None:
    with urllib.request.urlopen(ARCHIVE) as response:
        archive = response.read()
    digest = hashlib.sha256(archive).hexdigest()
    if digest != ARCHIVE_SHA256:
        raise SystemExit(f"{ARCHIVE}: SHA-256 is {digest}, expected {ARCHIVE_SHA256}")

    for stale in DEST.glob("bm_*"):
        shutil.rmtree(stale)
    with tempfile.TemporaryDirectory() as tmp:
        with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
            tar.extractall(tmp, filter="data")
        release = Path(tmp, f"pyperformance-{TAG}")
        source = release / "pyperformance" / "data-files" / "benchmarks"
        for name in BENCHMARKS:
            shutil.copytree(source / f"bm_{name}", DEST / f"bm_{name}")
        shutil.copyfile(release / "COPYING", DEST / "COPYING")
    for relative in EXCLUDED_FILES:
        (DEST / relative).unlink()


if __name__ == "__main__":
    main()
