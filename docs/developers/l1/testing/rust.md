# Rust tests

## Crate Specific Tests

Rust unit tests that you can run like this:

```bash
make test CRATE=<crate>
```

For example:

```bash
make test CRATE="ethrex-blockchain"
```

## Fuzzing

Every byte a peer sends goes through the RLP decoder (`crates/common/rlp`) and the RLPx
code (`crates/networking/p2p/rlpx`): the handshake, the frame codec and the eth/snap/p2p
message decoders. A panic, a hang or an unbounded allocation there can be triggered by
any peer, so these decoders have coverage-guided fuzz targets ([cargo-fuzz] and
libFuzzer, with AddressSanitizer) in [`fuzz/`](https://github.com/lambdaclass/ethrex/tree/main/fuzz).

| Target | What it feeds | Into |
| --- | --- | --- |
| `rlp_decode` | a selector byte, then RLP bytes | the decoder of the type the selector picks: integers of every width, `U256`, hashes, addresses, bytes, strings, lists, nested lists, tuples, every typed transaction envelope, headers, bodies, blocks, receipts (including an eth/68 `Receipts` body, decoded as the node decodes a peer's), logs, withdrawals, block access lists, trie nodes |
| `rlp_roundtrip` | the same | whatever decodes must re-encode to the same bytes, and decode back to the same value: RLP has exactly one encoding per value |
| `rlpx_frame` | frames sealed by a peer with fixed session keys | `RLPxCodec`'s frame decoder: header, frame-size bound, body, message id and message dispatch, delivered in arbitrary read sizes |
| `rlpx_handshake` | auth and ack messages, EIP-8 and pre-EIP-8, ECIES-sealed to a fixed node key or raw | the node's handshake reader, then session key derivation |
| `p2p_message` | an eth and snap version, a message id and a payload | `Message::decode`, the dispatch every connection runs |
| `block_headers` | a `GetBlockHeaders` request | `GetBlockHeaders::fetch_headers`, serving it from an in-memory chain; the response must stay within the limit and follow the requested start, step and direction |

The RLPx targets reach code behind the MAC and ECIES checks through the `fuzzing`
feature of `ethrex-p2p`, which exposes a session and a handshake with fixed keys
(`rlpx::connection::fuzzing`). Never enable it in a node build.

### Running

The fuzz crate is its own workspace, outside the root one, and builds with the nightly
pinned in `fuzz/rust-toolchain.toml` (cargo-fuzz needs `-Zsanitizer`), so normal builds
never need nightly. With [rustup]:

```bash
cargo install cargo-fuzz --version 0.13.2 --locked
cd fuzz
cargo fuzz list
# Fuzz one target for 10 minutes. Out-of-memory (2 GiB) and 10 s hangs count as crashes.
cargo fuzz run p2p_message corpus/p2p_message seeds/p2p_message -- \
  -max_total_time=600 -rss_limit_mb=2048 -timeout=10 -dict=rlp.dict
```

`rlp_roundtrip` shares the `rlp_decode` seeds (`seeds/rlp_decode`). Add `-jobs=4
-workers=4` to fuzz with four processes. libFuzzer writes the corpus it grows to
`corpus/<target>` and any crashing input to `artifacts/<target>/`; both are ignored by
git. Reproduce and minimize a crash with:

```bash
cargo fuzz run <target> artifacts/<target>/crash-<hash>
cargo fuzz tmin <target> artifacts/<target>/crash-<hash>
```

A real bug gets a regression test in the crate that owns the decoder, decoding the
minimized input, next to the fix.

### Seeds, coverage and planted bugs

- `fuzz/seeds/` holds starting inputs built from the repository's fixtures (the
  `fixtures/blockchain` chains, real Hoodi headers, the test transactions in
  `crates/common/types`) and from one message of every eth/snap/p2p variant encoded by the
  node itself. Regenerate them with `cargo run --example gen_seeds` in `fuzz/`.
  `fuzz/rlp.dict` is a dictionary of RLP prefixes and wire constants.
- `cargo test` in `fuzz/` checks that the targets keep up with the code: every `Message`
  variant must be reached by a `p2p_message` seed under every eth/snap version that
  carries it, and every RLP type by a seed. The variant list comes from a `match` with no
  wildcard arm in `rlpx::connection::fuzzing`, and the message ids from `Message::code`
  and `Message::decode`, so a new message type fails to compile until it is listed, and
  then fails the test until it has a sample and a seed.
- `fuzz/planted/` holds patches that each reintroduce a bug a target must find. Pull
  requests check they still apply (`git apply --check`); if your change moves the code a
  patch touches, regenerate the patch. The nightly job applies each one and requires the
  target named before `--` in its file name to crash within 5 minutes, on that bug: every
  `Expect:` line in the patch header (a source path in the panic's backtrace, a piece of
  its message) must appear in the fuzzer's output.

### CI

[`pr-daily_fuzz.yaml`](https://github.com/lambdaclass/ethrex/blob/main/.github/workflows/pr-daily_fuzz.yaml)
builds the targets, runs the checks above and fuzzes each target for 60 s on pull
requests that touch `crates/common/rlp`, `crates/common/types`,
`crates/networking/p2p/rlpx` or `fuzz/`. Every night it fuzzes each target for 10
minutes from the previous night's corpus, uploads crashing inputs as workflow artifacts,
and runs the planted bugs.

The layout is what [OSS-Fuzz] expects from a Rust project (a cargo-fuzz crate, seed
corpora and a dictionary), so enrolling would only need a `projects/ethrex` entry
upstream with a `build.sh` that runs `cargo fuzz build -O` and copies the binaries,
`seeds/<target>` zipped as `<target>_seed_corpus.zip`, and `rlp.dict` as
`<target>.dict`.

[cargo-fuzz]: https://github.com/rust-fuzz/cargo-fuzz
[rustup]: https://rustup.rs
[OSS-Fuzz]: https://google.github.io/oss-fuzz/
