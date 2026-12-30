#!/usr/bin/env bash
set -euo pipefail

# Shared, trusted TLA+ TLC launcher used by both `verify_tla.sh` and
# `planted/check_planted.sh`.
#
# Security & hygiene:
#   - NEVER executes JARs from world-writable `/tmp`.
#   - Canonicalizes all explicit paths BEFORE changing directories.
#   - Distinguishes missing TLC (exit 127) from invalid explicit `TLC_BIN` /
#     `TLA2TOOLS_JAR` configuration (exit 2 — fails hard even when REQUIRE_TLC=0).
#   - Uses a private temporary directory for both `-metadir` and `java.io.tmpdir`,
#     always cleaned up via an EXIT trap (never `exec`).
#
# Usage:
#   run_tlc.sh --probe
#   run_tlc.sh <spec.tla> <spec.cfg> [extra tlc args...]

canonicalize_file() {
    local target="$1"
    if command -v realpath >/dev/null 2>&1; then
        realpath "$target"
    else
        python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$target"
    fi
}

reject_tmp_jar() {
    local jar_abs="$1"
    case "$jar_abs" in
        /tmp|/tmp/*|/var/tmp|/var/tmp/*)
            echo "ERROR: refusing to execute TLA2TOOLS_JAR inside world-writable temp dir: $jar_abs" >&2
            return 2
            ;;
    esac
}

resolve_tlc_mode() {
    if [[ -n "${TLC_BIN:-}" ]]; then
        if [[ ! -x "${TLC_BIN}" ]]; then
            echo "ERROR: explicit TLC_BIN=${TLC_BIN} does not exist or is not executable" >&2
            return 2
        fi
        printf 'bin:%s\n' "$(canonicalize_file "${TLC_BIN}")"
        return 0
    fi
    if [[ -n "${TLA2TOOLS_JAR:-}" ]]; then
        if [[ ! -f "${TLA2TOOLS_JAR}" ]]; then
            echo "ERROR: explicit TLA2TOOLS_JAR=${TLA2TOOLS_JAR} does not exist" >&2
            return 2
        fi
        if ! command -v java >/dev/null 2>&1; then
            echo "ERROR: explicit TLA2TOOLS_JAR is set but java is not on PATH" >&2
            return 2
        fi
        local jar_abs
        jar_abs="$(canonicalize_file "${TLA2TOOLS_JAR}")"
        reject_tmp_jar "$jar_abs"
        printf 'jar:%s\n' "$jar_abs"
        return 0
    fi
    if command -v tlc >/dev/null 2>&1; then
        printf 'bin:%s\n' "$(canonicalize_file "$(command -v tlc)")"
        return 0
    fi
    local nix_tlc
    nix_tlc="$(ls -1 /nix/store/*-tlaplus-*/bin/tlc 2>/dev/null | head -n 1 || true)"
    if [[ -n "$nix_tlc" && -x "$nix_tlc" ]]; then
        printf 'bin:%s\n' "$(canonicalize_file "$nix_tlc")"
        return 0
    fi
    return 127
}

if [[ "${1:-}" == "--probe" ]]; then
    resolve_tlc_mode >/dev/null
    exit $?
fi

if [[ $# -lt 2 ]]; then
    echo "Usage: $0 <spec.tla> <spec.cfg> [extra tlc args...]" >&2
    exit 2
fi

SPEC_ABS="$(canonicalize_file "$1")"
CFG_ABS="$(canonicalize_file "$2")"
shift 2

if [[ ! -f "$SPEC_ABS" ]]; then
    echo "ERROR: TLA+ spec not found: $SPEC_ABS" >&2
    exit 2
fi
if [[ ! -f "$CFG_ABS" ]]; then
    echo "ERROR: TLA+ config not found: $CFG_ABS" >&2
    exit 2
fi

MODE="$(resolve_tlc_mode)"
SPEC_DIR="$(dirname "$SPEC_ABS")"
SPEC_FILE="$(basename "$SPEC_ABS")"

# Run inside a subshell with an EXIT trap (no `exec`) so scratch dir is ALWAYS removed.
(
    SCRATCH_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ethrex-tlc.XXXXXX")"
    SCRATCH_ABS="$(cd "$SCRATCH_DIR" && pwd -P)"
    mkdir -p "$SCRATCH_ABS/meta" "$SCRATCH_ABS/tmp"
    trap 'rm -rf "$SCRATCH_ABS"' EXIT

    export TMPDIR="$SCRATCH_ABS/tmp"
    # Append AFTER inherited JAVA_TOOL_OPTIONS so the private tmpdir property wins!
    export JAVA_TOOL_OPTIONS="${JAVA_TOOL_OPTIONS:+$JAVA_TOOL_OPTIONS }-Djava.io.tmpdir=$SCRATCH_ABS/tmp"
    cd "$SPEC_DIR"
    case "$MODE" in
        bin:*)
            BIN="${MODE#bin:}"
            "$BIN" -workers auto -metadir "$SCRATCH_ABS/meta" -config "$CFG_ABS" "$SPEC_FILE" "$@"
            ;;
        jar:*)
            JAR="${MODE#jar:}"
            java -Djava.io.tmpdir="$SCRATCH_ABS/tmp" -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
                -workers auto -metadir "$SCRATCH_ABS/meta" -config "$CFG_ABS" "$SPEC_FILE" "$@"
            ;;
    esac
)
