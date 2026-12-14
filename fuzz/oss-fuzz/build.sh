#!/bin/bash -eu
# Draft of projects/ethrex/build.sh for google/oss-fuzz. Not submitted: see README.md.
#
# Builds every cargo-fuzz target in fuzz/ and installs it in $OUT with its seed corpus,
# its dictionary and the options the repository's own CI runs it with.

cd "$SRC/ethrex/fuzz"

# The base image selects its own nightly through RUSTUP_TOOLCHAIN, which overrides the
# repository's pin. That nightly is older than LEVM needs (it uses `rust_preserve_none_cc`),
# so select the pinned one, which the Dockerfile installs.
export RUSTUP_TOOLCHAIN="$(sed -n 's/^channel = "\(.*\)"/\1/p' ../rust-toolchain.toml)"

# LEVM's tail-call interpreter does not compile under ASan's use-after-return check.
export RUSTFLAGS="${RUSTFLAGS:-} -Cllvm-args=-asan-use-after-return=never"
cargo fuzz build -O --debug-assertions

bin_dir=target/x86_64-unknown-linux-gnu/release
for target in $(cargo fuzz list); do
  cp "$bin_dir/$target" "$OUT/"

  seeds="seeds/$target"
  [ "$target" = rlp_roundtrip ] && seeds=seeds/rlp_decode
  zip -jq "$OUT/${target}_seed_corpus.zip" "$seeds"/*

  dict=rlp.dict
  [ "$target" = rpc_request ] && dict=rpc.dict
  cp "$dict" "$OUT/$target.dict"

  # Out-of-memory at 2 GiB and 10 s hangs count as crashes, as in
  # .github/workflows/pr-daily_fuzz.yaml.
  # raw_transaction gets room for a two-blob transaction in its network form.
  max_len=""
  [ "$target" = raw_transaction ] && max_len='max_len = 300000\n'
  printf "[libfuzzer]\nrss_limit_mb = 2048\ntimeout = 10\n${max_len}" > "$OUT/$target.options"
done
