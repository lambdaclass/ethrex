#!/usr/bin/env bash
# Runs the pinned state tests (state-tests.txt) through geth's `evm statetest`
# and `ethrex-evm statetest` and compares their EIP-3155 traces and state roots
# with goevmlab's drivers and comparison. Exits non-zero on any difference.
#
# Usage: run.sh
#
# Environment:
#   GETH_EVM      geth's `evm`; it must be the pinned release. Without it the
#                 pinned release is downloaded and checked against its sha256.
#   ETHREX_EVM    ethrex-evm binary. Without it, it is built (release-fast).
#   FIXTURES_DIR  a directory holding fixtures/state_tests/ of the release in
#                 tooling/ef_tests/.fixtures_url. Without it, that release is
#                 downloaded and only the pinned files are extracted.
#   PER_FILE      subtests run per fixture (default 2).
#   WORK_DIR      scratch directory (default tooling/target/goevmlab-check).
set -euo pipefail

# The geth release fuzz-diff pins (crates/guest-program-v2/fuzz-diff).
GETH_VERSION=1.17.8
GETH_ARCHIVE=geth-alltools-linux-amd64-1.17.8-a5790770
GETH_SHA256=3bcf870a525c815e20713aea238982db6c18ac53d4e8bdcb79109c11b430f911

here=$(cd "$(dirname "$0")" && pwd)
tooling=$(cd "$here/../.." && pwd)
repo=$(cd "$tooling/.." && pwd)
work=${WORK_DIR:-$tooling/target/goevmlab-check}
per_file=${PER_FILE:-2}
mkdir -p "$work"

mapfile -t tests < <(grep -v -e '^#' -e '^[[:space:]]*$' "$here/state-tests.txt")

if [ -z "${GETH_EVM:-}" ]; then
  if [ ! -x "$work/$GETH_ARCHIVE/evm" ]; then
    "$repo/.github/scripts/download.sh" \
      "https://gethstore.blob.core.windows.net/builds/$GETH_ARCHIVE.tar.gz" \
      "$work/$GETH_ARCHIVE.tar.gz"
    echo "$GETH_SHA256  $work/$GETH_ARCHIVE.tar.gz" | sha256sum -c -
    tar -xzf "$work/$GETH_ARCHIVE.tar.gz" -C "$work"
  fi
  GETH_EVM=$work/$GETH_ARCHIVE/evm
fi
if ! "$GETH_EVM" --version | grep -q "version $GETH_VERSION-"; then
  echo "error: $GETH_EVM is not geth $GETH_VERSION: $("$GETH_EVM" --version)" >&2
  exit 2
fi

if [ -z "${ETHREX_EVM:-}" ]; then
  (cd "$tooling" && cargo build --profile release-fast -p ethrex-evm)
  ETHREX_EVM=$tooling/target/release-fast/ethrex-evm
fi

if [ -z "${FIXTURES_DIR:-}" ]; then
  FIXTURES_DIR=$work/fixtures-release
  if [ ! -f "$FIXTURES_DIR/.complete" ] || ! cmp -s "$FIXTURES_DIR/.complete" "$tooling/ef_tests/.fixtures_url"; then
    rm -rf "$FIXTURES_DIR"
    mkdir -p "$FIXTURES_DIR"
    "$repo/.github/scripts/download.sh" "$(cat "$tooling/ef_tests/.fixtures_url")" "$work/fixtures.tar.gz"
    tar -xzf "$work/fixtures.tar.gz" -C "$FIXTURES_DIR" "${tests[@]/#/fixtures/state_tests/}"
    rm "$work/fixtures.tar.gz"
    cp "$tooling/ef_tests/.fixtures_url" "$FIXTURES_DIR/.complete"
  fi
fi

(cd "$here" && go build -o "$work/goevmlab-check" .)

"$work/goevmlab-check" --geth "$GETH_EVM" --ethrex "$ETHREX_EVM" --per-file "$per_file" \
  "${tests[@]/#/$FIXTURES_DIR/fixtures/state_tests/}"
