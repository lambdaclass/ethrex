# Soundness Changelog

## Unreleased

### Added
- Bootstrapped isolated `soundness/` verification workspace (`ethrex-soundness`) covering `KECCAKF1600` (`0x21`, EIPs#12961).
- Registered 12 enforced invariants (`KECCAKF-01`..`KECCAKF-12`) in `soundness/invariants.toml` with `--exact` test enforcement, drift guard, and EthLib 4-way oracle (`soundness/ethlib_oracle.py`).
- Added 12 surgical planted-bug patches (`soundness/planted/patches/01_*.patch`..`12_*.patch`) verified through disposable `git worktree` execution (`soundness/planted/run.sh`).
- Documented EIP-8141 `PROOF` pure-context admission as an open upstream specification item while keeping production pure-context allowlists unchanged.
