#!/usr/bin/env bash
set -eo pipefail

# Writes a crate group's CHANGELOG.md section; called by bump.sh.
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

# Incremental mode: if the CHANGELOG already has at least one release section, only write the new
# section. This keeps historical sections frozen so we never re-process pre-migration commits (which
# can reference PRs in upstream repos like foundry-rs/foundry, foundry-rs/compilers, etc.).
#
# Full-regen mode: if no prior release exists in the file, generate the entire
# CHANGELOG. Run manually to bootstrap or rebuild from scratch.
if [ -f "$group_root/CHANGELOG.md" ] && grep -q '^## \[[0-9]' "$group_root/CHANGELOG.md"; then
    # Releases made in foundry-core are not in this repository's history: the move back into
    # foundry was squash-merged, and its changes since each group's last release were written into
    # the `## [Unreleased]` sections. Generate entries since the group's last release tag in this
    # history, or since the move for a group not released from here yet.
    migration=781901af26a399510aa2dcfb361976ce3da4cc3f
    tag_pattern=$(sed -n 's/^tag_pattern = "\(.*\)"$/\1/p' "$group_root/cliff.toml")
    base=$(git -C "$root" tag -l --merged HEAD --sort=-v:refname | grep -E "^${tag_pattern}" | head -1 || true)
    base=${base:-$migration}
    if ! git -C "$root" cat-file -e "$base^{commit}" 2>/dev/null; then
        echo "error: $base is not in this checkout; fetch the full history (git fetch --unshallow)" >&2
        exit 1
    fi

    # git-cliff renders nothing without commits, so a placeholder commit, dropped below, keeps the
    # section heading for a group that only has entries carried over in `## [Unreleased]`.
    generated=$(git cliff \
        --repository "$root" \
        --config "$group_root/cliff.toml" \
        --include-path "$crate_glob" \
        --exclude-path "${group_root#"$root/"}/CHANGELOG.md" \
        --exclude-path "${group_root#"$root/"}/cliff.toml" \
        --unreleased \
        --strip all \
        --with-commit "chore: __placeholder__" \
        "${@}" \
        "$base..HEAD")

    # Merge the generated section into the `## [Unreleased]` one, so entries written by hand there
    # are kept and a rerun adds no entry twice: generated entries come first within each group, the
    # generated heading wins when a version is given with --tag, and other lines, such as prose
    # or fenced code, are kept as written. The generated text is read from the environment because
    # `awk -v` would interpret backslashes in it, such as the ones in Windows paths.
    merged=$(generated="$generated" awk '
        # The run of three or more backticks or tildes that starts a fence line, if any.
        function delim(line,   s, c, k) {
            s = line; sub(/^ */, "", s); c = substr(s, 1, 1)
            if (c != "`" && c != "~") return ""
            for (k = 1; substr(s, k + 1, 1) == c; k++);
            return k >= 3 ? substr(s, 1, k) : ""
        }
        function add(line, src,   d) {
            # Fenced code is kept verbatim, so headings and bullets inside it are not parsed. A fence
            # only closes on a bare run of its own character at least as long as its opener, so a
            # shorter fence nested inside a longer one stays code.
            d = delim(line)
            if (fence == "" && d != "") fence = d
            else if (fence != "" && d != "" && substr(d, 1, 1) == substr(fence, 1, 1) &&
                length(d) >= length(fence) && line ~ /^ *[`~]+[ \t]*$/) fence = ""
            else if (fence == "") {
                if (line ~ /^### /) { group = line; fresh = 1; if (!(group in seen)) { seen[group] = 1; order[++n] = group }; return }
                if (line ~ /^## /) { fresh = 1; if (heading == "" || src == "g") heading = line; return }
                if (line == "- __placeholder__" || (line == "" && (src == "g" || fresh))) return
                if (line ~ /^- /) { if ((group, line) in have) return; have[group, line] = 1 }
            }
            fresh = 0
            if (group != "") items[group] = items[group] line "\n"; else notes = notes line "\n"
        }
        function trim(text) { sub(/^\n+/, "", text); sub(/\n+$/, "\n", text); return text }
        BEGIN { k = split(ENVIRON["generated"], lines, "\n"); for (i = 1; i <= k; i++) add(lines[i], "g"); group = ""; fence = "" }
        /^## \[Unreleased\]/ { inside = 1; add($0, "f"); next }
        inside && fence == "" && /^## \[/ { inside = 0 }
        inside { add($0, "f"); next }
        !done && /^## \[[0-9]/ {
            if (heading != "") print heading "\n"
            if (trim(notes) != "") print trim(notes)
            for (i = 1; i <= n; i++) if (trim(items[order[i]]) != "") printf "%s\n\n%s\n", order[i], trim(items[order[i]])
            done = 1
        }
        { print }
    ' "$group_root/CHANGELOG.md")

    if [ "$DRY_RUN" = "true" ]; then
        echo "$merged"
    else
        printf '%s\n' "$merged" > "$group_root/CHANGELOG.md"
    fi
else
    run_unless_dry_run git cliff \
        --repository "$root" \
        --config "$group_root/cliff.toml" \
        --include-path "$crate_glob" \
        "${@}" \
        --output "$group_root/CHANGELOG.md"
fi
