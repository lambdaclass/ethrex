#!/usr/bin/env bash
# Pack a node's datadir, publish it to an S3 bucket and delete snapshots that are no longer needed.
# Made for a timer, for example every 12 hours. See "Publishing on a schedule" in README.md.
#   publish.sh [--dry-run] [--keep N] [--grace-hours N] [other options of `ethrex clone publish`]
#
# Settings come from the environment:
#   SOURCE_DIR    network directory of the node, for example /data/ethrex/mainnet
#   BUCKET_URL    https://<account>.r2.cloudflarestorage.com/<bucket>/<prefix>
#   SIGNING_KEY   Ed25519 private key file, see README.md
#   WORK_DIR      directory with room for two snapshots, only used by this script
#   ETHREX_CLONE_S3_ACCESS_KEY_ID, ETHREX_CLONE_S3_SECRET_ACCESS_KEY
#   STOP_NODE     command that stops the node and returns once it has exited
#   START_NODE    command that starts it again
#   ETHREX        the binary, default: ethrex
set -euo pipefail
: "${SOURCE_DIR:?}" "${BUCKET_URL:?}" "${SIGNING_KEY:?}" "${WORK_DIR:?}"
: "${ETHREX_CLONE_S3_ACCESS_KEY_ID:?}" "${ETHREX_CLONE_S3_SECRET_ACCESS_KEY:?}"
# Leaving these empty is allowed, but has to be said: packing fails while the node runs.
: "${STOP_NODE?set it, or make it empty if the node is already stopped}" "${START_NODE?}"
ethrex=${ETHREX:-ethrex}

mkdir -p "$WORK_DIR"
exec 9>>"$WORK_DIR/publish.lock"
flock -n 9 || { echo "publish.sh: another run is still working" >&2; exit 75; }
objects=$WORK_DIR/objects
rm -rf "$objects"

stopped=
start_node() {
  [ -n "$stopped" ] || return 0
  stopped=
  # The node must not inherit the lock.
  bash -c "$START_NODE" 9>&-
}
trap start_node EXIT
trap 'exit 1' HUP INT TERM

stopped=1
bash -c "$STOP_NODE" 9>&-
# Packing does not need the credentials, and signs only after all its checks passed.
env -u ETHREX_CLONE_S3_ACCESS_KEY_ID -u ETHREX_CLONE_S3_SECRET_ACCESS_KEY \
  "$ethrex" clone pack-dir "$SOURCE_DIR" "$objects" --index --signing-key "$SIGNING_KEY" >&2
start_node

"$ethrex" clone publish "$objects" "$BUCKET_URL" "$@"
# After a failure the objects stay for a look, or for running the last command again.
rm -rf "$objects"
