#!/usr/bin/env bash
#
# Prints the zkVM SDK version the stateless-validator guest is built against, for
# use in release asset names, or the ere release tag the guests are pinned to.
#
# The `v` prefix is part of the name: eth-act/ere-guests publishes
# `stateless-validator-<guest>-<zkvm>-v<version>.{elf,vk}` and republishes guest
# ELFs verbatim, so dropping it makes our assets not drop-in for that pipeline.
#
# The SP1 and OpenVM guests reach their SDK through `ere-platform-{sp1,openvm}`,
# so the ere tag in their manifests is not the SDK version. The table below instead
# mirrors what `ere-catalog` resolves at ERE_TAG, and every run first checks the
# manifests still pin that tag — a silent bump cannot mislabel an artifact.
#
# The ZisK guest is crates/guest-program-v2/bin/zisk, which pins `ziskos` and
# `zisk-definitions` directly rather than going through ere. Every run also checks
# that both pin the ZisK version in the table: the ELF links that ziskos, and
# ere's images at ERE_TAG run that ZisK version, so the two must be the same.
#
# The same check is why the release workflow asks for the tag here rather than
# repeating it: the guests are compiled by ere's compiler image and then executed
# under ere's server image, so both have to be the release the manifests pin, and
# a second copy of the version is a second thing to keep in sync. A bare `rev` is
# rejected for the same reason — it cannot be matched against an image tag.
#
# Usage: zkvm-version.sh <zisk|sp1|openvm>   -> v6.9.0    (SDK version)
#        zkvm-version.sh --ere-tag           -> v0.20.0   (git tag)
#        zkvm-version.sh --ere-tag --docker  -> 0.20.0    (image tag, no `v`)

set -euo pipefail

ERE_TAG=v0.20.0

# SDK versions resolved by ere-catalog at ERE_TAG.
zkvm_version() {
    case "$1" in
        zisk)   echo "v1.4.0-alpha" ;;
        sp1)    echo "v6.9.0" ;;
        openvm) echo "v2.1.0-preview" ;;
        *)      echo "unknown zkvm: $1" >&2; return 1 ;;
    esac
}

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BASE="$ROOT/crates/guest-program/stateless-validator"

# The parent is checked alongside the bins because it pins `ere-platform-core`
# while each bin pins its own `ere-platform-<zkvm>`. If they disagree, one guest
# links two ere versions, and checking only the bin being asked about would let
# that through.
MANIFESTS=(
    "$BASE/Cargo.toml"
    "$BASE/bin/sp1/Cargo.toml"
    "$BASE/bin/openvm/Cargo.toml"
)

# The table above is only valid for ERE_TAG; refuse to guess if anything moved.
for manifest in "${MANIFESTS[@]}"; do
    [[ -f $manifest ]] || { echo "no manifest at $manifest" >&2; exit 1; }
    grep -q "tag = \"$ERE_TAG\"" "$manifest" && continue
    {
        echo "ere tag in $manifest does not match ERE_TAG ($ERE_TAG)."
        echo "Every stateless-validator manifest must pin the same ere release,"
        echo "by tag rather than rev. If ere was bumped, update the zkvm_version"
        echo "table in this script to the SDK versions that ere-catalog resolves"
        echo "at the new tag, then update ERE_TAG. .github/scripts/bump-ere.sh does"
        echo "all of this."
    } >&2
    exit 1
done

# The ZisK guest's SDK pins, one `<dep> = { ..., tag = "..." }` line each, trailing
# comment ignored. Matched as literal strings: a `rev`, a `branch`, another tag, a
# second line or another layout fails.
ZISK_MANIFEST="$ROOT/crates/guest-program-v2/bin/zisk/Cargo.toml"
ZISK_SDK=$(zkvm_version zisk)
[[ -f $ZISK_MANIFEST ]] || { echo "no manifest at $ZISK_MANIFEST" >&2; exit 1; }
for dep in ziskos zisk-definitions; do
    lines=$(grep -E "^${dep}[[:space:]]*=" "$ZISK_MANIFEST" || true)
    pin=${lines%%#*}
    if [[ -n $lines && $lines != *$'\n'* && $pin == *"tag = \"$ZISK_SDK\""* &&
        ! $pin =~ [{,][[:space:]]*(rev|branch)[[:space:]]*= ]]; then
        continue
    fi
    {
        echo "$dep in $ZISK_MANIFEST does not pin tag = \"$ZISK_SDK\"."
        echo "crates/guest-program-v2/bin/zisk/Cargo.toml must pin ziskos and"
        echo "zisk-definitions by tag, on one line each, at the ZisK version that"
        echo "\`zkvm_version zisk\` reports ($ZISK_SDK), the one ere-catalog resolves at"
        echo "ERE_TAG ($ERE_TAG). Otherwise the released ELF links a ZisK other than the"
        echo "one ere's images run. A ZisK bump is made by hand together with that"
        echo "crate; see .github/scripts/bump-ere.sh."
    } >&2
    exit 1
done

if [[ ${1:-} == "--ere-tag" ]]; then
    if [[ ${2:-} == "--docker" ]]; then echo "${ERE_TAG#v}"; else echo "$ERE_TAG"; fi
    exit 0
fi

zkvm_version "${1:?usage: zkvm-version.sh <zisk|sp1|openvm>|--ere-tag [--docker]}"
