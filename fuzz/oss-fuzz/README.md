# OSS-Fuzz readiness

Drafts of the three files an [OSS-Fuzz] project needs (`projects/ethrex/` in
google/oss-fuzz). Nothing has been submitted: enrolling is the maintainers' decision, and
needs a contact address in `project.yaml`.

What OSS-Fuzz would run is what `.github/workflows/pr-daily_fuzz.yaml` runs: every target
in `fuzz/fuzz_targets` (`cargo fuzz list`), with ASan and libFuzzer, its seeds from
`fuzz/seeds`, `rpc.dict` for `rpc_request` and `rlp.dict` for the others, a 2 GiB memory
limit and a 10 s timeout. What it adds is continuous fuzzing on Google's machines, corpus
growth beyond one nightly job, and private crash reports with reproducers.

Checked against the repository as it is:

- The targets build with `cargo fuzz build -O --debug-assertions` and no network beyond
  crates.io. At run time the RPC targets use in-memory stores and a peer handler with no
  peers; `admin_addPeer`, the one method that dials out, is not dispatched.
- `build.sh` removes `fuzz/rust-toolchain.toml` and the root `rust-toolchain.toml`, since
  OSS-Fuzz builds with its image's nightly; a newer nightly than the pinned one can need
  small fixes.
- The `fuzzing` feature of `ethrex-p2p` (fixed keys) is enabled only by the fuzz crate.
- Not yet checked: a build inside `base-builder-rust` itself (`python infra/helper.py
  build_fuzzers ethrex` in an oss-fuzz checkout), and introspector/coverage builds, which
  need `-C instrument-coverage` to work for the C dependencies (c-kzg, secp256k1).

[OSS-Fuzz]: https://google.github.io/oss-fuzz/
