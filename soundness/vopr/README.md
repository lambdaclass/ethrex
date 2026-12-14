# `soundness/vopr/` — Coverage-Guided Multi-Node Deterministic VOPR (Wave 3)

Planned deterministic multi-node simulation cluster (`--cfg spawned_sim`) unifying multi-tx/multi-block execution, Engine API, L2 sequencer/watcher, and sync verdict parity (`Full ≡ Snap2 ≡ Healing`):

- Coverage-guided schedule and fault-injection RNG driven by branch/edge coverage and `sometimes()` novelty feedback
- Live **TLA+ trace validation** streaming concrete state transitions against `soundness/tla/` specifications
- Deterministic minimal replay bundles (`SPAWNED_SIM_TAPE` + inputs + fault log + build/ISA metadata)
- Dedicated planted-bug mutation checks registered under `soundness/planted/`
