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

# A version that is already current or already has a changelog section was bumped before; bumping
# it again would relabel unreleased entries as that release or write its section twice.
current="$(cargo metadata --format-version 1 --no-deps --locked |
    jq -r --arg name "${packages[1]}" '.packages[] | select(.name == $name) | .version')"
if [[ "$VERSION" == "$current" ]]; then
    echo "error: $GROUP is already at $VERSION; pick the next version" >&2
    exit 1
fi
if grep -qF "## [${VERSION}]" "crates/$GROUP/CHANGELOG.md"; then
    echo "error: crates/$GROUP/CHANGELOG.md already has a section for $VERSION" >&2
    exit 1
fi

# Advisory: shows whether the changes since the last release need a minor or a patch bump.
if command -v cargo-semver-checks >/dev/null; then
    cargo semver-checks "${packages[@]}" ||
        echo "warning: semver-checks reported breaking changes; bump the minor version" >&2
else
    echo "note: install cargo-semver-checks to check the bump against the last release" >&2
fi

# Write the changelog first: it is the step that needs the full history, so a failure there changes
# no manifest. If a later step fails, restore the changelog, every manifest, and the lockfile, since
# `cargo release version` can write some of them before failing, so a retry starts over.
backup="$(mktemp)"
git ls-files -z '*Cargo.toml' Cargo.lock "crates/$GROUP/CHANGELOG.md" | tar --null -T - -cf "$backup"
trap 'tar -xf "$backup"; rm -f "$backup"' ERR
WORKSPACE_ROOT="$root" CRATE_ROOT="$root/crates/$GROUP" \
    .github/scripts/crates/changelog.sh --tag "${GROUP}-v${VERSION}"

# Also updates the version requirements of in-workspace dependents, such as block-explorers'
# requirement on foundry-compilers.
cargo release version "$VERSION" "${packages[@]}" --execute --no-confirm
trap - ERR
rm -f "$backup"

echo "Bumped $GROUP to $VERSION. Review crates/$GROUP/CHANGELOG.md and commit with the release prep."
