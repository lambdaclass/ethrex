# The verification gate

Status: built for snap sync, Clone and Instant Boot (`ethrex_storage::verification`, `cmd/ethrex/verification.rs`). Not
measured on Mainnet yet. The gate of an Instant Boot follower is closed for as long as it runs. The
rebuilt database gets a fresh record before publication. All four checks start pending.

A node that got its state from somewhere else, by snap sync, a clone or Instant Boot, must not act on
it before it has been checked. The gate is one place that decides this for all three.

## While the gate is closed

| Interface | Behaviour |
|---|---|
| `engine_newPayload` | Executes the block if it can, and answers `SYNCING`. `INVALID` only for faults found before execution, and then without `latestValidHash`, which would call the parent valid |
| `engine_forkchoiceUpdated` | Follows the head, answers `SYNCING`, starts no payload |
| `engine_getPayload`, building, bundles, quotes | Refused. Quote subscriptions pause |
| `eth_syncing` | An object that says what is still missing |

A consensus client whose execution client answers `SYNCING` is optimistic, so its validators neither
attest nor propose. No new agreement with consensus clients is needed.

## What opens it

All checks refer to one block `B`, the snapshot block or the pivot.

1. **Anchor.** The block that the node's own consensus client last named as finalized in a forkchoice
   update is `B` or has it as an ancestor: the headers from there down to `B` link by their hashes,
   which are recomputed. The
   word of a publisher or a peer does not count.
2. **State.** The state root is recomputed from accounts and slots alone and equals the one in the
   header. Every stored Merkle hash equals the recomputed one. A clone does this for `B` while it
   downloads. If that has not ended when the files are complete, and after a snap sync, it happens in the
   background, for the newest state on disk, which was executed on that of `B`. That says as much about
   the state in use: its root is the one in the header of its own canonical block.
   The code is `ethrex_storage::state_walk`, the same as in a clone. The storage engine also has rules for where
   an entry has to be: in which of its two trees, and how far down. An account or slot in the wrong tree is a wrong
   state, as the engine does not find it. In a signed snapshot, whose files are used as they are, so is a stored
   hash in a wrong place, as the publisher has checked it. In any other database that is counted
   and logged, because all accounts and slots are right and the node has made it itself.
   Slots of destroyed contracts can stay in the file, with an earlier storage generation than any later contract
   gets. The check makes sure of that: a slot whose generation is still to come is a wrong state in every database.
3. **Structure.** Page allocation, the bytecode of all accounts and all other that is stored, all headers, and every record of the
   history with its checksum, read from disk past all caches. For a clone also that all headers from genesis
   lead to `B`, and that the stored bodies are the ones of their headers. It runs in the background, unless
   a clone has done all of it during the download. Of `check-db --deep` only the
   page of the previous state root is left out: that command reports it, but does not fail on it.
4. **Execution.** 64 canonical blocks after `B` were executed on this state, with matching state
   roots, receipts and gas. They count when they are executed, so nothing runs twice.

None of them follows from another. The root says nothing about pages that are used twice, about history,
or about whether bytecode is there, and a signature says who vouches for the data and not that it is right.

Block `B` has to be canonical for all of them. The order does not matter.

## The record

The file `verification.json` lies next to the database. It has an ID of its own for each arrival of a
state, so a check that began before another snap sync does not count for it. It names `B`, its state root, the method, and
each check that passed with its block, time and ethrex version. It is replaced as a whole, so a crash
leaves the old or the new one. It is no part of a snapshot, so nobody inherits the word of a publisher.

- It is written before the first byte of foreign state can be used: before snap sync activates its
  pivot, into a clone before that replaces the datadir, and into the rebuilt Instant Boot database
  before its directory is renamed.
- If that pivot is not installed after all, because of an error or a crash, what the file said before
  holds again. It keeps that until the pivot is there for good, after the history is synced to disk.
  Until then, the content of the database decides which of the two applies.
- Other resets of the database delete the file with it.
- The gate is closed as long as one of the four checks is missing. A restart goes on with those.
- Without the file, the database was made before the gate existed, or by executing from genesis. It is
  used as before. A file that cannot be read stops the start.

While the state is not verified, a block that fails is not called invalid: the state may be what is
wrong. The node answers with an error, and the check of the state finds out.

A wrong state root, a wrong stored hash or a different finalized block is final at once. Trouble of this
machine, such as a full disk, a failed read, a lack of memory or a write with an unknown outcome, says nothing about the data: the gate stays
closed, and the check is repeated for as long as it takes, with pauses of up to five minutes. Any other
failure is final the third time. Then:

1. The failure is written to the file.
2. The node shuts down and starts itself again.
3. That start deletes the database, with the same crash-safe steps as other resets, and notes that.
4. Snap sync starts, whatever `--syncmode` says. No snapshot is tried until a snap sync has succeeded.

The same happens if a start fails on a snapshot whose structure was not checked yet, and the error is not
about this machine: the checks would never get to run.

From then on the database is a new one. The gate is open again until snap sync writes a new record: on a
chain that is too short for snap sync, everything in it was executed from genesis.

A crash between any of these steps leads to the same end.

## Databases from before the gate

A database without a record is used as before. With `--verify-database` its operator asks for the same
checks: the start writes a record for the state on disk, and the gate closes until they have passed. Before
it changes the database, moves it or opens it for writing, it notes the request in `verification.request`, so
that a start that fails or is killed after that does not lose it. One that ends before has done nothing to the
database, and has to be asked again. Otherwise once is enough: until the checks have passed,
each restart begins them again, also without the option. A validator on that node does not attest meanwhile. If a reorg replaces that block before it is final, the verification begins again with the
state that is on disk then. The checks need 64 blocks after the state on disk, some of which the start may execute
again, and finality for its block. On Mainnet expect up to about 13 minutes, and longer on a slow machine.

From the start that asks for it until the checks have passed, such a database is never deleted, also not
by an automatic reset, by dev mode or by a snap sync that would take its place. The node uses full sync
meanwhile. If a check fails, the node stops, and later starts refuse it until it is restored or deleted. Once all checks have passed, it is treated like
any other database again: a node that was off for too long can use snap sync.

## Order of the methods

`auto` goes from the fastest to the most independent: Instant Boot, Clone, snap sync. Each falls back
to the next. Instant Boot becomes part of `auto` only after measurements on a real network and after this
gate exists for it. `--syncmode clone` skips Instant Boot.

## Open points

- Switching from an Instant Boot follower to the rebuilt database without a restart.
- The page check locks out checkpoints for its duration, about two minutes on Mainnet.
- Durations on Mainnet: the state check, and all of it after a snap sync.
