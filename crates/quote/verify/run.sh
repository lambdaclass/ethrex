#!/bin/sh
# Runs the proofs. See README.md. Tools go to target/, or to $TOOLS.
#
#   run.sh [router|attacks|rust|lean|mutants]...     all of them if none is given
set -eu
here=$(cd "$(dirname "$0")" && pwd)
contracts=$here/../engine/contracts
work=$here/target
TOOLS=${TOOLS:-$work/tools}
JOBS=${JOBS:-8}
mkdir -p "$work" "$TOOLS"

if [ -z "${IN_PROOF_SHELL:-}" ]; then
    IN_PROOF_SHELL=1 exec nix shell nixpkgs#foundry nixpkgs#solc nixpkgs#lean4 \
        nixpkgs#uv nixpkgs#rustup nixpkgs#python3 -c sh "$here/run.sh" "$@"
fi
FOUNDRY_SOLC=$(command -v solc)
export FOUNDRY_SOLC

# stage <name> <runtime code>: a Foundry project with that router.
stage() {
    rm -rf "${work:?}/$1"
    mkdir -p "$work/$1"
    cp "$here"/router/*.sol "$here/router/foundry.toml" "$work/$1/"
    {
        echo 'pragma solidity 0.8.33;'
        echo "uint256 constant BUSY_SLOT = 1 << 160;"
        echo "uint256 constant PAYEE_SLOT = 1 << 161;"
        echo "bytes constant ROUTER_CODE = hex\"$(tr -d '\n' <"$2")\";"
    } >"$work/$1/Code.sol"
}

# compile <source> <directory>: with the settings of the deployed router, by its own build.sh.
compile() {
    mkdir -p "$2"
    cp "$contracts/build.sh" "$2/"
    [ "$1" = "$2/Router.sol" ] || cp "$1" "$2/Router.sol"
    rm -f "$2/Router.hex"
    sh "$2/build.sh"
    [ -s "$2/Router.hex" ] || { echo "WRONG  $1 does not compile" && return 1; }
}

# check <stage> <contract> <test> <pass|fail>: whether halmos says so. A timeout is neither.
check() {
    log=$work/$1/$2.$3.log
    dir=$work/$1.$2.$3 # Halmos builds in place, so each run needs its own copy.
    rm -rf "$dir" && cp -r "$work/$1" "$dir"
    early=
    [ "$4" = pass ] || early="--early-exit -vvv" # With the calls that led there.
    (cd "$dir" && nice timeout "${LIMIT:-7200}" uv tool run --python 3.12 --from halmos==0.3.3 halmos \
        --storage-layout generic --solver-threads 1 --contract "$2" --match-test "^$3\\(" \
        --solver-timeout-branching 50ms --solver-timeout-assertion 120s $early >"$log" 2>&1) || true
    rm -rf "$dir"
    # A pass with a warning (a loop cut short, a query not answered) is no pass, and a model that
    # halmos calls potentially invalid is no counterexample.
    if grep -q '1 passed; 0 failed' "$log" && ! grep -qE 'WARNING|ERROR|TIMEOUT' "$log"; then
        got=pass
    elif grep -q 'Counterexample: *$' "$log"; then
        got=fail
    else got=unknown; fi
    [ "$got" = "$4" ] && word=ok || word=WRONG
    echo "$word  $1 $2.$3: $got, expected $4"
}

# Reads "stage contract test expected" lines and runs JOBS of them at a time.
checks() {
    export IN_PROOF_SHELL here work TOOLS
    xargs -P "$JOBS" -L 1 sh "$here/run.sh" check | tee "$work/checks.out"
    ! grep -q WRONG "$work/checks.out"
}

legs='check_leg0 check_leg1 check_leg2 check_leg3 check_leg4 check_leg5 check_leg6
    check_leg6_loan check_leg6_forward check_leg6_both check_leg7 check_leg8 check_leg8_forward
    check_leg9 check_leg10 check_leg11'

router() {
    compile "$contracts/Router.sol" "$work/build"
    cmp "$work/build/Router.hex" "$contracts/Router.hex"
    stage router "$contracts/Router.hex"
    {
        for t in check_idle check_callback check_loan check_swap check_try $legs check_unknown; do
            echo "router RouterProof $t pass"
        done
        for t in check_swap check_try $legs; do echo "router Reach $t fail"; done
    } | checks
}

# Plants the bugs of mutants.txt, one at a time.
mutants() {
    python3 "$here/mutate.py" "$contracts/Router.sol" "$work/bugs" >"$work/bugs.txt"
    : >"$work/bugs.jobs"
    while read -r name proof; do
        compile "$work/bugs/$name/Router.sol" "$work/bugs/$name"
        stage "bug-$name" "$work/bugs/$name/Router.hex"
        echo "bug-$name RouterProof $proof fail" >>"$work/bugs.jobs"
    done <"$work/bugs.txt"
    checks <"$work/bugs.jobs"

    # The same tree as the crate's, since the proofs name its files by relative paths.
    for file in math.rs v2.rs; do
        python3 "$here/mutate.py" "$here/../src/$file" "$work/bugs" >"$work/bugs.txt"
        while read -r name proof; do
            mkdir -p "$work/bugs/$name/verify"
            rm -rf "$work/bugs/$name/src"
            cp -r "$here/../src" "$work/bugs/$name/src"
            cp "$work/bugs/$name/$file" "$work/bugs/$name/src/$file"
            cp -r "$here/kani" "$work/bugs/$name/verify/"
            log=$work/bugs/$name/log
            crate=$work/bugs/$name/verify/kani
            if [ "$proof" = small ]; then
                if (small "$crate" </dev/null) >"$log" 2>&1 || ! grep -q 'panicked at src/small.rs' "$log"; then
                    echo "WRONG  $name: see $log" && return 1
                fi
                echo "ok  $name small: fail, expected fail"
                continue
            fi
            (kani "$crate" --harness "$proof" </dev/null) >"$log" 2>&1 || true
            # Rejected by an assertion of the proof, not for a build error or a lost unwinding.
            if grep -q 'VERIFICATION:- FAILED' "$log" &&
                grep -q 'Failed Checks: .*assertion failed' "$log" &&
                ! grep -qE 'Failed Checks: .*(unwinding|not currently supported)' "$log"; then
                echo "ok  $name $proof: fail, expected fail"
            else
                echo "WRONG  $name $proof: see $log" && return 1
            fi
        done <"$work/bugs.txt"
    done
}

# forge_says <stage> <tests> <N passed; M failed>
forge_says() {
    (cd "$work/$1" && forge test --match-contract Exploit --match-test "$2") >"$work/$1.log" 2>&1 || true
    if grep -q "^Suite result: .* $3" "$work/$1.log"; then
        echo "ok  $1 $2: $3"
    else
        echo "WRONG  $1 $2: see $work/$1.log" && return 1
    fi
}

# The attacks fail on the router. They work on it without the guard, so they are real.
attacks() {
    stage attacks "$contracts/Router.hex"
    forge_says attacks test_attack '0 passed; 2 failed'
    forge_says attacks 'test_control|test_allowance' '2 passed; 0 failed'
    python3 "$here/mutate.py" "$contracts/Router.sol" "$work/bugs" >/dev/null
    compile "$work/bugs/guard/Router.sol" "$work/bugs/guard"
    stage unguarded "$work/bugs/guard/Router.hex"
    forge_says unguarded test_attack '2 passed; 0 failed'
}

# Kani and a Rust toolchain, kept apart from the user's.
rust_tools() {
    export RUSTUP_HOME="$TOOLS/rustup" CARGO_HOME="$TOOLS/cargo" KANI_HOME="$TOOLS/home"
    export RUSTC_WRAPPER= CARGO_BUILD_RUSTC_WRAPPER=
    export PATH="$CARGO_HOME/bin:$PATH"
    [ -d "$KANI_HOME/kani-0.69.0" ] && return
    rustup default stable --profile minimal
    cargo install --locked kani-verifier --version 0.69.0
    cargo kani setup
}

# kani <crate> <options>
kani() {
    crate=$1 && shift
    rust_tools
    (cd "$crate" && CARGO_TARGET_DIR="$work/kani" nice cargo kani -Z stubbing "$@")
}

# small <crate>: the proof by trying everything.
small() {
    rust_tools
    (cd "$1" && CARGO_TARGET_DIR="$work/small" nice cargo run --release --example small)
}

if [ "${1:-}" = check ]; then
    shift
    check "$@"
    exit
fi
[ $# -gt 0 ] || set -- router attacks rust lean mutants
for what; do
    echo "== $what"
    case $what in
    rust)
        kani "$here/kani"
        small "$here/kani"
        ;;
    lean) lean "$here/lean/V2.lean" ;;
    router | attacks | mutants) "$what" ;;
    *) echo "unknown: $what" >&2 && exit 1 ;;
    esac
done
