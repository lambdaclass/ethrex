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
# that both pin the ZisK version in the table, and that its Cargo.lock resolves
# both to that tag: the ELF links that ziskos, and ere's images at ERE_TAG run
# that ZisK version, so the two must be the same.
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
ZISK_MANIFEST="$ROOT/crates/guest-program-v2/bin/zisk/Cargo.toml"
ZISK_LOCK="$ROOT/crates/guest-program-v2/bin/zisk/Cargo.lock"

# The table above is only valid for ERE_TAG; refuse to guess if anything moved.
# The manifests and the ZisK lockfile are parsed as TOML (python3 >= 3.11, for
# tomllib), so each pin is read the way Cargo reads it: a comment, a `rev` or
# `branch` beside the tag, another git URL, a `[patch]` or a lockfile resolved
# elsewhere all fail, and the message says which.
python3 - "$ERE_TAG" "$(zkvm_version zisk)" "$ZISK_MANIFEST" "$ZISK_LOCK" "${MANIFESTS[@]}" <<'EOF'
import sys

try:
    import tomllib
except ImportError:
    sys.exit("zkvm-version.sh needs python3 >= 3.11 (tomllib) to read the guest manifests")

ERE_GIT = "https://github.com/eth-act/ere"
ZISK_GIT = "https://github.com/0xPolygonHermez/zisk"
ZISK_DEPS = ("ziskos", "zisk-definitions")
ere_tag, zisk_sdk, zisk_manifest, zisk_lock, *ere_manifests = sys.argv[1:]


def fail(*lines):
    sys.exit("\n".join(lines))


def load(path, what):
    try:
        with open(path, "rb") as f:
            return tomllib.load(f)
    except FileNotFoundError:
        fail(f"no {what} at {path}")
    except tomllib.TOMLDecodeError as err:
        fail(f"{path} is not valid TOML: {err}")


def pin_problems(name, spec, git, tag):
    """What keeps `spec` from being `{ git = <git>, tag = <tag> }` with no other source key."""
    if not isinstance(spec, dict):
        return [f"{name} is not a git dependency"]
    problems = []
    if spec.get("git") != git:
        problems.append(f"{name} has git = {spec.get('git')!r}, not {git!r}")
    if spec.get("tag") != tag:
        problems.append(f"{name} has tag = {spec.get('tag')!r}, not {tag!r}")
    problems += [f"{name} also sets {key}" for key in ("rev", "branch", "path") if key in spec]
    return problems


def is_ere(name, spec):
    package = spec.get("package", "") if isinstance(spec, dict) else ""
    return name.startswith("ere-") or package.startswith("ere-")


for manifest in ere_manifests:
    deps = load(manifest, "manifest").get("dependencies", {})
    ere = {name: spec for name, spec in deps.items() if is_ere(name, spec)}
    problems = [p for name, spec in ere.items() for p in pin_problems(name, spec, ERE_GIT, ere_tag)]
    if not ere:
        problems.append("no ere-* dependency in [dependencies]")
    if problems:
        fail(
            f"ere pins in {manifest} do not match ERE_TAG ({ere_tag}):",
            *(f"  - {p}" for p in problems),
            "Every stateless-validator manifest must pin the same ere release,",
            "by tag rather than rev. If ere was bumped, update the zkvm_version",
            "table in this script to the SDK versions that ere-catalog resolves",
            "at the new tag, then update ERE_TAG. .github/scripts/bump-ere.sh does",
            "all of this.",
        )

zisk = load(zisk_manifest, "manifest")
deps = zisk.get("dependencies", {})
problems = []
for name in ZISK_DEPS:
    if name in deps:
        problems += pin_problems(name, deps[name], ZISK_GIT, zisk_sdk)
    else:
        problems.append(f"{name} is not in [dependencies]")
for source, table in zisk.get("patch", {}).items():
    problems += [f"[patch.{source!r}] overrides {name}" for name in ZISK_DEPS if name in table]
lock = load(zisk_lock, "lockfile")
prefix = f"git+{ZISK_GIT}?tag={zisk_sdk}#"
for name in ZISK_DEPS:
    sources = [p.get("source", "") for p in lock.get("package", []) if p.get("name") == name]
    if len(sources) != 1:
        problems.append(f"Cargo.lock has {len(sources)} {name} packages, not 1")
    elif not sources[0].startswith(prefix):
        problems.append(f"Cargo.lock resolves {name} to {sources[0]!r}, not {prefix}<commit>")
if problems:
    fail(
        f"the ZisK guest ({zisk_manifest}) does not pin ZisK {zisk_sdk}:",
        *(f"  - {p}" for p in problems),
        "crates/guest-program-v2/bin/zisk must pin ziskos and zisk-definitions in",
        f'[dependencies] as {{ git = "{ZISK_GIT}", tag = "{zisk_sdk}" }}',
        "with no rev, branch or [patch], and its Cargo.lock must resolve both to that",
        f"tag. {zisk_sdk} is what `zkvm_version zisk` reports, the ZisK version",
        f"ere-catalog resolves at ERE_TAG ({ere_tag}); otherwise the released ELF links",
        "a ZisK other than the one ere's images run. A ZisK bump is made by hand",
        "together with that crate; see .github/scripts/bump-ere.sh.",
    )
EOF

if [[ ${1:-} == "--ere-tag" ]]; then
    if [[ ${2:-} == "--docker" ]]; then echo "${ERE_TAG#v}"; else echo "$ERE_TAG"; fi
    exit 0
fi

zkvm_version "${1:?usage: zkvm-version.sh <zisk|sp1|openvm>|--ere-tag [--docker]}"
