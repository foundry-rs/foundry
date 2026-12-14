#!/usr/bin/env python3

import json
import os


# A runner target
class Target:
    # GHA runner
    runner_label: str
    # Rust target triple
    target: str
    # SVM Solc target
    svm_target_platform: str
    # Whether CI installs z3 on this target. Without it, the tests that need z3 are excluded.
    z3: bool

    def __init__(
        self, runner_label: str, target: str, svm_target_platform: str, z3: bool
    ):
        self.runner_label = runner_label
        self.target = target
        self.svm_target_platform = svm_target_platform
        self.z3 = z3


# A single test suite to run.
class Case:
    # Name of the test suite.
    name: str
    # Nextest filter expression.
    filter: str
    # Number of partitions to split the test suite into.
    n_partitions: int
    # Whether to run on non-Linux platforms for PRs. All platforms and tests are run on pushes.
    pr_cross_platform: bool

    def __init__(
        self, name: str, filter: str, n_partitions: int, pr_cross_platform: bool
    ):
        self.name = name
        self.filter = filter
        self.n_partitions = n_partitions
        self.pr_cross_platform = pr_cross_platform


# GHA matrix entry
class Expanded:
    name: str
    cache_name: str
    runner_label: str
    target: str
    svm_target_platform: str
    z3: bool
    filter: str
    partition_arg: str
    partition: int

    def __init__(
        self,
        name: str,
        cache_name: str,
        runner_label: str,
        target: str,
        svm_target_platform: str,
        z3: bool,
        filter: str,
        partition_arg: str,
        partition: int,
    ):
        self.name = name
        self.cache_name = cache_name
        self.runner_label = runner_label
        self.target = target
        self.svm_target_platform = svm_target_platform
        self.z3 = z3
        self.filter = filter
        self.partition_arg = partition_arg
        self.partition = partition


is_pr = os.environ.get("EVENT_NAME") == "pull_request"
t_linux_x86 = Target(
    "depot-ubuntu-latest-16", "x86_64-unknown-linux-gnu", "linux-amd64", z3=True
)
t_linux_arm = Target(
    "depot-ubuntu-latest-arm-16", "aarch64-unknown-linux-gnu", "linux-aarch64", z3=True
)
t_macos = Target(
    "depot-macos-latest", "aarch64-apple-darwin", "macosx-aarch64", z3=False
)
t_windows = Target(
    "depot-windows-latest-16", "x86_64-pc-windows-msvc", "windows-amd64", z3=False
)
if is_pr:
    targets = [t_linux_x86]
else:
    targets = [t_linux_x86, t_linux_arm, t_macos, t_windows]

# Tests that run the z3 solver. They fail without it, so targets without z3 exclude them. Symbolic
# CLI tests that need no solver live in `test_cmd::no_z3`, outside this filter.
z3_filter = "test(/test_cmd::symbolic/) | test(=context::symbolic_uses_actual_forge_context) | (package(=foundry-evm-symbolic) & test(/int_encoding_matches_bit_vectors/))"

config = [
    Case(
        name="all",
        filter="!test(/\\bext_integration/)",
        n_partitions=1,
        pr_cross_platform=True,
    ),
    Case(
        name="external",
        filter="package(=forge) & test(/\\bext_integration/)",
        n_partitions=1,
        pr_cross_platform=False,
    ),
]


def main():
    expanded = []
    for target in targets:
        for case in config:
            if is_pr and (not case.pr_cross_platform and target != t_linux_x86):
                continue

            for partition in range(1, case.n_partitions + 1):
                name = case.name
                partition_arg = ""
                if case.n_partitions > 1:
                    s = f"{partition}/{case.n_partitions}"
                    name += f" ({s})"
                    partition_arg = f"count:{s}"

                filter = case.filter
                if not target.z3:
                    filter = f"({filter}) & !({z3_filter})"

                # PRs reuse the corresponding master cache despite their shorter job names.
                cache_name = f"{name} ({target.target})"
                obj = Expanded(
                    name=cache_name if len(targets) > 1 else name,
                    cache_name=cache_name,
                    runner_label=target.runner_label,
                    target=target.target,
                    svm_target_platform=target.svm_target_platform,
                    z3=target.z3,
                    filter=filter,
                    partition_arg=partition_arg,
                    partition=partition,
                )
                expanded.append(vars(obj))

    print_json({"include": expanded})


def print_json(obj):
    print(json.dumps(obj), end="", flush=True)


if __name__ == "__main__":
    main()
