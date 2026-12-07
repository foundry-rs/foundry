#!/usr/bin/env bash
set -euo pipefail

# Bumps a crate group's version and writes its CHANGELOG.md section, for the Foundry release prep
# PR. Nothing is tagged, pushed, or published: once the Foundry release is finalized,
# .github/workflows/release-crates.yml publishes every crate version not on crates.io yet.
#
# Usage: bump.sh <block-explorers|compilers|fork-db|wallets> <version>

GROUP="${1:?usage: bump.sh <block-explorers|compilers|fork-db|wallets> <version>}"
VERSION="${2:?usage: bump.sh <block-explorers|compilers|fork-db|wallets> <version>}"

root="$(git rev-parse --show-toplevel)"
cd "$root"

packages=()
for package in $(.github/scripts/crates/release-group.sh "$GROUP"); do
    packages+=(-p "$package")
done

# Advisory: shows whether the changes since the last release need a minor or a patch bump.
if command -v cargo-semver-checks >/dev/null; then
    cargo semver-checks "${packages[@]}" ||
        echo "warning: semver-checks reported breaking changes; bump the minor version" >&2
else
    echo "note: install cargo-semver-checks to check the bump against the last release" >&2
fi

# Also updates the version requirements of in-workspace dependents, such as block-explorers'
# requirement on foundry-compilers.
cargo release version "$VERSION" "${packages[@]}" --execute --no-confirm

WORKSPACE_ROOT="$root" CRATE_ROOT="$root/crates/$GROUP" \
    .github/scripts/crates/changelog.sh --tag "${GROUP}-v${VERSION}"

echo "Bumped $GROUP to $VERSION. Review crates/$GROUP/CHANGELOG.md and commit with the release prep."
