#!/usr/bin/env bash
#
# Checks that every member of the root workspace names the root as its workspace
# when cargo is asked from the member's own manifest. The L1 lint job runs it,
# and it can be run by hand from the repository root:
#
#   .github/scripts/check-workspace-members.sh
#
# Cargo finds a crate's workspace by walking up from the crate to the nearest
# manifest with a `[workspace]` table that does not exclude it. A member that
# sits under another workspace's directory (the crates in `tooling/` are the
# case in point) is claimed by that workspace unless its manifest excludes the
# member. Building from the root hides this, because cargo has the root's
# manifest in hand before it reads the nested one. A project that depends on
# this repository through git does not get that order: there cargo reads such a
# crate with the nested workspace's `version`, or with the root's, depending on
# which manifests it has already read. `cargo install --locked` resolves twice
# in one process and gets one answer each time, so it fails against a lockfile
# that names the other.
set -euo pipefail

root_manifest="$(cargo locate-project --workspace --message-format plain)"
stderr="$(mktemp)"
trap 'rm -f "$stderr"' EXIT
status=0

while IFS= read -r manifest; do
    # Only what cargo prints on stdout is the answer: it may warn on stderr and
    # still name the right workspace.
    if found="$(cargo locate-project --workspace --message-format plain --manifest-path "$manifest" 2>"$stderr")" &&
        [[ "$found" == "$root_manifest" ]]; then
        continue
    fi
    echo "error: ${manifest#"$PWD"/} is a member of the root workspace, but on its own cargo places it elsewhere:" >&2
    { echo "$found"; cat "$stderr"; } | sed '/^$/d; s/^/    /' >&2
    status=1
done < <(cargo metadata --no-deps --format-version 1 | jq -r '.packages[].manifest_path')

if [[ "$status" -ne 0 ]]; then
    echo "help: exclude the crate in the nested workspace's manifest, or take it out of the root workspace" >&2
fi
exit "$status"
