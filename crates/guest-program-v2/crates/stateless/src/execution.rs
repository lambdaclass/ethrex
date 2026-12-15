//! Block execution (`fork.py:execute_block` from its block environment on, `apply_body`,
//! `process_withdrawals`, `process_general_purpose_requests`,
//! `process_checked_system_transaction`).
//!
//! `apply_body` runs on the state overlay over the witness: the two system calls at block
//! access index 0, the transactions at `i + 1`, then at `n + 1` the withdrawals and the four
//! request system calls, then the block access list. Under BPO2's rules
//! (`bpo2/fork.py:apply_body`) the same order holds with two request system calls and no access
//! list, so no item limit either. Each transaction is decoded again, one at a time, and nothing
//! of it is kept but what the block's checks need: its receipt is encoded
//! into one reused buffer and hashed into its leaf of the receipts trie at once, its bloom is
//! merged into the block's, and its deposits are appended to the executed requests.
//!
//! Memory, with `g` the block's gas limit and `g / 2000` its access list's item limit:
//!
//! - Reads: the overlay (`evm::state`) fails the block at the read that passes the item limit,
//!   so the entries reads create there and in the witness caches stay within it, whatever the
//!   system calls and the withdrawals, which no block gas pays for, read. The overlay's and
//!   the caches' tables are index tables over dense entries (`primitives::hash_table`), which
//!   a valid Amsterdam block's access list sizes up front (up to 2^16 entries a table,
//!   `block::access_list_counts`) and which grow past that, and in a BPO2 block as it reads,
//!   leaving 8 bytes a dead slot and never an entry: about 400 bytes an item, beside the
//!   witness nodes on its path.
//!   An entry that only warms an address or a slot is made only by a frame that holds the
//!   access's cold cost (a slot's 2,100 gas, an account's 2,600, 3,000 on Amsterdam, an
//!   SSTORE's 2,301-gas sentry), which pays it or, when the charge fails, halts and burns at
//!   least it; a frame short of it is told a cold access by lookups that add nothing, and
//!   BPO2's reads before a charge it cannot pay keep nothing (`State::account_uncached`), so a
//!   block makes at most one for each 2,100 gas its transactions spend before refunds:
//!   `g / 2,100` on Amsterdam, whose block gas counts gas before refunds (EIP-7778), and
//!   `1.25 g / 2,100` on BPO2, whose block gas counts it after them, each refund at most a fifth
//!   of a transaction's gas, so `g (1 + 1/5 + 1/25 + ...)` before refunds fits a block.
//! - Change records (`evm::state`): fewer than `(g + 180,000,000) / 2000`, about 100 bytes
//!   each: 12 MB for 60,000,000 gas, 19 MB for 200,000,000.
//! - The block access list's encoding: about 150 bytes an item for its sorted lists and its
//!   bytes, allocated once: 4.5 MB for 60,000,000 gas, 15 MB for 200,000,000.
//! - Receipts: 35 bytes per executed transaction (its leaf reference and level, in chunks of
//!   256), and each costs at least `TX_BASE` (12,000) of the block's execution gas: 0.2 MB for
//!   60,000,000 gas, 0.6 MB for 200,000,000. The receipt buffer grows by doubling to the largest
//!   receipt, about 270 bytes plus its logs, which a transaction's 2^24 execution gas bounds
//!   at about 2.1 MB (8 gas a byte of data): at most 8.4 MB spent.
//! - Deposits: 192 bytes per deposit log, which costs at least 5,358 gas (a log, one topic,
//!   576 bytes of data): at most 2.2 MB for 60,000,000 gas and 7.2 MB for 200,000,000. The
//!   buffer is sized once for the payload's deposits, which a valid block produces exactly,
//!   capped at what the gas limit can log; a block that logs more than its payload lists,
//!   which is invalid, grows it by doubling, to at most 28.7 MB spent for 200,000,000 gas.
//! - Withdrawals: incorporated one at a time ([`process_withdrawals`]), so the journal holds
//!   one withdrawal's changes, however many the block has.
//! - The block diff (`evm::state`): 20 bytes per account written and 56 per slot a
//!   transaction writes. Every written account and slot is read first, so they stay within
//!   the item limit: about 2 MB for 60,000,000 gas, 6 MB for 200,000,000.
//! - The post-state root (`trie::post_state`), one trie at a time, its arena reused: each
//!   write copies the nodes on its path that no earlier write copied, about 70 bytes each, and
//!   adds at most four nodes; writes stay within the item limit too. A secured trie's paths are
//!   under 10 nodes deep; writes scattered through 8 levels of full branches cost about 420
//!   bytes each (`trie/tests/memory_bound.rs`), 13 MB for 60,000,000 gas, 42 MB for
//!   200,000,000.
//!
//! Each total adds the EVM's buffers (`evm::frames`) and leaves out the witness itself (its
//! index and decoded tries, which grow with the input). The heap is 507 MiB, about 531 MB.
//!
//! - A valid 60,000,000-gas block: the EVM's 171.5 MB (`evm::frames`) and its reads, change
//!   records 12, access list 4.5, receipts 8.6, deposits 2.2, block diff 2, post-state root 13.
//! - A valid 200,000,000-gas block, the gas limit of Sepolia's blocks: the components compete
//!   for the same gas, so a sum of their bounds overstates what one block holds. The heap
//!   budget for such a block, with trie paths of at most 12 nodes, is a peak of about 430 MiB.
//! - A crafted pre-state, whose system contracts run arbitrary code with 30,000,000 gas each,
//!   adds the frame buffer's counted growth past its pool (`evm::frames`: 58 MB against 19)
//!   and the transient keys its calls store, 104 bytes each in the table's reused memory.
//! - A crafted parent can commit to a witness whose branches reference one node from all 16
//!   slots, a few entries standing for a trie where every path runs 64 branches deep. No
//!   secured trie of real keys shares a node between key positions, and the spec, whose
//!   `_decode_witness_node` builds a fresh node per reference, expands that shape without
//!   bound and never returns, so there is no verdict of the spec's to match. The post-state
//!   root then copies about 60 branches a write, about 4.3 KB (3.2 KB with paths that part
//!   after 10 levels, `trie/tests/memory_bound.rs`): about 130 MB for 60,000,000 gas and
//!   430 MB for 200,000,000.

use alloc::vec::Vec;

use crypto::Crypto;
use evm::execution::{self, BlockEnv, BlockGas, TxError};
use evm::fork::Fork;
use evm::interpreter::Pool;
use evm::logs::Logs;
use evm::state::{EMPTY_ACCOUNT, Fatal, State, StateError, StateSource};
use primitives::{Address, B256, U256};
use ssz::{ExecutionPayload, NewPayloadRequest};
use trie::IndexLeaves;

use crate::Stage;
use crate::block::{self, BLOCK_ACCESS_LIST_ITEM_GAS};
use crate::receipts::{self, BLOOM_SIZE, Bloom};
use crate::requests::{self, Deposits, RequestsHash};

/// EIP-4788's beacon roots contract (`BEACON_ROOTS_ADDRESS`).
pub const BEACON_ROOTS_ADDRESS: Address = Address([
    0x00, 0x0f, 0x3d, 0xf6, 0xd7, 0x32, 0x80, 0x7e, 0xf1, 0x31, 0x9f, 0xb7, 0xb8, 0xbb, 0x85, 0x22,
    0xd0, 0xbe, 0xac, 0x02,
]);

/// EIP-2935's block hash history contract (`HISTORY_STORAGE_ADDRESS`).
pub const HISTORY_STORAGE_ADDRESS: Address = Address([
    0x00, 0x00, 0xf9, 0x08, 0x27, 0xf1, 0xc5, 0x3a, 0x10, 0xcb, 0x7a, 0x02, 0x33, 0x5b, 0x17, 0x53,
    0x20, 0x00, 0x29, 0x35,
]);

/// EIP-7002 (`WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS`).
pub const WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS: Address = Address([
    0x00, 0x00, 0x09, 0x61, 0xef, 0x48, 0x0e, 0xb5, 0x5e, 0x80, 0xd1, 0x9a, 0xd8, 0x35, 0x79, 0xa6,
    0x4c, 0x00, 0x70, 0x02,
]);

/// EIP-7251 (`CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS`).
pub const CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS: Address = Address([
    0x00, 0x00, 0xbb, 0xdd, 0xc7, 0xce, 0x48, 0x86, 0x42, 0xfb, 0x57, 0x9f, 0x8b, 0x00, 0xf3, 0xa5,
    0x90, 0x00, 0x72, 0x51,
]);

/// EIP-8282's builder deposit contract (`BUILDER_DEPOSIT_CONTRACT_ADDRESS`).
pub const BUILDER_DEPOSIT_CONTRACT_ADDRESS: Address = Address([
    0x00, 0x00, 0xbf, 0xf4, 0x69, 0x84, 0xe3, 0x72, 0x56, 0x91, 0xfa, 0x54, 0x0a, 0x8c, 0x75, 0x89,
    0x30, 0x0d, 0x82, 0x82,
]);

/// EIP-8282's builder exit contract (`BUILDER_EXIT_CONTRACT_ADDRESS`).
pub const BUILDER_EXIT_CONTRACT_ADDRESS: Address = Address([
    0x00, 0x00, 0x64, 0xd6, 0x78, 0x50, 0x5a, 0xd4, 0x8f, 0x8c, 0xcb, 0x09, 0x3b, 0xc6, 0x56, 0x13,
    0x80, 0x0e, 0x82, 0x82,
]);

/// The request system calls after the withdrawals, in the spec's order, which is their
/// request types' order.
const REQUEST_CONTRACTS: [(u8, Address); 4] = [
    (
        requests::WITHDRAWAL_REQUEST_TYPE,
        WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
    ),
    (
        requests::CONSOLIDATION_REQUEST_TYPE,
        CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
    ),
    (
        requests::BUILDER_DEPOSIT_REQUEST_TYPE,
        BUILDER_DEPOSIT_CONTRACT_ADDRESS,
    ),
    (
        requests::BUILDER_EXIT_REQUEST_TYPE,
        BUILDER_EXIT_CONTRACT_ADDRESS,
    ),
];

/// `GWEI_TO_WEI`.
const GWEI_TO_WEI: u64 = 1_000_000_000;

/// What `apply_body` leaves for the checks that end `execute_block`.
pub struct BlockOutput {
    pub gas: BlockGas,
    /// `root(receipts_trie)`; `None` only if a receipt was refused, which no encoding is.
    pub receipts_root: Option<B256>,
    /// `logs_bloom(block_logs)`.
    pub bloom: Bloom,
    /// `compute_requests_hash(requests)` of the executed requests.
    pub requests_hash: B256,
    /// `rlp.encode(block_access_list)`.
    pub block_access_list: Vec<u8>,
}

/// The stage a failed read stops at: a storage trie whose root node is missing or that holds a
/// malformed node fails where it is decoded, at its first read (`get_storage`); every other failed
/// read fails execution.
fn fatal_stage(fatal: Fatal) -> Stage {
    match fatal {
        Fatal::State(StateError::MissingStorageRoot | StateError::MalformedNode) => {
            Stage::TrieDecode
        }
        Fatal::State(StateError::MissingStateRoot) => Stage::StateRootLookup,
        _ => Stage::Execution,
    }
}

fn state_stage(error: StateError) -> Stage {
    fatal_stage(Fatal::State(error))
}

fn transaction_stage(error: TxError) -> Stage {
    match error {
        TxError::Fatal(fatal) => fatal_stage(fatal),
        TxError::Invalid | TxError::Blocked(_) => Stage::Execution,
    }
}

/// `apply_body` and the requests and access list it ends with: everything `execute_block`
/// (BPO2: `state_transition`) does between the block environment and the post-state root, under
/// fork `F`'s rules. `env` is the block environment and `chain_id` the input's. A fork without a
/// block access list records none and has no item limit; one without EIP-8282 makes two request
/// system calls, not four.
pub fn apply_body<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    env: &BlockEnv<'_>,
    request: &NewPayloadRequest<'_>,
    chain_id: u64,
    crypto: &C,
) -> Result<BlockOutput, Stage> {
    let payload = &request.execution_payload;
    let mut logs = Logs::new();
    let mut pool = Pool::default();

    let item_limit = env.gas_limit / BLOCK_ACCESS_LIST_ITEM_GAS;
    if F::BLOCK_ACCESS_LIST {
        state.limit_access_list_items(usize::try_from(item_limit).unwrap_or(usize::MAX));
    } else {
        state.without_access_list();
    }
    state.set_access_index(0);
    let parent_hash = env.block_hashes.last().ok_or(Stage::Execution)?;
    for (target, data) in [
        (BEACON_ROOTS_ADDRESS, &request.parent_beacon_block_root.0),
        (HISTORY_STORAGE_ADDRESS, &parent_hash.0),
    ] {
        // Unchecked: whatever the call does, the block goes on.
        execution::process_system_transaction::<F, _, _>(
            state, env, &mut logs, &mut pool, &target, data, crypto,
        )
        .map_err(transaction_stage)?;
    }

    let count = payload.transactions.len();
    let mut gas = BlockGas::default();
    let mut receipts = IndexLeaves::new(count);
    let mut receipt = Vec::new();
    let mut bloom = [0u8; BLOOM_SIZE];
    let mut deposits = Deposits::new(
        chain_id,
        request.execution_requests.deposits.as_bytes().len(),
        env.gas_limit,
    );
    for (index, raw) in payload.transactions.iter().enumerate() {
        crypto::profile_scope!(Receipts);
        let executed = execution::process_transaction::<F, _, _>(
            state, env, &mut gas, &mut logs, &mut pool, index, raw, crypto,
        )
        .map_err(transaction_stage)?;
        let receipt_bloom = receipts::logs_bloom_into(&logs, &mut bloom, crypto);
        // The transaction decoded, so a first byte below 0x80 is its type.
        let type_byte = raw.first().copied().filter(|byte| *byte < 0x80);
        receipts::encode_receipt(
            &mut receipt,
            type_byte,
            executed.succeeded,
            gas.cumulative_gas_used,
            &receipt_bloom,
            &logs,
        );
        receipts.push(&receipt, crypto).ok_or(Stage::Execution)?;
        deposits.add(&logs);
    }

    let post_index = count
        .checked_add(1)
        .and_then(|index| u32::try_from(index).ok())
        .ok_or(Stage::Execution)?;
    state.set_access_index(post_index);
    process_withdrawals(state, payload, crypto).map_err(fatal_stage)?;

    // process_general_purpose_requests.
    let mut requests_hash = RequestsHash::new();
    let deposits = deposits.requests().ok_or(Stage::Execution)?;
    requests_hash.add(requests::DEPOSIT_REQUEST_TYPE, deposits, crypto);
    let contracts = if F::BUILDER_REQUESTS {
        &REQUEST_CONTRACTS[..]
    } else {
        REQUEST_CONTRACTS.get(..2).unwrap_or_default()
    };
    for (request_type, target) in contracts {
        process_checked_system_transaction::<F, S, C>(
            state, env, &mut logs, &mut pool, target, crypto,
        )?;
        requests_hash.add(*request_type, pool.last_output(), crypto);
    }

    // build_block_access_list, then validate_block_access_list_gas_limit. The overlay has failed
    // the block already if its reads alone passed the limit; this counts every item.
    let mut block_access_list = Vec::new();
    if F::BLOCK_ACCESS_LIST {
        let items = state
            .block_access_list(&mut block_access_list)
            .map_err(fatal_stage)?;
        if items as u64 > item_limit {
            return Err(Stage::Execution);
        }
    }

    Ok(BlockOutput {
        gas,
        receipts_root: receipts.root(crypto),
        bloom,
        requests_hash: requests_hash.finish(crypto),
        block_access_list,
    })
}

/// `process_withdrawals`: every withdrawal's amount, in Gwei, credited to its address in one
/// transaction state incorporated at index `n + 1`.
///
/// Withdrawals cost no gas, so only the block's size bounds their number (about 335,000 under
/// `MAX_RLP_BLOCK_SIZE`). Each is incorporated as soon as it is credited, so the journal holds one
/// withdrawal's changes instead of up to three for each: incorporations at one index each compare
/// with the index's start and replace each other's records (`update_builder_from_tx`), and a credit
/// reads nothing that depends on where its transaction state began, so they leave what the spec's
/// one incorporation leaves. The accounts they read count toward the overlay's item limit like any
/// other read.
fn process_withdrawals<'a, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    payload: &ExecutionPayload<'_>,
    crypto: &C,
) -> Result<(), Fatal> {
    crypto::profile_scope!(Withdrawals);
    state.begin_transaction();
    for withdrawal in payload.withdrawals.iter() {
        let (_, _, address, amount) = block::withdrawal_fields(withdrawal);
        // At most 2^64 Gwei, under 2^94 wei.
        let amount = U256::from_u64(amount).wrapping_mul(U256::from_u64(GWEI_TO_WEI));
        state.create_ether(&Address(*address), amount, crypto)?;
        state.commit_transaction(crypto)?;
    }
    Ok(())
}

/// `process_checked_system_transaction`: the system call of a request contract, which must
/// have code and must not fail. Its output is left for [`Pool::last_output`].
fn process_checked_system_transaction<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    env: &BlockEnv<'_>,
    logs: &mut Logs,
    pool: &mut Pool,
    target: &Address,
    crypto: &C,
) -> Result<(), Stage> {
    // The spec reads the code through a throwaway transaction state, so these reads do not
    // reach the block access list there. Here they flag the target's account as read and count
    // it as an item, which changes nothing: when the code is empty the block fails, and
    // otherwise the system call reads the same account (`resolve_delegated_code_address`)
    // before anything else.
    let code_hash = state
        .account(target, crypto)
        .map_err(fatal_stage)?
        .unwrap_or(EMPTY_ACCOUNT)
        .code_hash;
    if state.code(&code_hash).map_err(state_stage)?.is_empty() {
        return Err(Stage::Execution);
    }
    let succeeded = execution::process_system_transaction::<F, _, _>(
        state,
        env,
        logs,
        pool,
        target,
        &[],
        crypto,
    )
    .map_err(transaction_stage)?;
    if succeeded {
        Ok(())
    } else {
        Err(Stage::Execution)
    }
}

/// The comparisons that end `execute_block` (BPO2: `state_transition`), in its order, against
/// the header the payload implies: gas used, state root, receipts root, bloom, blob gas used,
/// requests hash and, for a fork with one, the block access list. The transactions and
/// withdrawals roots are left out: the header's are the roots of the payload's own transactions
/// and withdrawals, the tries the spec rebuilds here from the same bytes, which strict decoding
/// re-encodes unchanged. `requests_hash` is the payload's; the block access list is compared as
/// bytes, `rlp(built list)` against the payload's, which is equal exactly when their hashes are
/// (barring a keccak collision).
pub fn check_outputs<F: Fork>(
    output: &BlockOutput,
    payload: &ExecutionPayload<'_>,
    requests_hash: &B256,
    state_root: &B256,
) -> Result<(), Stage> {
    let gas_used = output.gas.execution_gas_used.max(output.gas.state_gas_used);
    if gas_used != payload.gas_used {
        return Err(Stage::GasUsed);
    }
    if *state_root != payload.state_root {
        return Err(Stage::StateRoot);
    }
    if output.receipts_root != Some(payload.receipts_root) {
        return Err(Stage::ReceiptsRoot);
    }
    if output.bloom != *payload.logs_bloom {
        return Err(Stage::Bloom);
    }
    if output.gas.blob_gas_used != payload.blob_gas_used {
        return Err(Stage::BlobGasUsed);
    }
    if output.requests_hash != *requests_hash {
        return Err(Stage::RequestsHash);
    }
    if F::BLOCK_ACCESS_LIST && output.block_access_list != payload.block_access_list {
        return Err(Stage::Bal);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use primitives::hex;

    #[test]
    fn system_contract_addresses_are_the_specs() {
        let cases = [
            (
                BEACON_ROOTS_ADDRESS,
                "000f3df6d732807ef1319fb7b8bb8522d0beac02",
            ),
            (
                HISTORY_STORAGE_ADDRESS,
                "0000f90827f1c53a10cb7a02335b175320002935",
            ),
            (
                WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
                "00000961ef480eb55e80d19ad83579a64c007002",
            ),
            (
                CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
                "0000bbddc7ce488642fb579f8b00f3a590007251",
            ),
            (
                BUILDER_DEPOSIT_CONTRACT_ADDRESS,
                "0000bff46984e3725691fa540a8c7589300d8282",
            ),
            (
                BUILDER_EXIT_CONTRACT_ADDRESS,
                "000064d678505ad48f8ccb093bc65613800e8282",
            ),
        ];
        for (address, expected) in cases {
            assert_eq!(hex::encode(&address.0), expected);
        }
        let types: Vec<u8> = REQUEST_CONTRACTS.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(types, [1, 2, 3, 4]);
    }

    #[test]
    fn a_storage_trie_that_does_not_decode_stops_at_trie_decoding() {
        for (error, stage) in [
            (StateError::MissingStorageRoot, Stage::TrieDecode),
            (StateError::MalformedNode, Stage::TrieDecode),
            (StateError::Placeholder, Stage::Execution),
            (StateError::MalformedAccount, Stage::Execution),
            (StateError::MalformedStorage, Stage::Execution),
            (StateError::MissingCode, Stage::Execution),
        ] {
            assert_eq!(state_stage(error), stage, "{error:?}");
            assert_eq!(
                transaction_stage(TxError::Fatal(Fatal::State(error))),
                stage
            );
        }
        assert_eq!(transaction_stage(TxError::Invalid), Stage::Execution);
        assert_eq!(fatal_stage(Fatal::Arithmetic), Stage::Execution);
        assert_eq!(fatal_stage(Fatal::UnknownAncestor), Stage::Execution);
        assert_eq!(fatal_stage(Fatal::AccessListItems), Stage::Execution);
    }
}
