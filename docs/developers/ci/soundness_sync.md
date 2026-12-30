# Soundness sync

The [Soundness sync](https://github.com/lambdaclass/ethrex/actions/workflows/pr-soundness-sync.yaml) workflow keeps the soundness harnesses (the LEVM differential fuzzer, the precompile differential fuzzers, the cargo-fuzz decoder targets, Miri and the unsafe inventory, the storage integrity checker, cargo-deny) in step with the code they test. A harness that no longer matches the code passes while testing less than it claims.

[`.github/soundness-map.toml`](../../../.github/soundness-map.toml) maps each harness to the production code it covers, its own files, its planted-bug patches, its exhaustiveness tests, and the command and workflow that prove it still runs. [`.github/scripts/check_soundness_sync.py`](../../../.github/scripts/check_soundness_sync.py) reads it.

## On pull requests

1. **Planted patches apply.** `git apply --check` on every planted-bug patch. If your change moves code a patch mutates, regenerate the patch against your tree.
2. **Covered code changes update the harness.** If the PR changes a file under a harness's `covers` without changing one of its `harness` or `planted` files or its manifest entry, the check fails. Changes to comments only, or only inside a `#[cfg(test)] mod`, are exempt. When the harness really needs no change, add the `no-harness-change` label **and** a line in the PR body:

   ```text
   Harness: no change because <reason>
   ```

   Both are required. Editing the label or the body re-runs the check.
3. **Exhaustiveness tests.** The tests that fail when the code grows something a harness does not reach (a new opcode, fork, precompile, message type, RLP type or `unsafe` block) run for the harnesses whose covered code changed.

A manifest self-test runs too: every planted patch on disk is listed, every glob matches a file, every patch has an `Expect:` line and mutates only covered code, and each `run` command is still in the workflow named for it.

## Weekly

Every exhaustiveness test runs, and each harness's own must-fail runner (`fuzz-diff/planted/check.sh`, the `planted` jobs of `pr-daily_fuzz.yaml`, `test/difffuzz/planted/run.sh`) is called through `workflow_call` with `planted_only: true`. It applies each planted patch and requires the harness to catch it with the report the patch's `Expect:` lines name.

## Locally

```bash
python3 .github/scripts/check_soundness_sync.py self-test
python3 .github/scripts/check_soundness_sync.py patches
python3 .github/scripts/check_soundness_sync.py paths --base origin/main --labels "" --body ""
python3 .github/scripts/check_soundness_sync.py matrix --base origin/main
```

## Adding a harness

Add a `[harness.<name>]` entry. A harness with planted patches names a `must_fail` workflow that has a `workflow_call` trigger with a `planted_only` input, and `pr-soundness-sync.yaml` gets a job that calls it. Harnesses still on open PRs are listed as `TODO(#PR)` comments at the end of the manifest.
