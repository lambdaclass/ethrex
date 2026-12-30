#!/bin/sh
# Download only the pinned LFS objects, verifying each before installation.
set -eu
cd "$(dirname "$0")"
base=https://media.githubusercontent.com/media/lambdaclass/ethrex/aff30915be23fee314a3f3f86116e75c96095f68/tooling/zkevm_bench/fixtures/blocks
tmp=$(mktemp "./fixture.XXXXXXXX")
trap 'rm -f "$tmp"' EXIT
while read -r digest file; do
    if [ -f "$file" ]; then
        printf '%s  %s\n' "$digest" "$file" | sha256sum -c -
    else
        curl --fail --silent --show-error --location --retry 2 --max-time 120 \
            "$base/cache_mainnet_$file" -o "$tmp"
        printf '%s  %s\n' "$digest" "$tmp" | sha256sum -c -
        mv "$tmp" "$file"
        tmp=$(mktemp "./fixture.XXXXXXXX")
    fi
done < SHA256SUMS
