# Upgrades

## Sequencer and prover versions

Each committed batch stores the git commit hash of the sequencer build that produced it. The OnChainProposer uses that commit hash to look up the verifier key in its `verificationKeys` mapping. When the sequencer is upgraded, all batches committed before the upgrade must be proved with the prover matching the old version, and all batches committed after the upgrade must be proved with a prover built from the new version.

Keep the old prover running after the upgrade, connected to the new sequencer, until the batches sealed by the old version are verified. If the old version didn't send a [seal generation](../architecture/prover.md#batches-replaced-while-they-are-proven) to the provers, the proof that a prover was working on when the sequencer was upgraded is dropped, since the batch may have been replaced before the upgrade, and the prover makes it again.

## Registering a new verification key

This is not optional on an upgrade. `commitBatch` rejects a commit hash it holds
no key for, so an upgraded sequencer commits **nothing** until its key is
registered: every commit reverts with `MissingVerificationKeyForCommit()`
(selector `0xf6b9798e`) while the L2 keeps producing blocks, which reads as a
stuck committer rather than a missing key. Nothing is lost — register the key and
the pending batch is committed on the next attempt.

Use `rex l2 register-vk`, which derives the commit hash, routes the call, and
reads the mapping back:

```
rex l2 register-vk \
  --commit <GIT_SHA> \
  --vk <VERIFICATION_KEY> \
  --on-chain-proposer <ON_CHAIN_PROPOSER_ADDRESS> \
  --timelock <TIMELOCK_ADDRESS> \
  --private-key <SECURITY_COUNCIL_PK>
```

Add `--prover risc0` for a RISC0 deployment, and `--dry-run` to print the derived
commit hash and the key currently on chain without sending.

Two details this gets right, and which are easy to get wrong by hand:

- **The hashed value is the full git sha the binary reports**, as ASCII — the
  segment after `HEAD-` in `ethrex --version`. Hashing an abbreviated sha
  produces a different key, and the only symptom is that commits keep reverting.
- **`upgradeSP1VerificationKey` is `onlyOwner`, and that owner is the Timelock**
  in any deployment made since v9.0.0, so the call must be routed through
  `emergencyExecute` (Security Council) or Governance `schedule` + `execute`.
  Sending it straight to the OnChainProposer from an EOA reverts with
  `OwnableUnauthorizedAccount`.

To read a mapping entry directly (`1` is the SP1 verifier ID, `2` is RISC0):

```
rex l2 call <ON_CHAIN_PROPOSER_ADDRESS> \
  "verificationKeys(bytes32,uint8)(bytes32)" \
  <KECCAK_GIT_COMMIT> \
  <PROVER_ID>
```

## Batches sealed before the upgrade

The committer only submits a batch if the rollup store has the hash of the last block it was sealed with. Releases that didn't store that hash leave the batches they sealed without it. The ones already committed on L1 are fine, but the first one that isn't stops the committer, which reports `there is no record of the blocks batch <N> was sealed with` on every try.

Before stopping a sequencer of such a release, wait until it commits the batches that it has sealed. Otherwise, stop the new one and revert its rollup store to the last committed batch, for the later ones to be sealed again from the same blocks:

```
ethrex l2 revert-batch --local-only <N - 1> --datadir <L2 datadir>
```

It keeps the batch it is given and removes the ones after it. Without `--delete-blocks` the L2 blocks stay. Batches of such a release can't be given to the command with `--delete-blocks`, nor can the ones that a node got from its peers: without the hash of their last block, the command can't check that the blocks in the database are the ones of the batch, so it changes nothing. Batch 0 is the exception, because its block is the genesis one.

If the command is interrupted, run it again with the same options, and it goes on with what was left. If `revertBatch` had already been called on L1, a second call fails, so add `--local-only` then. If the contract was paused with `--pause`, unpause it with `ethrex l2 unpause`.

Don't leave `--local-only` out. Without it, the command also calls `revertBatch` on the `OnChainProposer` if it has a sequencer signer, which it takes from `SEQUENCER_PRIVATE_KEY` or `SEQUENCER_REMOTE_SIGNER_URL` too, and on L1 that removes the batch it is given as well: `N - 1`, which is committed already. With `--local-only` nothing is sent to L1, whatever signer there is.

The rollup store also needs a complete batch 0. Without it the node doesn't start, and reports `the rollup store has data of batches but no complete batch 0`. Releases before v9 didn't store all of it. If one of those was the last to use the datadir, start v34 on it once, which completes it, and then the new release.

## Rolling back to an earlier release

Releases that store the fee config of each block by the hash of the block, in `fee_configs_by_hash`, move there the ones stored by number when they first start. After that, going back to a release that stores them by number isn't supported on the same datadir, and deleting checkpoints doesn't change it. Make a copy of the datadir before the upgrade, and restore that copy to go back. [Handing over to a new version](#handing-over-to-a-new-version) describes what fails otherwise.

An earlier release can use the same datadir only if going back doesn't cross that change: either it also uses `fee_configs_by_hash`, or no release that uses it has ever started on the datadir. The checkpoints may still have to be deleted. Each `checkpoint_batch_N` directory in the L2 datadir has its database in `generation_K/store`. Releases before that layout look for the database in `checkpoint_batch_N` itself, find none, and go on with an empty one as if it were the state of the batch. So stop the node and delete the `checkpoint_batch_*` directories before starting one of those releases. It creates again the ones it needs.

A sequencer that follows another one keeps the checkpoint of the last batch committed on L1, to go on from it when it takes over, and deletes the ones before the last verified batch. If it doesn't have it by then, because it wasn't running for example, it executes again the blocks after the last checkpoint that it has, or all of them if it has none. That can take long.

## Replacing the SP1 verifier

A new verification key is enough while the prover stays on the same SP1 version. A new SP1 version can also change the Groth16 circuit its proofs are wrapped in, and an `SP1VerifierGroth16` contract only accepts proofs from its own circuit: it checks the first four bytes of the proof against its `VERIFIER_HASH` and reverts with `WrongVerifierSelector` otherwise. Moving from SP1 5 to SP1 6 is such a change.

The OnChainProposer reads the verifier from `SP1_VERIFIER_ADDRESS`, the same for every batch. If that is Succinct's [`SP1VerifierGateway`](https://docs.succinct.xyz/docs/sp1/verification/contract-addresses), it routes each proof to the verifier of its SP1 version and there is nothing to replace. If it is a verifier of its own, which is what the deployer creates by default, replace it:

1. Let every batch committed by the old version be verified first, with the old prover: once the verifier is replaced, their proofs no longer verify. `upgradeSP1Verifier` enforces it, reverting with `UnverifiedBatchesPending` while `lastVerifiedBatch` is below `lastCommittedBatch`.
2. Deploy the new `SP1VerifierGroth16` from [sp1-contracts](https://github.com/succinctlabs/sp1-contracts), at the version that matches the prover's SP1 release (for example `v5.0.0` for SP1 5 and `v6.1.0` for SP1 6).
3. From the OnChainProposer owner, which is the Timelock on deployments since v9, call `upgradeSP1Verifier(address)` with the new verifier's address, and register the new version's verification key as described above.
4. Start the new sequencer and prover.

A deployment whose OnChainProposer predates `upgradeSP1Verifier` upgrades its implementation first, and can set the verifier in the same Timelock call: `upgradeToAndCall(<new implementation>, <calldata of upgradeSP1Verifier(<new verifier>)>)`. The same check applies, so the whole call reverts if a batch is still unverified.

### Verification key artifacts

The verification key that goes on-chain is obtained when you build the prover.

For SP1 it is stored at:

  - `crates/l2/prover/src/guest_program/src/sp1/out/riscv32im-succinct-zkvm-vk-bn254`.

  - If proving with Aligned, use the `u32` form generated alongside it at `crates/l2/prover/src/guest_program/src/sp1/out/riscv32im-succinct-zkvm-vk-u32`.

For RISC0 it is stored at:
  - `crates/l2/prover/src/guest_program/src/risc0/out/riscv32im-risc0-vk`


## Upgrade sequencer with zero downtime

This is a **test/example** flow for local development. It demonstrates a zero-downtime handover by running two sequencers in parallel and coordinating the handoff using `--admin.start-at` and `POST /state-updater/stop-at/<N>`.

1. First, initialize L1:

```bash
cd crates/l2
make rm-db-l1 init-l1
```

2. Then deploy the contracts:

```bash
cd crates/l2
rm -rf ../../dev_ethrex_l*; make deploy-l1
```

3. Start the prover and point it at both proof coordinators:

```bash
./target/release/ethrex \
        l2 prover \
        --proof-coordinators tcp://127.0.0.1:3900 tcp://127.0.0.1:3901 \
        --backend exec
```

4. Start the first sequencer (from the repo root):

```bash
export $(cat cmd/.env | xargs); export COMPILE_CONTRACTS=true; target/release/ethrex \
    l2 --no-monitor \
    --network fixtures/genesis/l2.json \
    --datadir dev_ethrex_l2_a \
    --http.addr 127.0.0.1 --http.port 1729 --authrpc.port 8551 \
    --metrics --metrics.port 3702 \
    --p2p.addr 127.0.0.1 --p2p.port 30303 --discovery.port 30303 \
    --admin-server.addr 127.0.0.1 --admin-server.port 5555 \
    --proof-coordinator.addr 127.0.0.1 --proof-coordinator.port 3900 \
    --state-updater.sequencer-registry ${ETHREX_DEPLOYER_SEQUENCER_REGISTRY_ADDRESS} \
    --l1.bridge-address ${ETHREX_WATCHER_BRIDGE_ADDRESS} \
    --l1.on-chain-proposer-address ${ETHREX_COMMITTER_ON_CHAIN_PROPOSER_ADDRESS} \
    --eth.rpc-url http://localhost:8545 \
    --watcher.block-delay 0 \
    --osaka-activation-time 1761677592 \
    --block-producer.coinbase-address 0x0007a881CD95B1484fca47615B64803dad620C8d \
    --block-producer.base-fee-vault-address 0x000c0d6b7c4516a5b274c51ea331a9410fe69127 \
    --block-producer.operator-fee-vault-address 0xd5d2a85751b6F158e5b9B8cD509206A865672362 \
    --block-producer.operator-fee-per-gas 1000000000 \
    --committer.l1-private-key 0x385c546456b6a603a1cfcaa9ec9494ba4832da08dd6bcf4de9a71e4a01b74924 \
    --proof-coordinator.l1-private-key 0x39725efee3fb28614de3bacaffe4cc4bd8c436257e2c8bb887c4b5c4be45e76d
```

5. In a second terminal, start the second sequencer and set `--admin.start-at` to the desired number. Keep it connected to the first sequencer via `--bootnodes` and point `--admin.l2-head-check-rpc-url` to the first sequencer’s HTTP endpoint:

```bash
export $(cat cmd/.env | xargs); export COMPILE_CONTRACTS=true;
  target/release/ethrex \
    l2 --no-monitor \
    --network fixtures/genesis/l2.json \
    --datadir dev_ethrex_l2_b \
    --http.addr 127.0.0.1 --http.port 1730 --authrpc.port 8552 \
    --metrics --metrics.port 3703 \
    --p2p.addr 127.0.0.1 --p2p.port 30304 --discovery.port 30304 \
    --admin-server.addr 127.0.0.1 --admin-server.port 5556 \
    --proof-coordinator.addr 127.0.0.1 --proof-coordinator.port 3901 \
    --state-updater.sequencer-registry ${ETHREX_DEPLOYER_SEQUENCER_REGISTRY_ADDRESS} \
    --l1.bridge-address ${ETHREX_WATCHER_BRIDGE_ADDRESS} \
    --l1.on-chain-proposer-address ${ETHREX_COMMITTER_ON_CHAIN_PROPOSER_ADDRESS} \
    --eth.rpc-url http://localhost:8545 \
    --watcher.block-delay 0 \
    --osaka-activation-time 1761677592 \
    --block-producer.coinbase-address 0x0007a881CD95B1484fca47615B64803dad620C8d \
    --block-producer.base-fee-vault-address 0x000c0d6b7c4516a5b274c51ea331a9410fe69127 \
    --block-producer.operator-fee-vault-address 0xd5d2a85751b6F158e5b9B8cD509206A865672362 \
    --block-producer.operator-fee-per-gas 1000000000 \
    --committer.l1-private-key 0x385c546456b6a603a1cfcaa9ec9494ba4832da08dd6bcf4de9a71e4a01b74924 \
    --proof-coordinator.l1-private-key 0x39725efee3fb28614de3bacaffe4cc4bd8c436257e2c8bb887c4b5c4be45e76d \
    --admin.start-at 10 \
    --bootnodes enode://bbdc069e0513b13e92093e0b51d75c0fa7c5dd7c6aad40ee5055ed307c0516c8e78499696c77f1bab41aaf8ec827e7d319f393705c8f7d876f1bd9462e5b94ab@127.0.0.1:30303 \
    --admin.l2-head-check-rpc-url http://localhost:1729
```

6. Stop the first sequencer's committer and wait until its last in-flight commitment lands on L1 (so no commitment from the first sequencer lands after the second sequencer unseals uncommitted peer batches on handover):

```bash
curl -X GET http://localhost:5555/committer/stop
```

7. Finally, stop the first sequencer at the same number:

```bash
curl -X POST http://localhost:5555/state-updater/stop-at/10
```

If a handover runs while a commitment from the first sequencer is still in flight and lands after the second sequencer unseals that batch, reconnect or restart the second sequencer while the first is still running so the first replays its committed batches, or sync the missing batch from L1.

### Handing over to a new version

The flow above runs the same version on both sequencers. When the second sequencer runs a new release:

- Prover inputs are generated at commit time for the committing version, and a proof coordinator only hands a batch to a prover of that version. A sequencer that stops sequencing also stops sending proofs. So before the handover, stop the first sequencer's committer (`GET /committer/stop`), let its prover verify every batch it committed (`lastVerifiedBatch` equals `lastCommittedBatch`), and then stop that prover. The first sequencer keeps producing blocks meanwhile.
- Register the new release's verification key before the handover, since the second sequencer cannot commit without it. When the release changes the verifier contract, as SP1 6 does, switch it at the same point: after the old batches are verified and before the new release's first proof.
- Run a prover of the new release against the second sequencer's proof coordinator. It commits the blocks the first sequencer produced after its committer stopped.
- Take the first sequencer's enode from its startup log (`Local node initialized enode=...`); the L2 RPC only serves `admin_nodeInfo` when `admin` is in its `--http.api`.
- After the handover the first sequencer stays at block `N`, so move RPC traffic to the second one before stopping the first.
- L2 P2P only accepts `NewBlock` and `BatchSealed` messages signed by the active committer (the leader sequencer in based mode), so both sequencers must use the same committer signer. The signatures also cover the chain ID and the genesis block hash, so both must run the same genesis, and a message signed for one deployment is not valid on another that shares the signer. Releases before this check signed these messages with a placeholder key and a different message format. They speak version 1 of the `based` capability and later ones only version 2, so nodes on either side of that boundary do not negotiate it and cannot sync L2 blocks and batches from each other over P2P: to upgrade across it, stop the node and restart it on the new release with its existing datadir instead of handing over.
- The fee config of each block is stored by the hash of the block. Releases before that stored it by number, and the first start of a new release moves the ones that they stored to the hashes of the canonical blocks. Going back to an older release with the same datadir isn't supported: it finds no fee config for any block. It can still start if the state of its last block is there, but it can't execute blocks again, commit them or send them to its peers. Make a copy of the datadir before the upgrade, and use that copy to go back.
