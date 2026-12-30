#!/usr/bin/env bash
set -euo pipefail

# Runnable end-to-end walkthrough of Git-style branching & exact state diffs (`ethrex_branch*`).
# Leaves the caller's original active branch untouched and cleans up its temporary branches on exit.
# Start `ethrex fork` first, e.g.:
#   ethrex fork --port 8545

FORK_URL="${1:-http://127.0.0.1:8545}"
RUN_ID="$$"
BASE_BRANCH="demo-base-${RUN_ID}"
BRANCH_A="demo-scenario-a-${RUN_ID}"
BRANCH_B="demo-scenario-b-${RUN_ID}"

CONTRACT="0x000000000000000000000000000000000000c0de"
ALICE="0x000000000000000000000000000000000000a11c"
BOB="0x000000000000000000000000000000000000b0b0"
SLOT0="0x0000000000000000000000000000000000000000000000000000000000000000"
SLOT1="0x0000000000000000000000000000000000000000000000000000000000000001"

# Counter v1: SLOAD(0) + 1 -> SSTORE(0) -> MSTORE(0) -> RETURN(0, 32)
COUNTER_V1="0x6000546001018060005560005260206000f3"
# Counter v2 (upgraded bytecode): SLOAD(0) + 2 -> SSTORE(0) -> MSTORE(0) -> RETURN(0, 32) + STOP
COUNTER_V2="0x6000546002018060005560005260206000f300"

ORIG_BRANCH=""
CREATED_BRANCHES=()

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
print(res if isinstance(res, str) else json.dumps(res, indent=2))
PY
}

assert_tx_ok() {
  local tx_hash="$1"
  local receipt
  receipt="$(rpc eth_getTransactionReceipt "[\"${tx_hash}\"]")"
  python3 - "$tx_hash" "$receipt" <<'PY'
import json, sys
tx_hash, raw = sys.argv[1], sys.argv[2]
r = json.loads(raw)
if not r or r.get("status") != "0x1":
    sys.stderr.write(f"Transaction {tx_hash} failed or missing receipt: {r}\n")
    sys.exit(1)
PY
}

cleanup() {
  if [[ -n "$ORIG_BRANCH" ]]; then
    rpc ethrex_branchCheckout "[\"${ORIG_BRANCH}\"]" >/dev/null 2>&1 || true
  fi
  for (( idx=${#CREATED_BRANCHES[@]}-1; idx>=0; idx-- )); do
    rpc ethrex_branchDelete "[\"${CREATED_BRANCHES[$idx]}\"]" >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

echo "==> Connecting to ethrex fork at ${FORK_URL}"
ORIG_BRANCH="$(rpc ethrex_branchList | python3 -c 'import json,sys; print(next(b["name"] for b in json.load(sys.stdin) if b["active"]))')"
DEV0="$(rpc eth_accounts | python3 -c 'import json,sys; print(json.load(sys.stdin)[0])')"
echo "Active branch preserved: ${ORIG_BRANCH}"

echo "==> Creating isolated demo base branch '${BASE_BRANCH}' and deploying counter v1"
rpc ethrex_branchCreate "[\"${BASE_BRANCH}\", \"${ORIG_BRANCH}\"]" >/dev/null
CREATED_BRANCHES+=("${BASE_BRANCH}")
rpc ethrex_branchCheckout "[\"${BASE_BRANCH}\"]" >/dev/null
rpc evm_setAutomine "[true]" >/dev/null
rpc anvil_setCode "[\"${CONTRACT}\", \"${COUNTER_V1}\"]" >/dev/null
rpc anvil_setStorageAt "[\"${CONTRACT}\", \"${SLOT0}\", \"0x0000000000000000000000000000000000000000000000000000000000000000\"]" >/dev/null

echo "==> Forking '${BRANCH_A}' and '${BRANCH_B}' off '${BASE_BRANCH}'"
rpc ethrex_branchCreate "[\"${BRANCH_A}\", \"${BASE_BRANCH}\"]"
CREATED_BRANCHES+=("${BRANCH_A}")
rpc ethrex_branchCreate "[\"${BRANCH_B}\", \"${BASE_BRANCH}\"]"
CREATED_BRANCHES+=("${BRANCH_B}")

echo "==> Checking out '${BRANCH_A}': fund ALICE, set slot 1 = 0x11, call counter v1 (+1)"
rpc ethrex_branchCheckout "[\"${BRANCH_A}\"]" >/dev/null
rpc anvil_setBalance "[\"${ALICE}\", \"0xde0b6b3a7640000\"]" >/dev/null
rpc anvil_setStorageAt "[\"${CONTRACT}\", \"${SLOT1}\", \"0x0000000000000000000000000000000000000000000000000000000000000011\"]" >/dev/null
TX_A="$(rpc eth_sendTransaction "[{\"from\":\"${DEV0}\",\"to\":\"${CONTRACT}\",\"gas\":\"0x30000\"}]")"
assert_tx_ok "${TX_A}"
VAL_A="$(rpc eth_getStorageAt "[\"${CONTRACT}\", \"${SLOT0}\", \"latest\"]")"
[[ "${VAL_A}" == "0x0000000000000000000000000000000000000000000000000000000000000001" ]] || {
  echo "Unexpected slot 0 on ${BRANCH_A}: ${VAL_A}" >&2; exit 1;
}

echo "==> Checking out '${BRANCH_B}': upgrade to counter v2 (+2), fund BOB, set slot 1 = 0x22, call counter v2"
rpc ethrex_branchCheckout "[\"${BRANCH_B}\"]" >/dev/null
rpc anvil_setCode "[\"${CONTRACT}\", \"${COUNTER_V2}\"]" >/dev/null
rpc anvil_setBalance "[\"${BOB}\", \"0x1bc16d674ec80000\"]" >/dev/null
rpc anvil_setStorageAt "[\"${CONTRACT}\", \"${SLOT1}\", \"0x0000000000000000000000000000000000000000000000000000000000000022\"]" >/dev/null
TX_B="$(rpc eth_sendTransaction "[{\"from\":\"${DEV0}\",\"to\":\"${CONTRACT}\",\"gas\":\"0x30000\"}]")"
assert_tx_ok "${TX_B}"
VAL_B="$(rpc eth_getStorageAt "[\"${CONTRACT}\", \"${SLOT0}\", \"latest\"]")"
[[ "${VAL_B}" == "0x0000000000000000000000000000000000000000000000000000000000000002" ]] || {
  echo "Unexpected slot 0 on ${BRANCH_B}: ${VAL_B}" >&2; exit 1;
}

echo "==> Listing all branches (ethrex_branchList)"
rpc ethrex_branchList

echo "==> Exact state diff: ${BRANCH_A} -> ${BRANCH_B} (balances, bytecode upgrade, storage slots)"
rpc ethrex_branchDiff "[\"${BRANCH_A}\", \"${BRANCH_B}\"]"

if [[ -n "${FORK_ANALYTICS_DB:-}" ]]; then
  python3 "$(dirname "$0")/../streams/duckdb/fork_diff.py" "$BRANCH_A" "$BRANCH_B" \
    --rpc "$FORK_URL" --db "$FORK_ANALYTICS_DB" --backend sqlite
fi

echo "==> Single-arg diff: ${BASE_BRANCH} -> active branch '${BRANCH_B}'"
rpc ethrex_branchDiff "[\"${BASE_BRANCH}\"]"

echo "Done! Restoring original branch '${ORIG_BRANCH}' and deleting demo branches on exit."
