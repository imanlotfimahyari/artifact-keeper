#!/usr/bin/env bash
# Check the pinned AWS-LC versions against the actual, locked preview graph.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
python3 - <<'PY'
from pathlib import Path
import subprocess
import sys
import tomllib

pins = tomllib.loads(Path("fips-module-manifest.toml").read_text())["module"]
graph = subprocess.run(
    [
        "cargo", "tree", "--locked", "-p", "artifact-keeper-backend",
        "--no-default-features", "--features", "fips", "-e", "normal",
        "--prefix", "none", "--format", "{p}",
    ],
    capture_output=True,
    text=True,
)
if graph.returncode:
    sys.exit(f"Could not resolve the locked FIPS preview graph:\n{graph.stderr.strip()}")

versions_by_crate = {}
for line in graph.stdout.splitlines():
    fields = line.split()
    if len(fields) >= 2 and fields[1].startswith("v"):
        versions_by_crate.setdefault(fields[0], set()).add(fields[1][1:])

success = True
for crate, key in (("aws-lc-rs", "aws_lc_rs"), ("aws-lc-fips-sys", "aws_lc_fips_sys")):
    expected = pins.get(key)
    resolved = versions_by_crate.get(crate, set())
    if not expected or resolved != {expected}:
        versions = ", ".join(sorted(resolved)) or "missing"
        print(f"{crate}: manifest pins {expected!r}, resolved {versions}", file=sys.stderr)
        success = False
    else:
        print(f"{crate} {expected} matches the FIPS preview manifest")

sys.exit(0 if success else 1)
PY
