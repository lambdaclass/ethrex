set -euo pipefail
root=$HOME/replay/ethrex-mainnet-26723627-174b3f6
if [[ ${1:-} == inside ]]; then
  sha256sum "$REPLAY_BLOCKS"
  ./cold "$REPLAY_DB/mainnet" "$REPLAY_BLOCKS" | tee "$LAB_RESULTS/pages.csv"
  test "$(grep -c '^PAGES,' "$LAB_RESULTS/pages.csv")" = 294
  exit
fi
export CARGO_TARGET_DIR=$HOME/.cache/instant-replay CARGO_BUILD_JOBS=$SLURM_CPUS_PER_TASK
test -d ~/.cargo/git/checkouts/ethrexdb-*/2ad1b33 || cargo fetch --locked --target x86_64-unknown-linux-gnu
cp -r ~/.cargo/git/checkouts/ethrexdb-*/2ad1b33 instant-db
chmod -R u+w instant-db
cp experiments/instant/trace.rs instant-db/src/
echo 'pub mod trace;' >> instant-db/src/lib.rs
for f in instant-db/src/io/{posix,uring}.rs; do
  sed -i '/^    fn read_page_into(.*{$/a\        crate::trace::read(&[id]);
  /^    fn read_pages(.*{$/a\        crate::trace::read(ids);
  /^    fn read_pages_streaming(/,/^    ) .*{$/ { /^    ) .*{$/a\        crate::trace::read(ids);
  }
  /^    fn write_pages(.*{$/a\        crate::trace::write(pages);' "$f"
  test "$(grep -c crate::trace "$f")" = 4
done
echo '
[patch."https://github.com/lambdaclass/ethrexdb.git"]
ethrexdb = { path = "instant-db" }' >> Cargo.toml
echo 'pub use ethrexdb::trace;' >> crates/storage/lib.rs
mkdir -p cmd/ethrex/examples
cp experiments/instant/cold.rs cmd/ethrex/examples/
cargo build --release -p ethrex --example cold > "$LAB_RESULTS/build" 2>&1 || { tail -80 "$LAB_RESULTS/build"; exit 1; }
cp "$CARGO_TARGET_DIR/release/examples/cold" .
exec "$root/tools/with-copy.sh" InstantBoot bash "$0" inside
