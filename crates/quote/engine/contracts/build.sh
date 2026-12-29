#!/bin/sh
# Compiles the router, with solc 0.8.33. The settings are part of its address.
set -eu
cd "$(dirname "$0")"
solc --optimize --optimize-runs 1000000 --via-ir --evm-version cancun \
    --metadata-hash none --no-cbor-metadata --bin --bin-runtime Router.sol 2>/dev/null |
    awk '/Router.sol:Router/ { ours = 1; next }
         /^=======/ { ours = 0 }
         ours && /^[0-9a-f]+$/ { print > (++n == 1 ? "Router.init.hex" : "Router.hex") }'
