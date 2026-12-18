#!/usr/bin/env bash
set -euo pipefail

# Foundry `cast` walkthrough demonstrating drop-in Anvil compatibility against ethrex --fork.enabled.
# Requires Foundry (`cast`) in PATH and a running ethrex node with `--fork.enabled`.

FORK_URL="${1:-http://127.0.0.1:8546}"
export ETH_RPC_URL="${FORK_URL}"

if ! command -v cast >/dev/null 2>&1; then
  echo "error: Foundry 'cast' not found in PATH (install from https://getfoundry.sh)" >&2
  exit 1
fi

WHALE="0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045"
BOB="0x000000000000000000000000000000000000b0b0"

echo "==> Fork chain ID: $(cast chain-id), block: $(cast block-number)"

SNAP="$(cast rpc evm_snapshot | tr -d '"')"
echo "==> Snapshot ID: ${SNAP}"

cast rpc anvil_setBalance "${WHALE}" 0x56bc75e2d63100000 >/dev/null
cast rpc anvil_impersonateAccount "${WHALE}" >/dev/null

echo "==> Sending 2 ETH from impersonated whale to ${BOB}..."
cast send --unlocked --from "${WHALE}" "${BOB}" --value 2ether >/dev/null
echo "==> Bob balance after transfer: $(cast balance --ether "${BOB}") ETH"

cast rpc evm_increaseTime 3600 >/dev/null
cast rpc evm_mine '{"blocks": 5, "interval": 12}' >/dev/null
echo "==> Fork block after mining 5 blocks: $(cast block-number)"

cast rpc evm_revert "${SNAP}" >/dev/null
echo "==> Reverted to snapshot ${SNAP}: block=$(cast block-number), Bob=$(cast balance --ether "${BOB}") ETH"
