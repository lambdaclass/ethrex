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

Every byte a peer sends goes through the RLP decoder (`crates/common/rlp`) and either the
RLPx code (`crates/networking/p2p/rlpx`: the handshake, the frame codec and the
eth/snap/p2p message decoders) or discovery (`crates/networking/p2p/discv4`, `discv5`,
`discovery` and the node records in `types.rs`), which any host can reach over UDP before
any handshake. Every byte an API client sends goes through the JSON-RPC and Engine API
request parsing (`crates/networking/rpc`) and, for a transaction, the transaction decoders
and mempool admission. A panic, a hang or an unbounded allocation there can be triggered
from outside, so these decoders have coverage-guided fuzz targets ([cargo-fuzz] and
libFuzzer, with AddressSanitizer) in `fuzz/` at the repository root.

| Target | What it feeds | Into |
| --- | --- | --- |
| `rlp_decode` | a selector byte, then RLP bytes | the decoder of the type the selector picks: integers of every width, `U256`, hashes, addresses, bytes, strings, lists, nested lists, tuples, every typed transaction envelope, headers, bodies, blocks, receipts (including an eth/68 `Receipts` body, decoded as the node decodes a peer's), logs, withdrawals, block access lists, trie nodes |
| `rlp_roundtrip` | the same | whatever decodes must re-encode to the same bytes, and decode back to the same value: RLP has exactly one encoding per value |
| `rlpx_frame` | frames sealed by a peer with fixed session keys | `RLPxCodec`'s frame decoder: header, frame-size bound, body, message id and message dispatch, delivered in arbitrary read sizes |
| `rlpx_handshake` | auth and ack messages, EIP-8 and pre-EIP-8, ECIES-sealed to a fixed node key or raw | the node's handshake reader, then session key derivation |
| `p2p_message` | an eth and snap version, a message id and a payload | `Message::decode`, the dispatch every connection runs |
| `block_headers` | a `GetBlockHeaders` request | `GetBlockHeaders::fetch_headers`, serving it from an in-memory chain; the response must stay within the limit and follow the requested start, step and direction |
| `discv4_packet` | a discv4 datagram, raw or hashed and signed by a fixed peer key | the shared UDP port's discv4 check, `Packet::decode` (hash, signature, every message type), re-encoding, and the records of `Neighbors` and `ENRResponse`; a signed packet must recover to its signer |
| `discv5_packet` | a discv5 datagram, raw, with any header, or sealed as an ordinary or handshake packet under fixed session keys | unmasking, the static header, authdata, `WHOAREYOU`, handshake authdata with or without a record, the id-signature, session key derivation, AES-GCM decryption and every message type, as the server does before it consults its peer table |
| `enr` | a node record, raw or re-signed with a fixed key, or an `enode://`/`enr:` URL | `NodeRecord::decode`, signature verification, `Node::from_enr`, the fork-id peer filter; a validly signed record must be the canonical encoding of its content |
| `rpc_request` | a JSON-RPC body for the HTTP port or the Auth-RPC port (with and without the raw-JSON `engine_newPayload` path) | the node's request handlers, dispatch and every method's parameter parsing and handler, over an in-memory chain the node built and executed itself; Auth-RPC must always answer JSON |
| `raw_transaction` | the bytes of `eth_sendRawTransaction` | the RPC method, `SendRawTransactionRequest::decode_canonical` for every transaction type including the blob network form and EIP-7702 (which must be canonical), the blob bundle checks and `Blockchain::validate_transaction` (mempool admission) |

The RLPx and discovery targets reach code behind the MAC, ECIES, hash, signature and
AES-GCM checks through the `fuzzing` feature of `ethrex-p2p`, which exposes sessions,
handshakes and signers with fixed keys (`rlpx::connection::fuzzing`,
`discovery::fuzzing`). Never enable it in a node build. The RPC targets call the node's
own handlers (`serve_public_body`, `handle_authrpc_request`) through the
`test-utils` feature of `ethrex-rpc`, with no network: `admin_addPeer` is the one method
not dispatched, since it waits 10 s for a connection by design.

### Running

The fuzz crate is its own workspace, outside the root one, and builds with the nightly
pinned in `fuzz/rust-toolchain.toml` (cargo-fuzz needs `-Zsanitizer`), so normal builds
never need nightly. With [rustup]:

```bash
cargo install cargo-fuzz --version 0.13.2 --locked
cd fuzz
# LEVM's tail-call interpreter does not compile under ASan's use-after-return check.
export RUSTFLAGS="-Cllvm-args=-asan-use-after-return=never"
cargo fuzz list
# Fuzz one target for 10 minutes. Out-of-memory (2 GiB) and 10 s hangs count as crashes.
cargo fuzz run p2p_message corpus/p2p_message seeds/p2p_message -- \
  -max_total_time=600 -rss_limit_mb=2048 -timeout=10 -dict=rlp.dict
```

`rlp_roundtrip` shares the `rlp_decode` seeds (`seeds/rlp_decode`). `rpc_request` takes
`-dict=rpc.dict` instead of `rlp.dict`. Add `-jobs=4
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
  node itself. The discovery seeds are one packet of every discv4 and discv5 message in
  every sealing mode, the node's own records and the mainnet bootnode records; the RPC
  seeds are a call to every method the router serves, with parameters that refer to the
  harness chain (its blocks, transactions, payloads and funded account); the transaction
  seeds are one signed transaction of every type. Regenerate them with
  `cargo run --example gen_seeds` in `fuzz/`. `fuzz/rlp.dict` is a dictionary of RLP
  prefixes and wire constants; `fuzz/rpc.dict` holds JSON tokens, field names and every
  method name.
- `cargo test` in `fuzz/` checks that the targets keep up with the code: every `Message`
  variant must be reached by a `p2p_message` seed under every eth/snap version that
  carries it, and every RLP type by a seed. The variant list comes from a `match` with no
  wildcard arm in `rlpx::connection::fuzzing`, and the message ids from `Message::code`
  and `Message::decode`, so a new message type fails to compile until it is listed, and
  then fails the test until it has a sample and a seed. The same holds for discv4 and
  discv5 messages (`match`es with no wildcard arm in `discovery::fuzzing`) and
  transaction types (`tx_type_name` in `fuzz/src/rpc.rs`). The RPC method list is read
  from the router itself: `fuzz/build.rs` parses every `map_*_requests` function in
  `crates/networking/rpc/rpc.rs` (one string-literal arm per method; any other arm shape
  fails the build), and the test requires every method to have a seed and a dictionary
  entry, or an entry with a reason in `RPC_SEED_EXEMPT`. Adding an RPC method therefore
  fails `cargo test` in `fuzz/` until it has parameters in `gen_seeds`.
- `fuzz/planted/` holds patches that each reintroduce a bug a target must find. Pull
  requests check they still apply (`git apply --check`); if your change moves the code a
  patch touches, regenerate the patch. The nightly job applies each one and requires the
  target named before `--` in its file name to crash within 5 minutes, on that bug: every
  `Expect:` line in the patch header (a source path in the panic's backtrace, a piece of
  its message) must appear in the fuzzer's output.

### CI

`.github/workflows/pr-daily_fuzz.yaml`
builds the targets, runs the checks above and fuzzes each target for 60 s on pull
requests that touch the decoders above (`crates/common/rlp`, `crates/common/types`,
`crates/networking/p2p/{rlpx,discv4,discv5,discovery}`, `crates/networking/rpc`,
`crates/blockchain`) or `fuzz/`. Every night it fuzzes each target for 10
minutes from the previous night's corpus, uploads crashing inputs as workflow artifacts,
and runs the planted bugs.

The layout is what [OSS-Fuzz] expects from a Rust project (a cargo-fuzz crate, seed
corpora and dictionaries). `fuzz/oss-fuzz/` holds a draft of the `projects/ethrex`
entry (`project.yaml`, `Dockerfile`, `build.sh`); nothing has been submitted.

### Panic lints

`ethrex-rlp`, `ethrex-trie` and `ethrex-p2p` take LEVM's panic-relevant clippy lints
(`indexing_slicing`, `arithmetic_side_effects`, `unwrap_used`, `expect_used`, `panic`,
`as_conversions`; see their `Cargo.toml`), since they decode what peers send. Tests and
benchmarks are exempt. Code that predates the lints carries an `#[allow(clippy::...)]`
on its function; the peer-facing decoders (RLP items, discv4 and discv5 packets, the RLPx
frame codec, the handshake reader, snappy) were fixed instead. The remaining allowed
sites, as clippy counts them, are the backlog:

| Lint | `ethrex-rlp` | `ethrex-trie` | `ethrex-p2p` |
| --- | ---: | ---: | ---: |
| `arithmetic_side_effects` | 31 | 128 | 319 |
| `as_conversions` | 20 | 50 | 122 |
| `indexing_slicing` | 8 | 186 | 86 |
| `expect_used` | 0 | 5 | 76 |
| `unwrap_used` | 1 | 8 | 0 |
| `panic` | 0 | 0 | 1 |
| total | 60 | 377 | 604 |

These are 1,041 sites under 283 `#[allow]` attributes, counted with all of
`ethrex-p2p`'s features on, out of 1,219 when the lints were added (the 178 fixed are the
decoders above). To count them again, delete those attributes in a scratch copy and run
`cargo clippy -p ethrex-rlp -p ethrex-trie -p ethrex-p2p` there; a change that fixes
sites should lower the numbers here.

[cargo-fuzz]: https://github.com/rust-fuzz/cargo-fuzz
[rustup]: https://rustup.rs
[OSS-Fuzz]: https://google.github.io/oss-fuzz/
