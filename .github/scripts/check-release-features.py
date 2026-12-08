#!/usr/bin/env python3
"""Checks that every release build uses the same Cargo features.

`release.yml` is the source of truth. `docker-publish.yml` and the default `FEATURES` that the root
`Makefile` selects on Windows and on other hosts must match it; only non-Windows hosts may add
`jemalloc`. Make itself evaluates the `Makefile`, so platform guards and comments are honored.

Usage:
    ./.github/scripts/check-release-features.py
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PRINT_FEATURES = "print-release-features:\n\t@echo $(FEATURES)\n"


def split(value: str) -> set[str]:
    return set(re.split(r"[,\s]+", value.strip())) - {""}


def workflow_features(path: Path) -> list[set[str]]:
    """Returns the feature set of every `RUST_FEATURES:` entry, without trailing comments."""
    values = re.findall(r"^\s*RUST_FEATURES:\s*(.*?)\s*(?:\s#.*)?$", path.read_text(), re.M)
    return [split(value.strip("\"'")) for value in values]


def make_features(root: Path, os: str) -> set[str]:
    """Returns the default `FEATURES` Make selects in `root` when `OS` is `os`."""
    out = subprocess.run(
        ["make", "-s", "-f", "Makefile", "-f", "-", f"OS={os}", "print-release-features"],
        cwd=root, input=PRINT_FEATURES, capture_output=True, text=True, check=True,
        env={"PATH": "/usr/bin:/bin"},
    )
    return split(out.stdout)


def check(root: Path = ROOT) -> list[str]:
    release = workflow_features(root / ".github/workflows/release.yml")
    docker = workflow_features(root / ".github/workflows/docker-publish.yml")
    errors = [
        f"{name}: expected 1 RUST_FEATURES entry, found {len(found)}"
        for name, found in (("release.yml", release), ("docker-publish.yml", docker))
        if len(found) != 1
    ]
    if errors:
        return errors

    builds = [
        ("docker-publish.yml", docker[0]),
        ("Makefile (Windows)", make_features(root, "Windows_NT")),
        ("Makefile", make_features(root, "Linux") - {"jemalloc"}),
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
