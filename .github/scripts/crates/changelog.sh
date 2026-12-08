#!/usr/bin/env bash
set -eo pipefail

# Writes a crate group's CHANGELOG.md section.
# Environment variables:
#   $DRY_RUN        - "true" to only print what would run
#   $WORKSPACE_ROOT  - the workspace root directory
#   $CRATE_ROOT      - the crate group being released

run_unless_dry_run() {
    if [ "$DRY_RUN" = "true" ]; then
        echo "skipping due to dry run: $*" >&2
    else
        "$@"
    fi
}

root=$WORKSPACE_ROOT
crate=$CRATE_ROOT
crate_glob="${crate#"$root/"}/**"

# Find the crate group root (where cliff.toml lives) by walking up from the crate.
group_root="$crate"
while [ "$group_root" != "$root" ]; do
    if [ -f "$group_root/cliff.toml" ]; then
        break
    fi
    group_root="$(dirname "$group_root")"
done

if [ ! -f "$group_root/cliff.toml" ]; then
    echo "error: no cliff.toml found for $crate" >&2
    exit 1
fi

# Incremental mode: if the CHANGELOG already has at least one release section,
# only prepend the new --unreleased section. This keeps historical sections
# frozen so we never re-process pre-migration commits (which can reference PRs
# in upstream repos like foundry-rs/foundry, foundry-rs/compilers, etc.).
#
# Full-regen mode: if no prior release exists in the file, generate the entire
# CHANGELOG. Run manually to bootstrap or rebuild from scratch.
if [ -f "$group_root/CHANGELOG.md" ] && grep -q '^## \[[0-9]' "$group_root/CHANGELOG.md"; then
    core_root=41b8ef9c84d2298a82134dad6b77f5efc4a9d697
    tag_pattern=$(sed -n 's/^tag_pattern = "\(.*\)"$/\1/p' "$group_root/cliff.toml")
    prev_tag=$(git -C "$root" tag -l --sort=-v:refname | grep -E "^${tag_pattern}" | head -1 || true)
    # Without the previous release's tag, git-cliff would list every commit since the crate was
    # created as unreleased. The tags of releases made from foundry-core are pushed here after the
    # migration; fail instead of writing a wrong section when one is missing.
    if [ -z "$prev_tag" ]; then
        echo "error: no tag matching '$tag_pattern' for the release in $group_root/CHANGELOG.md; fetch tags (git fetch --tags) or push the missing release tag" >&2
        exit 1
    fi

    # Strip any stale `## [Unreleased]` section so it doesn't linger above the
    # new release entry that --prepend is about to insert.
    if grep -q '^## \[Unreleased\]' "$group_root/CHANGELOG.md"; then
        run_unless_dry_run awk '
            /^## \[Unreleased\]/ { skip = 1; next }
            skip && /^## \[/ { skip = 0 }
            !skip { print }
        ' "$group_root/CHANGELOG.md" > "$group_root/CHANGELOG.md.tmp" \
            && run_unless_dry_run mv "$group_root/CHANGELOG.md.tmp" "$group_root/CHANGELOG.md"
    fi

    # Foundry's history from before these crates moved to foundry-core and back also touches their
    # paths, and is reachable from HEAD without being in any release. Skip exactly those commits:
    # the ones that do not descend from foundry-core's root commit, "init workspace". Commits from
    # branches that forked before the previous release and merged after it still descend from it.
    skip=()
    while read -r sha; do
        skip+=(--skip-commit "$sha")
    done < <(comm -23 \
        <(git -C "$root" rev-list "$prev_tag..HEAD" -- "${crate#"$root/"}" | sort) \
        <({ echo "$core_root"; git -C "$root" rev-list --ancestry-path "$core_root..HEAD"; } | sort))

    run_unless_dry_run git cliff \
        --repository "$root" \
        --config "$group_root/cliff.toml" \
        --include-path "$crate_glob" \
        --unreleased \
        "${skip[@]}" \
        "${@}" \
        --prepend "$group_root/CHANGELOG.md"
else
    run_unless_dry_run git cliff \
        --repository "$root" \
        --config "$group_root/cliff.toml" \
        --include-path "$crate_glob" \
        "${@}" \
        --output "$group_root/CHANGELOG.md"
fi
