# `soundness/sim/` — `spawned 0.9.2` Deterministic Actor Simulation (Milestone 2)

Planned deterministic concurrency simulations built on `spawned 0.9.2` (`--cfg spawned_sim`) with `spawned-test` linearizability checking, `sometimes()` coverage assertions (failing CI on vacuous passes), and coverage-guided schedule/fault RNG:

- **Target A — Engine API publication:** interleaving duplicate `newPayload`, `forkchoiceUpdated`, canceled payload builds, raw V5 fast path vs standard handler, and parent-state availability flips.
- **Target B — L2 watcher & batch submission:** L1 branch replacements within and beyond confirmation delay, asserting canonical message identity, once-only consumption, and convergence after restart.
- **Watchdog D1–D4 liveness validation:** native OS-thread stall watchdog validation alongside simulated progress deadlines inside `spawned_sim`.
