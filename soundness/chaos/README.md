# `soundness/chaos/` — Real-Hardware Power-Cut, Resource & Multi-CL Chaos Rig (Milestone 4)

Planned institutional staker readiness harness running external to production binaries:

- **Real OS `SIGKILL` (`kill -9`) + Linux `dm-flakey` / `dm-dust` power-cut loops:** >= 1,000 live crash/recovery cycles verifying 0 corruptions, 0 state-root mismatches, and `eth_getProof` parity against reference clients.
- **Hard cgroup RAM caps (`16/32/64 GiB`, swap off) & `ENOSPC` fail-closed drills:** 7+ day soaks verifying flat RSS, zero OOM kills, and fail-closed recovery on 100% full disk.
- **Multi-CL Mainnet matrix:** continuous pairing against Lighthouse, Prysm, Teku, Nimbus, and Lodestar + zero-resync upgrade/rollback drills.
