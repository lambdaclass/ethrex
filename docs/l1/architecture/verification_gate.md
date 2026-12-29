# The verification gate

Status: design. Built so far: the check of stored Merkle hashes (`ethrex_storage::merkle_audit`).

A node that got its state from somewhere else, by snap sync, a clone or Instant Boot, must not act on
it before it has been checked. The gate is one place that decides this for all three.

## While the gate is closed

| Interface | Behaviour |
|---|---|
| `engine_newPayload` | Executes the block if it can, and answers `SYNCING`. `INVALID` only for faults that do not depend on the state |
| `engine_forkchoiceUpdated` | Follows the head, answers `SYNCING`, starts no payload |
| `engine_getPayload`, building, bundles, quotes | Refused |
| `eth_syncing` | An object that says what is still missing |

A consensus client whose execution client answers `SYNCING` is optimistic, so its validators neither
attest nor propose. No new agreement with consensus clients is needed.

## What opens it

All checks refer to one block `B`, the snapshot block or the pivot.

1. **Anchor.** `B` is an ancestor of, or is, a block that the node's own consensus client has named as finalized
   in a forkchoice update. The headers from there down to `B` link by their hashes. The word of a
   publisher or a peer does not count.
2. **State.** The state root is recomputed from accounts and slots alone and equals the one in the
   header of `B`. Every stored Merkle hash equals the recomputed one. All bytecode has the hash its
   accounts name.
3. **Structure.** What `ethrex check-db --deep` checks: page allocation, history records and
   indexes, headers back to genesis, the bytecode index.
4. **Execution.** At least 64 canonical blocks after `B` were executed on this state, with matching state
   roots, receipts and gas. They count when they are executed, so nothing runs twice.

## The record

The database holds one of three things under a key of its own:

- **pending**, with `B`, the method and the checks passed so far. It is written before the first byte
  of foreign state can be used, in the same step that makes it usable.
- **verified**, with `B`, its state root, the versions of ethrex and of the checks, and the time.
- **nothing**. The database was made before the gate existed, or by executing from genesis. It is
  used as before. Its absence never opens a gate that was closed, because pending is written first.

A failed check that points to the data is written as **failed** before anything else happens. The next
step, also after a crash, deletes the database with the existing crash-safe transition and starts
snap sync. A check that fails for local reasons (I/O, memory) is repeated and never opens the gate.
A snap sync that fails here starts again with a new pivot.

## Order of the methods

`auto` goes from the fastest to the most independent: Instant Boot, Clone, snap sync. Each falls back
to the next. Instant Boot becomes part of `auto` only after measurements on a real network and after this
gate exists for it. `--syncmode clone` skips Instant Boot.

## Open points

- Checking a database of a running node: the checks read a pinned version while blocks go on. They need
  a limit on the disk space that pinned pages hold back.
- Instant Boot's change from follower to verified database without a restart.
- The duration on Mainnet of the state check, about 11 minutes for the existing deep scan.
