#!/usr/bin/env bash
set -euo pipefail

# Runnable end-to-end walkthrough of ethrex local fork mode using plain curl.
# Start ethrex first, e.g.:
#   ethrex --network fixtures/genesis/l1.json --datadir memory --p2p.disabled --fork.enabled --fork.port 8546

FORK_URL="${1:-http://127.0.0.1:8546}"
WHALE="0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045"
RECIPIENT="0x000000000000000000000000000000000000dEaD"

rpc() {
  local method="$1"
  local params="${2:-[]}"
  local response
  response="$(curl -fsS -H 'Content-Type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"${method}\",\"params\":${params}}" \
    "$FORK_URL")"
  python3 - "$method" "$response" <<'PY'
import json, sys
method = sys.argv[1]
payload = json.loads(sys.argv[2])
if "error" in payload and payload["error"] is not None:
    sys.stderr.write(f"JSON-RPC error from {method}: {payload['error']}\n")
    sys.exit(1)
if "result" not in payload:
    sys.stderr.write(f"Missing result field from {method}: {payload}\n")
    sys.exit(1)
res = payload["result"]
print(res if isinstance(res, str) else json.dumps(res))
PY
}

echo "==> Connecting to ethrex fork RPC at ${FORK_URL}"
CHAIN_ID="$(rpc eth_chainId)"
BLOCK_NUM="$(rpc eth_blockNumber)"
echo "chainId:      ${CHAIN_ID}"
echo "blockNumber:  ${BLOCK_NUM}"

echo "==> Taking copy-on-write evm_snapshot"
SNAP_ID="$(rpc evm_snapshot)"
echo "snapshotId:   ${SNAP_ID}"

echo "==> Funding & impersonating ${WHALE}"
rpc anvil_setBalance "[\"${WHALE}\", \"0x56bc75e2d63100000\"]" >/dev/null
rpc anvil_impersonateAccount "[\"${WHALE}\"]" >/dev/null

echo "==> Sending 1 ETH from impersonated account to ${RECIPIENT}"
TX_HASH="$(rpc eth_sendTransaction "[{\"from\":\"${WHALE}\",\"to\":\"${RECIPIENT}\",\"value\":\"0xde0b6b3a7640000\"}]")"
echo "txHash:       ${TX_HASH}"
RECEIPT="$(rpc eth_getTransactionReceipt "[\"${TX_HASH}\"]")"
RECIPIENT_BAL="$(rpc eth_getBalance "[\"${RECIPIENT}\", \"latest\"]")"
echo "receipt:      ${RECEIPT}"
echo "recipientBal: ${RECIPIENT_BAL}"

echo "==> Advancing time (+3600s) and mining 3 blocks"
rpc evm_increaseTime "[3600]" >/dev/null
rpc evm_mine '[{"blocks": 3, "interval": 12}]' >/dev/null
MINED_BLOCK_NUM="$(rpc eth_blockNumber)"
echo "blockNumber:  ${MINED_BLOCK_NUM}"

echo "==> Reverting to snapshot ${SNAP_ID}"
REVERTED="$(rpc evm_revert "[\"${SNAP_ID}\"]")"
REVERTED_BLOCK_NUM="$(rpc eth_blockNumber)"
REVERTED_BAL="$(rpc eth_getBalance "[\"${RECIPIENT}\", \"latest\"]")"
echo "reverted:     ${REVERTED}"
echo "blockNumber:  ${REVERTED_BLOCK_NUM}"
echo "recipientBal: ${REVERTED_BAL}"

echo "==> Resetting fork to latest canonical head"
rpc anvil_reset >/dev/null
echo "Done! Canonical node state was never mutated."
