# Optional ethrexdb benchmarks

These two experiments use a [pinned branch of ethrexdb](https://github.com/lambdaclass/ethrexdb/pull/1). They use a separate Cargo manifest and lockfile. The public [quickstart](../README.md#quickstart) runs without this dependency.

From `tooling/lab/builder`, build the integration binary and run the tests.

```sh
cargo test --release --locked --manifest-path integration/Cargo.toml
cargo build --release --locked --manifest-path integration/Cargo.toml
bin="${CARGO_TARGET_DIR:-integration/target}/release/replay-db"
```

## Candidate roots

```sh
sh fixtures/fetch.sh
"$bin" candidates 24 25087668 25087407
```

[Four policies](../../../../docs/research/builder/results/branches/README.md) compare sharing Merkle work with finalizing each candidate separately or only the winner. These alternative roots use a partial witness-derived state and cannot appear in a mainnet header.

## Full-state replay

```sh
"$bin" full /path/to/isolated-snapshot ancestors.json block1.rlp block2.rlp
```

Use an isolated Format v6 copy containing `ethrexdb.dat` and `ethrexdb.code`. The database opens files exclusively and can maintain its sidecar index. Avoid live or shared working files. Supply up to 256 contiguous Ethrex JSON headers oldest first ending at the exact database head, then one canonical RLP file per child. The Osaka/BPO command accepts 1–32 blocks subject to the private branch memory limit. It checks the parent hash and root, executes with LEVM, verifies commitments, keeps newly deployed code private and checks the canonical head remains unchanged. Missing ancestors, code, invalid headers or mismatched roots fail the replay.
