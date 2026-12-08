#!/usr/bin/env bash
set -euo pipefail

# Plans a crates release from the checked-out commit: every crate whose manifest version is not on
# crates.io yet is published, and each group with such a crate gets a `<group>-vX.Y.Z` tag. A group
# whose CHANGELOG.md has no section for its version is held back.
# Writes `packages=...` and `tags=...` to `$GITHUB_OUTPUT` and a summary to `$GITHUB_STEP_SUMMARY`
# when they are set, otherwise to stdout and stderr.

CRATE_GROUPS=(compilers block-explorers fork-db wallets)
migration=781901af26a399510aa2dcfb361976ce3da4cc3f
scripts="$(dirname "$0")"
summary="${GITHUB_STEP_SUMMARY:-/dev/stderr}"
output="${GITHUB_OUTPUT:-/dev/stdout}"
metadata="$(cargo metadata --format-version 1 --no-deps --locked)"

published() {
    local status
    status="$(curl -sS -o /dev/null -w '%{http_code}' \
        -A "foundry-rs/foundry release-crates (https://github.com/foundry-rs/foundry)" \
        "https://crates.io/api/v1/crates/$1/$2")"
    case "$status" in
        200) return 0 ;;
        404) return 1 ;;
        *) echo "error: crates.io returned HTTP $status for $1@$2" >&2; exit 1 ;;
    esac
}

packages=()
tags=()
warnings=()
{
    echo "### Crates release from \`$(git rev-parse --short HEAD)\`"
    echo
    echo "| Crate | Version | Action |"
    echo "| --- | --- | --- |"
} >>"$summary"
for group in "${CRATE_GROUPS[@]}"; do
    version=""
    pending=0
    group_packages=()
    for package in $("$scripts/release-group.sh" "$group"); do
        v="$(jq -r --arg name "$package" '.packages[] | select(.name == $name) | .version' <<<"$metadata")"
        if [[ -z "$v" ]]; then
            echo "error: ${package} is not a workspace member" >&2
            exit 1
        fi
        if [[ -n "$version" && "$v" != "$version" ]]; then
            echo "error: ${package} is ${v}, but the rest of the ${group} group is ${version}" >&2
            exit 1
        fi
        version="$v"
        if published "$package" "$version"; then
            echo "| \`$package\` | $version | already on crates.io |" >>"$summary"
        else
            group_packages+=("$package")
            pending=1
        fi
    done

    tag="${group}-v${version}"
    if [[ $pending == 1 ]] && ! grep -qF "## [${version}]" "crates/$group/CHANGELOG.md"; then
        # Bump helpers write this section; a version bumped by hand is held back until it exists.
        warnings+=("crates/$group/CHANGELOG.md has no section for $version; $group is not released.")
        for package in "${group_packages[@]}"; do
            echo "| \`$package\` | $version | held back: no changelog section |" >>"$summary"
        done
    elif [[ $pending == 1 ]]; then
        if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
            echo "error: tag $tag already exists, but $group $version is not fully on crates.io" >&2
            exit 1
        fi
        tags+=("$tag")
        packages+=("${group_packages[@]}")
        for package in "${group_packages[@]}"; do
            echo "| \`$package\` | $version | **publish** |" >>"$summary"
        done
    elif ! git rev-parse -q --verify "refs/tags/$tag" >/dev/null &&
        grep -qF "## [${version}](https://github.com/foundry-rs/foundry/tree/" "crates/$group/CHANGELOG.md"; then
        # Published by an earlier run whose tag job failed. Only a person knows which release's
        # commit that was, and tagging the current one would hide the changes in between from the
        # next changelog. Versions released from foundry-core link there and have no tag here.
        warnings+=("$group $version is on crates.io but $tag does not exist; tag the commit it was released from.")
    else
        # The crates moved here in a squash-merge, so a group not released from here yet compares
        # against that commit.
        base="$tag"
        git rev-parse -q --verify "refs/tags/$tag" >/dev/null || base="$migration"
        if ! git diff --quiet "$base" HEAD -- "crates/$group"; then
            # Not an error: the changes ship with the next release that bumps the group.
            warnings+=("crates/$group changed since $group $version without a version bump; it is not released.")
        fi
    fi
done

for warning in "${warnings[@]}"; do
    echo "::warning::$warning"
    printf '\n> %s\n' "$warning" >>"$summary"
done

echo "packages=${packages[*]}" >>"$output"
echo "tags=${tags[*]}" >>"$output"
