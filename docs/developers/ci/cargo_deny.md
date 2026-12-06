# Cargo Deny (dependency advisories and sources)

The [Cargo Deny](https://github.com/lambdaclass/ethrex/actions/workflows/pr-daily_cargo_deny.yaml) workflow runs [cargo-deny](https://embarkstudios.github.io/cargo-deny/) against every lockfile that ships in a binary. It checks:

- **advisories**: crates with a [RustSec](https://rustsec.org/) advisory. A vulnerability fails the job. Unmaintained and unsound advisories and yanked crates are reported as warnings.
- **sources**: every crate must come from crates.io or from a git repository listed explicitly in `allow-git`. A new git dependency fails the job until it is added there.
- **bans**: duplicate versions of a crate are reported as warnings only.

Dependency licenses are not checked. `pr_lint_license.yaml` already enforces ethrex's own `MIT OR Apache-2.0` license; an allowlist for third-party licenses is a separate policy decision (some dependencies are LGPL or carry no license field).

## When it runs

1. **Pull requests** that touch a `Cargo.toml`, a `Cargo.lock` or a `deny.toml`.
2. **Daily** on `main`, because new advisories are published against code that has not changed. A scheduled failure is sent to Slack by `common_failure_alerts.yaml`.
3. **Manually**, from the Actions tab.

## What it covers

| Lockfile | Config |
| --- | --- |
| `Cargo.lock` (node, L2, prover) | `deny.toml` |
| `crates/l2/tee/quote-gen/Cargo.lock` | `deny.toml` |
| `crates/guest-program/bin/{sp1,zisk,openvm}/Cargo.lock` | `crates/guest-program/deny.toml` |
| `crates/guest-program/stateless-validator/bin/{sp1,zisk,openvm}/Cargo.lock` | `crates/guest-program/deny.toml` |
| `crates/guest-program-v2/bin/zisk/Cargo.lock` | `crates/guest-program/deny.toml` |

The guest lockfiles have their own config because they decide the bytes of the guest ELFs: updating a crate in them changes the verification keys, so their advisories are fixed together with a deliberate VK change rather than in the PR that notices them.

Not covered: `tooling/`, `tooling/zkevm_bench` and `crates/vm/levm/bench/revm_comparison` (development tools, nothing they build ships), the stateless-validator and guest-program-v2 host workspaces (libraries and tests; the shipped ELF resolves through its `bin/` lockfile), and the risc0 guest, whose lockfile does not resolve today (see `make check-cargo-lock`).

## Running it locally

```sh
cargo install --locked cargo-deny
make deny
```

`make deny` runs the same checks as CI, lockfile by lockfile. To check one lockfile:

```sh
cargo deny --locked --config crates/guest-program/deny.toml \
  --manifest-path crates/guest-program/bin/sp1/Cargo.toml \
  check -W unmaintained -W unsound advisories bans sources
```

If you add a lockfile that ships in a binary, add it to the matrix in `.github/workflows/pr-daily_cargo_deny.yaml` and to the `deny` target in the `Makefile`.

## When an advisory fires

1. **Update the crate if you can.** cargo-deny prints the fixed version. If it is semver-compatible, `cargo update -p <crate>@<version>` (with `--manifest-path` for the other lockfiles) is usually the whole fix. For the guest lockfiles, that update changes the verification keys; coordinate it with the people who own the VKs. An `rkyv` update in the root lockfile changes how the rollup store reads prover inputs it has already persisted. The "Rollup store tests" job in the L2 workflow decodes a store written by an older rkyv (`fixtures/rollup_store/`) to catch that, and `test/tests/l2/storage/prover_input_compat_tests.rs` explains how to add an archive for a newer version.
2. **Otherwise, ignore it with a reason.** Add an entry to the `ignore` list of the config that covers the lockfile:

   ```toml
   ignore = [
     { id = "RUSTSEC-YYYY-NNNN", reason = "<crate> via <path>; <why it is not reachable, or why there is no fix yet>; <what has to happen upstream>" },
   ]
   ```

   Every entry needs a reason that says how the crate gets in, why ethrex is not exposed, or what blocks the fix. An entry without a reason will not be accepted in review.
3. **Remove the entry when the fix lands.** cargo-deny warns about an ignored advisory that no longer matches anything (`advisory-not-detected`) and about one that could now be fixed by updating (`patched`).

A new git dependency fails the `sources` check: add its repository URL to `allow-git` in the matching config, in the PR that introduces it.
