#!/usr/bin/env python3
"""Checks that every release build uses the same Cargo features.

`release.yml` is the source of truth. `docker-publish.yml` and both default `FEATURES` lines in the
root `Makefile` must match it. The `Makefile` lists the Windows default first, then the
non-Windows default, which may add `jemalloc`.

Usage:
    ./.github/scripts/check-release-features.py
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW_FEATURES = r"^\s*RUST_FEATURES:\s*(.+)$"


def feature_sets(path: Path, pattern: str) -> list[set[str]]:
    """Returns the feature set of every line in `path` that matches `pattern`."""
    lines = re.findall(pattern, path.read_text(), re.MULTILINE)
    return [set(re.split(r"[,\s]+", line.strip())) for line in lines]


def check(root: Path = ROOT) -> list[str]:
    errors = []
    release = feature_sets(root / ".github/workflows/release.yml", WORKFLOW_FEATURES)
    docker = feature_sets(root / ".github/workflows/docker-publish.yml", WORKFLOW_FEATURES)
    make = feature_sets(root / "Makefile", r"^\s*FEATURES \?= (.+)$")
    for name, found, expected in (
        ("release.yml", release, 1),
        ("docker-publish.yml", docker, 1),
        ("Makefile", make, 2),
    ):
        if len(found) != expected:
            errors.append(f"{name}: expected {expected} feature lists, found {len(found)}")
    if errors:
        return errors

    windows, unix = make
    builds = [
        ("docker-publish.yml", docker[0]),
        ("Makefile (Windows)", windows),
        ("Makefile", unix - {"jemalloc"}),
    ]
    for name, features in builds:
        if features != release[0]:
            errors.append(
                f"{name}: features differ from release.yml: "
                f"missing {sorted(release[0] - features)}, extra {sorted(features - release[0])}"
            )
    return errors


if __name__ == "__main__":
    errors = check()
    for error in errors:
        print(error, file=sys.stderr)
    sys.exit(1 if errors else 0)
