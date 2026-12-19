#!/usr/bin/env bash
set -euo pipefail

# Planted-bug kill matrix for the Hegotá execution-layer invariants.
#
# Every invariant of `soundness/invariants.toml` is one test of the
# `ethrex-soundness-hegota` package. An invariant that declares a `mutation` names
# a patch in `planted/hegota/` that plants one regression in the production code
# and the test that must kill it:
#
#   Invariant: CLM-001          the invariant the patch breaks
#   Test: claims::claim_...     <test target>::<test function>, as registered
#   Profiles: tco [portable]    the dispatcher profiles the patch must be killed in
#   Survives: portable          (optional) profiles where the test must still pass,
#                               for a patch that only reaches one dispatcher
#   Expect: CLM-001             text the failing assertion must print, starting
#                               with the invariant's `diagnostic`
#
# The matrix runs on a disposable `git worktree` of HEAD with its own
# CARGO_TARGET_DIR, both removed on exit, so the working tree and any inherited
# target directory are never touched. The registry and the patches are read from
# that worktree, so the matrix checks exactly what HEAD commits:
#
#   1. Registry: no invariant ID is declared twice, the patches in
#      `planted/hegota/` and the mutations the invariants declare are the same
#      set, one patch per invariant, and every header matches its invariant. Any
#      difference is an error, whatever patches are selected.
#   2. Control: every registered test passes, by name, in each of its profiles.
#   3. Each patch is applied, the named test is compiled and run alone, and the
#      patch is reverted. KILLED requires the exit status of a failed test run,
#      exactly that one test failing, and the `Expect:` text in the message of a
#      panic of the test's own thread, in the test's own output block. Text the
#      test printed outside that message, or another thread's panic, does not
#      count, and more than one panic of a thread named after the test is an
#      ERROR, as the test's own cannot be told apart. A patch that does not
#      apply, a compile error, a timeout or any other failure is an ERROR, never
#      a kill.
#   4. Control: the reverted worktree is clean and the tests pass again.
#
# Usage: check_hegota.sh [ID ...]   (no IDs: every declared patch)
#        check_hegota.sh --self-test (the registry and verdict checks on
#                                     synthetic inputs; builds nothing)
#
# Profiles: `tco` is the tail-call dispatcher the node ships (the package's
# default features); `portable` is `--no-default-features`.

PLANTED_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
SOUNDNESS_DIR="$(cd "$PLANTED_DIR/.." && pwd -P)"
REPO_ROOT="$(git -C "$SOUNDNESS_DIR" rev-parse --show-toplevel)"
PACKAGE="ethrex-soundness-hegota"
TEST_TIMEOUT="${HEGOTA_PLANTED_TIMEOUT:-3600}"
# The exit status of `cargo test` when a test fails.
TEST_FAILED_STATUS=101

die() {
    echo "ERROR: $*" >&2
    exit 1
}

# load_registry <invariants.toml> <patch dir> <registry out> <mutations out>
#
# Writes `<id> <target> <function> <profile>` for every registered test and
# profile, and `<id>\t<target>\t<function>\t<expect>\t<profiles>\t<survives>` for
# every declared mutation. Fails unless the declared mutations and the patch files
# are the same set and every patch header matches its invariant.
load_registry() {
    python3 - "$1" "$2" "$PACKAGE" "$3" "$4" <<'PY'
import os, sys, tomllib

invariants_path, patch_dir, package, registry_out, mutations_out = sys.argv[1:]
errors = []
with open(invariants_path, "rb") as f:
    data = tomllib.load(f)

seen = {}
ids = set()
registry = []
declared = {}
for inv in data["invariant"]:
    iid = inv["id"]
    if iid in ids:
        errors.append(f"{iid}: declared twice")
        continue
    ids.add(iid)
    if inv["package"] != package:
        continue
    target, function = inv["test"].split("::")
    if seen.setdefault(function, target) != target:
        errors.append(f"test function {function} is registered under two targets")
    for profile in inv["profiles"]:
        if profile not in ("tco", "portable"):
            errors.append(f"{iid}: unknown profile {profile}")
        registry.append(f"{iid} {target} {function} {profile}")
    mutation = inv.get("mutation")
    if mutation is None:
        if "diagnostic" in inv:
            errors.append(f"{iid}: a diagnostic without a mutation")
        continue
    if mutation != f"planted/hegota/{iid}.patch":
        errors.append(f"{iid}: declares {mutation}, not planted/hegota/{iid}.patch")
        continue
    if not inv.get("diagnostic"):
        errors.append(f"{iid}: a mutation without a diagnostic")
        continue
    declared[iid] = inv

on_disk = {
    name[: -len(".patch")]
    for name in os.listdir(patch_dir)
    if name.endswith(".patch")
}
for iid in sorted(set(declared) - on_disk):
    errors.append(f"{iid}: declared patch planted/hegota/{iid}.patch is missing")
for iid in sorted(on_disk - set(declared)):
    errors.append(f"planted/hegota/{iid}.patch: no invariant declares it")

mutations = []
for iid in sorted(set(declared) & on_disk):
    inv = declared[iid]
    header = {}
    with open(os.path.join(patch_dir, f"{iid}.patch"), encoding="utf-8") as f:
        for line in f:
            if line.startswith("diff --git "):
                break
            key, sep, value = line.rstrip("\n").partition(": ")
            if sep and key not in header:
                header[key] = value
    target, function = inv["test"].split("::")
    profiles = header.get("Profiles", "").split()
    survives = header.get("Survives", "").split()
    if header.get("Invariant") != iid:
        errors.append(f"{iid}: header names invariant {header.get('Invariant')!r}")
    if header.get("Test") != inv["test"]:
        errors.append(f"{iid}: header names test {header.get('Test')!r}, not {inv['test']}")
    expect = header.get("Expect", "")
    if not expect.startswith(inv["diagnostic"]):
        errors.append(f"{iid}: header expects {expect!r}, not the diagnostic {inv['diagnostic']!r}")
    if not profiles or not set(profiles) <= set(inv["profiles"]):
        errors.append(f"{iid}: header profiles {profiles} are not registered profiles {inv['profiles']}")
    if not set(survives) <= set(inv["profiles"]) or set(survives) & set(profiles):
        errors.append(f"{iid}: header survives {survives} is not a registered profile the patch is not killed in")
    mutations.append("\t".join([iid, target, function, expect, " ".join(profiles), " ".join(survives)]))

if not registry:
    errors.append(f"no invariant of {package}")
if errors:
    sys.exit("\n".join(errors))
with open(registry_out, "w") as f:
    f.write("".join(line + "\n" for line in registry))
with open(mutations_out, "w") as f:
    f.write("".join(line + "\n" for line in mutations))
PY
}

# verdict <log> <exit status> <function> <expect>
#
# Prints `KILLED`, `SURVIVED` or `ERROR`, a tab and a detail, for one run of the
# test `function` with a patch applied.
verdict() {
    local log="$1" status="$2" function="$3" expect="$4" block message
    if [[ "$status" -eq 0 ]]; then
        if grep -Fxq "test $function ... ok" "$log"; then
            printf 'SURVIVED\t%s passed\n' "$function"
        else
            printf 'ERROR\texit status 0 without a passing run of %s\n' "$function"
        fi
        return
    fi
    if [[ "$status" -ne "$TEST_FAILED_STATUS" ]]; then
        printf 'ERROR\texit status %s is not a failed test run\n' "$status"
        return
    fi
    if ! grep -Fxq "test $function ... FAILED" "$log"; then
        printf 'ERROR\tno failing run of %s (%s)\n' "$function" \
            "$(grep -m 1 -E '^error(\[|:)' "$log" || tail -n 1 "$log")"
        return
    fi
    if ! grep -Eq '^test result: FAILED\. 0 passed; 1 failed;' "$log"; then
        printf 'ERROR\t%s was not the one test that failed\n' "$function"
        return
    fi
    # The test's own output: from its `---- <name> stdout ----` line to the next
    # test's block or the closing `failures:` list.
    block="$(awk -v start="---- $function stdout ----" '
        $0 == start { inside = 1; next }
        inside && ($0 == "failures:" || /^---- .* stdout ----$/) { exit }
        inside { print }
    ' "$log")"
    # A panic of the test's own thread, named after the test, opens with
    # `thread '<name>' panicked at <location>:` (newer toolchains print the
    # thread's id after its name); its message is the lines after that, up to
    # the backtrace note or the next panic. A thread the test spawns can take
    # the same name, so the block must hold exactly one such panic.
    local own_panic="^thread '$function'( [(][0-9]+[)])? panicked at " panics
    panics="$(grep -Ec "$own_panic" <<<"$block" || true)"
    if [[ "$panics" -eq 0 ]]; then
        printf 'ERROR\t%s failed without a panic of its own thread\n' "$function"
        return
    fi
    if [[ "$panics" -gt 1 ]]; then
        printf 'ERROR\t%s failed with %s panics of threads named after the test\n' \
            "$function" "$panics"
        return
    fi
    message="$(awk -v own="$own_panic" '
        $0 ~ own { inside = 1; next }
        /^thread .* panicked at / || /^note: run with `RUST_BACKTRACE=/ || /^stack backtrace:$/ {
            inside = 0
            next
        }
        inside { print }
    ' <<<"$block")"
    if ! grep -Fq -- "$expect" <<<"$message"; then
        printf 'ERROR\t%s failed without the expected assertion in its panic message (%s)\n' \
            "$function" "$expect"
        return
    fi
    printf 'KILLED\t%s\n' "$(grep -F -m 1 -- "$expect" <<<"$message" | sed 's/^ *//' | cut -c 1-110)"
}

# The registry and verdict checks on synthetic inputs: each failure mode they
# exist for must be reported, and a real kill must count.
self_test() {
    local dir checks=0
    dir="$(mktemp -d "${TMPDIR:-/tmp}/ethrex-hegota-planted-self-test.XXXXXX")"
    # shellcheck disable=SC2064
    trap "rm -rf '$dir'" EXIT
    mkdir -p "$dir/hegota"
    cat >"$dir/invariants.toml" <<'TOML'
[[invariant]]
id = "AAA-001"
package = "ethrex-soundness-hegota"
test = "alpha::kills"
profiles = ["tco", "portable"]
mutation = "planted/hegota/AAA-001.patch"
diagnostic = "AAA-001"

[[invariant]]
id = "AAA-002"
package = "ethrex-soundness-hegota"
test = "alpha::no_mutation"
profiles = ["tco"]
TOML
    patch_file() {
        printf 'Invariant: AAA-001\nTest: %s\nProfiles: tco\nExpect: %s\n\ndiff --git a/x b/x\n' \
            "$1" "$2" >"$dir/hegota/AAA-001.patch"
    }
    expect_registry() {
        local want="$1" name="$2"
        if load_registry "$dir/invariants.toml" "$dir/hegota" "$dir/r" "$dir/m" 2>"$dir/err"; then
            [[ "$want" == ok ]] || die "self-test: $name was accepted"
        else
            [[ "$want" != ok ]] || die "self-test: $name was rejected: $(cat "$dir/err")"
            grep -Fq -- "$want" "$dir/err" || die "self-test: $name: wrong error: $(cat "$dir/err")"
        fi
        checks=$((checks + 1))
    }
    patch_file alpha::kills AAA-001
    expect_registry ok "a matching registry"
    [[ "$(wc -l <"$dir/m" | tr -d ' ')" == 1 && "$(wc -l <"$dir/r" | tr -d ' ')" == 3 ]] ||
        die "self-test: the registry lists the wrong entries"
    cp "$dir/invariants.toml" "$dir/invariants.ok"
    cat >>"$dir/invariants.toml" <<'TOML'

[[invariant]]
id = "AAA-001"
package = "ethrex-soundness-hegota"
test = "alpha::kills_again"
profiles = ["tco"]
mutation = "planted/hegota/AAA-001.patch"
diagnostic = "AAA-001"
TOML
    expect_registry "AAA-001: declared twice" "a mutation's invariant ID declared twice"
    cp "$dir/invariants.ok" "$dir/invariants.toml"
    cat >>"$dir/invariants.toml" <<'TOML'

[[invariant]]
id = "AAA-002"
package = "ethrex-soundness-hegota"
test = "alpha::no_mutation_again"
profiles = ["tco"]
TOML
    expect_registry "AAA-002: declared twice" "an invariant ID without a mutation declared twice"
    mv "$dir/invariants.ok" "$dir/invariants.toml"
    expect_registry ok "the registry restored"
    touch "$dir/hegota/AAA-009.patch"
    expect_registry "AAA-009.patch: no invariant declares it" "a stray patch"
    rm "$dir/hegota/AAA-009.patch" "$dir/hegota/AAA-001.patch"
    expect_registry "declared patch planted/hegota/AAA-001.patch is missing" "a missing patch"
    patch_file alpha::other AAA-001
    expect_registry "header names test" "a patch naming another test"
    patch_file alpha::kills AAA-002
    expect_registry "header expects" "a patch expecting another diagnostic"
    patch_file alpha::kills AAA-001

    expect_verdict() {
        local want="$1" name="$2" status="$3" got
        got="$(verdict "$dir/log" "$status" kills AAA-001 | cut -f 1)"
        [[ "$got" == "$want" ]] || die "self-test: $name: $got, not $want"
        checks=$((checks + 1))
    }
    # failed_run <panic message> [what the test printed before it]
    failed_run() {
        printf 'running 1 test\ntest kills ... FAILED\n\nfailures:\n\n---- kills stdout ----\n%s\n' "${2:-}"
        printf "thread 'kills' (1234) panicked at tests/alpha.rs:1:1:\n%s\n" "$1"
        # shellcheck disable=SC2016
        printf 'note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n\n'
        printf 'failures:\n    kills\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n'
    }
    failed_run "AAA-001 the invariant broke" >"$dir/log"
    expect_verdict KILLED "a kill" "$TEST_FAILED_STATUS"
    expect_verdict ERROR "a kill under another exit status" 124
    failed_run "assertion \`left == right\` failed: AAA-001 the invariant broke" |
        sed "s/^thread 'kills' (1234) /thread 'kills' /" >"$dir/log"
    expect_verdict KILLED "a kill without the thread's id" "$TEST_FAILED_STATUS"
    { echo "warning: AAA-001 in an unrelated message"; failed_run "an unrelated assertion"; } >"$dir/log"
    expect_verdict ERROR "the expected text outside the test's block" "$TEST_FAILED_STATUS"
    failed_run "an unrelated assertion" "AAA-001 printed by the test" >"$dir/log"
    expect_verdict ERROR "the expected text printed before an unrelated panic" "$TEST_FAILED_STATUS"
    failed_run "an unrelated assertion" "$(printf "thread '<unnamed>' (99) panicked at src/a.rs:1:1:\nAAA-001 the invariant broke")" >"$dir/log"
    expect_verdict ERROR "the expected text in another thread's panic" "$TEST_FAILED_STATUS"
    failed_run "an unrelated assertion" "$(printf "thread 'kills' (99) panicked at src/a.rs:1:1:\nAAA-001 the invariant broke")" >"$dir/log"
    expect_verdict ERROR "the expected text in the panic of a thread named after the test" "$TEST_FAILED_STATUS"
    printf 'error[E0308]: mismatched types\nAAA-001\n' >"$dir/log"
    expect_verdict ERROR "a compile error" "$TEST_FAILED_STATUS"
    failed_run "AAA-001 the invariant broke" | sed 's/0 passed; 1 failed/0 passed; 2 failed/' >"$dir/log"
    expect_verdict ERROR "more than the one test failing" "$TEST_FAILED_STATUS"
    printf 'running 1 test\ntest kills ... ok\n\ntest result: ok. 1 passed; 0 failed\n' >"$dir/log"
    expect_verdict SURVIVED "a passing test" 0
    echo "self-test: $checks registry and verdict checks pass"
}

if [[ "${1:-}" == "--self-test" ]]; then
    self_test
    exit 0
fi

TMP_RAW="$(mktemp -d "${TMPDIR:-/tmp}/ethrex-hegota-planted.XXXXXX")"
TMP_ROOT="$(cd "$TMP_RAW" && pwd -P)"
WORKTREE="$TMP_ROOT/worktree"
LOG_DIR="$TMP_ROOT/logs"
# Build scripts of the workspace require an ancestor directory named `target`.
export CARGO_TARGET_DIR="$TMP_ROOT/target"
mkdir -p "$LOG_DIR"

cleanup() {
    if [[ -d "$WORKTREE" ]]; then
        git -C "$REPO_ROOT" worktree remove --force "$WORKTREE" >/dev/null 2>&1 || true
    fi
    git -C "$REPO_ROOT" worktree prune >/dev/null 2>&1 || true
    rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

# Use ethrex's pinned toolchain when rustup is not on PATH.
if [[ -f "$REPO_ROOT/rust-toolchain.toml" ]] && ! command -v rustup >/dev/null 2>&1; then
    channel="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$REPO_ROOT/rust-toolchain.toml" | head -n 1)"
    candidate="$(ls -d "$HOME/.rustup/toolchains/${channel}"*/bin 2>/dev/null | head -n 1 || true)"
    [[ -n "$candidate" ]] && export PATH="$candidate:$PATH"
fi

GIT_LFS_SKIP_SMUDGE=1 git -C "$REPO_ROOT" worktree add --detach --quiet "$WORKTREE" HEAD
MANIFEST="$WORKTREE/soundness/Cargo.toml"
INVARIANTS="$WORKTREE/soundness/invariants.toml"
PATCH_DIR="$WORKTREE/soundness/planted/hegota"
[[ -f "$INVARIANTS" ]] || die "HEAD has no soundness/invariants.toml"
[[ -d "$PATCH_DIR" ]] || die "HEAD has no soundness/planted/hegota"

REGISTRY="$TMP_ROOT/registry.txt"
MUTATIONS="$TMP_ROOT/mutations.txt"
load_registry "$INVARIANTS" "$PATCH_DIR" "$REGISTRY" "$MUTATIONS" ||
    die "the declared mutations and planted/hegota/ disagree"
declared="$(wc -l <"$MUTATIONS" | tr -d ' ')"
[[ "$declared" -gt 0 ]] || die "no invariant declares a mutation"

# The cargo feature arguments of a profile, for one test target or (no target)
# the whole package. The mempool target needs `ethrex-blockchain`, which only the
# tail-call profile builds.
features() {
    local profile="$1" target="${2:-}"
    case "$profile" in
        tco)
            if [[ -z "$target" || "$target" == "mempool" ]]; then
                echo "--no-default-features --features tco,mempool"
            else
                echo "--no-default-features --features tco"
            fi
            ;;
        portable) echo "--no-default-features" ;;
        *) die "unknown profile $profile" ;;
    esac
}

# Runs one test, alone, in a profile; its output goes to the given log.
run_test() {
    local profile="$1" target="$2" function="$3" log="$4"
    # shellcheck disable=SC2046
    timeout "$TEST_TIMEOUT" cargo test --release --locked --manifest-path "$MANIFEST" \
        -p "$PACKAGE" $(features "$profile" "$target") --test "$target" \
        -- --exact "$function" >"$log" 2>&1
}

# Control: every registered test passes, by name, in each of its profiles.
control() {
    local label="$1" profile
    for profile in tco portable; do
        local log="$LOG_DIR/control-$label-$profile.log"
        local targets=() target
        while read -r target; do targets+=(--test "$target"); done < <(
            awk -v p="$profile" '$4 == p { print $2 }' "$REGISTRY" | sort -u
        )
        [[ ${#targets[@]} -gt 0 ]] || continue
        # shellcheck disable=SC2046
        if ! timeout "$TEST_TIMEOUT" cargo test --release --locked --manifest-path "$MANIFEST" \
            -p "$PACKAGE" $(features "$profile") "${targets[@]}" >"$log" 2>&1; then
            tail -n 40 "$log" >&2
            die "control ($label, $profile): the unmodified worktree fails"
        fi
        local function
        while read -r function; do
            grep -Fxq "test $function ... ok" "$log" ||
                die "control ($label, $profile): $function did not run and pass"
        done < <(awk -v p="$profile" '$4 == p { print $3 }' "$REGISTRY")
        echo "control ($label, $profile): $(awk -v p="$profile" '$4 == p' "$REGISTRY" | wc -l | tr -d ' ') registered tests pass"
    done
}

# The selected mutations: every declared one, or the named ones, each of which
# must be declared.
SELECTED="$TMP_ROOT/selected.txt"
if [[ $# -gt 0 ]]; then
    : >"$SELECTED"
    for id in "$@"; do
        awk -F '\t' -v id="$id" '$1 == id' "$MUTATIONS" | grep -q . ||
            die "$id is not a declared mutation"
        awk -F '\t' -v id="$id" '$1 == id' "$MUTATIONS" >>"$SELECTED"
    done
else
    cp "$MUTATIONS" "$SELECTED"
fi
total="$(wc -l <"$SELECTED" | tr -d ' ')"
echo "registry: $declared declared mutations, one patch each; $total selected"

control baseline

killed=0
failures=0
# The list is read on its own descriptor, so nothing the loop runs reads it.
while IFS=$'\t' read -r -u 3 id target function expect profiles survives; do
    patch="$PATCH_DIR/$id.patch"
    if ! git -C "$WORKTREE" apply --check "$patch" 2>"$LOG_DIR/$id-apply.log"; then
        echo "ERROR    $id: the patch does not apply: $(head -n 1 "$LOG_DIR/$id-apply.log")" >&2
        failures=$((failures + 1))
        continue
    fi
    git -C "$WORKTREE" apply "$patch"

    outcome="KILLED"
    detail=""
    for profile in $profiles; do
        log="$LOG_DIR/$id-$profile.log"
        status=0
        run_test "$profile" "$target" "$function" "$log" || status=$?
        result="$(verdict "$log" "$status" "$function" "$expect")"
        outcome="${result%%$'\t'*}"
        if [[ "$outcome" != "KILLED" ]]; then
            detail="$profile: ${result#*$'\t'}"
            break
        fi
        detail="$detail $profile: ${result#*$'\t'}"
    done
    if [[ "$outcome" == "KILLED" ]]; then
        for profile in $survives; do
            log="$LOG_DIR/$id-$profile-survives.log"
            if ! run_test "$profile" "$target" "$function" "$log" ||
                ! grep -Fxq "test $function ... ok" "$log"; then
                outcome="ERROR"
                detail="$profile: $function was expected to pass, as the patch does not reach that profile"
                break
            fi
            detail="$detail; passes under $profile"
        done
    fi

    git -C "$WORKTREE" apply -R "$patch"
    git -C "$WORKTREE" diff --quiet || die "$id: the worktree was not restored"

    printf '%-8s %s:%s\n' "$outcome" "$id" "$detail"
    if [[ "$outcome" == "KILLED" ]]; then
        killed=$((killed + 1))
    else
        failures=$((failures + 1))
        for log in "$LOG_DIR/$id"-*.log; do
            [[ -f "$log" ]] && tail -n 30 "$log" >&2
        done
    fi
done 3<"$SELECTED"

control final

echo "Hegotá kill matrix: $killed/$total KILLED"
[[ $failures -eq 0 && $killed -eq $total ]] || exit 1
