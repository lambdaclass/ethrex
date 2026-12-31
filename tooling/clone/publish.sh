#!/usr/bin/env bash
# Repack a node's database, make a signed snapshot of the copy, publish it to an S3 bucket and delete
# snapshots that are no longer needed. The node is only stopped while its database is repacked.
# Made for a timer, for example every 12 hours. See "Publishing on a schedule" in README.md.
#   publish.sh [--keep N] [--grace-hours N] [other options of `ethrex clone publish`]
#   publish.sh --start-node   start the node if an earlier run was killed before it could
#
# Settings come from the environment:
#   SOURCE_DIR    network directory of the node, for example /data/ethrex/mainnet
#   NETWORK       network name or genesis file of the node, default: mainnet
#   BUCKET_URL    https://<account>.r2.cloudflarestorage.com/<bucket>/<prefix>
#   SIGNING_KEY   Ed25519 private key file, see README.md
#   WORK_DIR      directory with room for a repacked copy and a snapshot, only used by this script
#   ETHREX_CLONE_S3_ACCESS_KEY_ID, ETHREX_CLONE_S3_SECRET_ACCESS_KEY
#   STOP_NODE     command that stops the node and returns once it has exited
#   START_NODE    command that starts it again
#   ETHREX        the binary, default: ethrex
set -euo pipefail
: "${WORK_DIR:?}"
# Leaving these empty is allowed, but has to be said: repacking fails while the node runs.
: "${STOP_NODE?set it, or make it empty if the node is already stopped}" "${START_NODE?}"
mkdir -p "$WORK_DIR"
marker=$WORK_DIR/node-stopped

# Held by this script and by repacking, which can survive it. A running node must not hold it.
exec 9>>"$WORK_DIR/publish.lock"

# Only the last step needs the credentials.
without_credentials() {
  env -u ETHREX_CLONE_S3_ACCESS_KEY_ID -u ETHREX_CLONE_S3_SECRET_ACCESS_KEY \
    -u ETHREX_CLONE_S3_SESSION_TOKEN "$@"
}
start_node() {
  [ -e "$marker" ] || return 0
  local attempt
  for attempt in 1 2 3 4 5; do
    if without_credentials bash -c "$START_NODE" 9>&-; then
      rm -f "$marker"
      return 0
    fi
    echo "publish.sh: starting the node failed, attempt $attempt of 5" >&2
    sleep "${START_RETRY_SECONDS:-10}"
  done
  echo "publish.sh: THE NODE IS STILL STOPPED" >&2
  return 1
}
if [ "${1:-}" = --start-node ]; then
  # Whoever holds the lock needs the node stopped and starts it later.
  flock -n 9 || exit 0
  start_node
  exit
fi

: "${SOURCE_DIR:?}" "${BUCKET_URL:?}" "${SIGNING_KEY:?}"
: "${ETHREX_CLONE_S3_ACCESS_KEY_ID:?}" "${ETHREX_CLONE_S3_SECRET_ACCESS_KEY:?}"
for option in "$@"; do
  if [ "$option" = --dry-run ]; then
    echo "publish.sh: this would still stop the node and repack. Use: ethrex clone publish OBJECTS BUCKET_URL --dry-run" >&2
    exit 2
  fi
done
ethrex=${ETHREX:-ethrex}
flock -n 9 || { echo "publish.sh: another run is still working" >&2; exit 75; }
objects=$WORK_DIR/objects repacked=$WORK_DIR/repacked
rm -rf "$objects" "$repacked"

trap start_node EXIT
trap 'exit 1' HUP INT TERM
: > "$marker"
without_credentials bash -c "$STOP_NODE" 9>&-
# Clients compute most hashes of a snapshot themselves, but only fast if the state file is in key
# order. A node's own file loses that order over time. This only reads the node's database.
without_credentials "$ethrex" --network "${NETWORK:-mainnet}" --datadir "$(dirname "$SOURCE_DIR")" \
  repack-db "$repacked" >&2
start_node

# Signs only after all checks of the copy passed.
without_credentials "$ethrex" clone pack-dir "$repacked/$(basename "$SOURCE_DIR")" "$objects" \
  --index --signing-key "$SIGNING_KEY" >&2
rm -rf "$repacked"

# After a failure the objects stay until the next run. To repeat only this step by hand:
#   flock -n "$WORK_DIR/publish.lock" ethrex clone publish "$WORK_DIR/objects" "$BUCKET_URL"
"$ethrex" clone publish "$objects" "$BUCKET_URL" "$@"
rm -rf "$objects"
