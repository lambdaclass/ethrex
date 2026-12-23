//! What `NativeRollup.advance()` can settle: the input of the EXECUTE precompile for a block, and
//! the L1 gas and transaction size that settling it takes.
//!
//! `advance()` re-executes an L2 block inside one L1 transaction. From Amsterdam on, EIP-8037 keeps
//! the regular gas of a transaction under the EIP-7825 cap whatever its gas limit, and L1 nodes
//! take no transaction over [`MAX_TX_SIZE`] in their mempools. A block whose gas limit and input
//! take more than that can never be settled, and neither can any block after it.

use bytes::Bytes;
use ethrex_blockchain::{Blockchain, WitnessBlockOutput};
use ethrex_common::constants::{DEFAULT_REQUESTS_HASH, TX_MAX_GAS_LIMIT_AMSTERDAM};
use ethrex_common::types::block_execution_witness::amsterdam_chain_config;
use ethrex_common::types::{Block, ChainConfig, Genesis, MAX_TX_SIZE};
use ethrex_common::{Address, U256};
use ethrex_l2_common::calldata::Value;
use ethrex_l2_sdk::calldata::encode_calldata;
use ethrex_levm::execute_precompile::EXECUTE_GAS_PER_WITNESS_BYTE;
use ethrex_storage_rollup::StoreRollup;

use super::l1_advancer::{
    NativeL1AdvancerError, build_ssz_stateless_input_with_requests, listed_requests,
};

// The public constants must match those of `NativeRollup.sol`, which bounds `l2GasLimit` and the
// data of a message by the same sum.

/// Regular gas of the L1 transaction that calls `advance()` besides what EXECUTE charges and what
/// grows with the input and the L1 messages.
pub const ADVANCE_BASE_GAS: u64 = 100_000;
/// Regular gas `advance()` pays for each byte of its input: 16 as calldata, and less than 1 to
/// copy it to memory.
pub const ADVANCE_GAS_PER_INPUT_BYTE: u64 = 17;
/// Regular gas `advance()` pays for each L1 message: a read from storage, and its part of the
/// Merkle root.
pub const ADVANCE_GAS_PER_L1_MESSAGE: u64 = 5_000;
/// The most bytes that the L1 transaction that calls `advance()` has, encoded and signed, besides
/// its input padded to 32 bytes: 144 of an EIP-1559 transaction without value or access list, and
/// 100 of the selector, the two arguments and the length of the input.
pub const ADVANCE_TX_OVERHEAD_BYTES: usize = 244;
/// The lowest `l2GasLimit` that `NativeRollup.sol` takes: with less, no block could deliver an L1
/// message, not even one without data that asks for 1 gas. That one takes 2 gas over what its
/// relayer transaction needs by itself, as the L2 bridge can forward 63/64 of it, rounded down.
pub const MIN_L2_GAS_LIMIT: u64 = 418_506;
/// Input that `NativeRollup.sol` keeps for what every block has in it, whatever its transactions.
/// A message it accepts fits, with its data, in the rest.
pub const BLOCK_INPUT_RESERVE: usize = 32_768;
/// State gas (EIP-8037) of `advance()`. The first call creates the most storage slots, 4: the
/// block number, the L1 message index, and the block's state root with its timestamp.
const ADVANCE_STATE_GAS: u64 = 400_000;

/// The least calldata costs (EIP-7976) for each byte, and for the transaction that carries it.
const CALLDATA_FLOOR_GAS_PER_BYTE: u64 = 64;
const CALLDATA_FLOOR_BASE_GAS: u64 = 15_000;
/// The most bytes the calldata of `advance()` has besides its input: the selector, the message
/// count, the offset and the length of the input, and its padding.
const ADVANCE_CALLDATA_OVERHEAD: u64 = 4 + 3 * 32 + 31;

/// Checks that an L2 that starts from `genesis` makes every block by the rules that the EXECUTE
/// precompile checks it by. Only the chain id of the L2 reaches the precompile, which takes the rest
/// from [`amsterdam_chain_config`]: Amsterdam's rules from the genesis on, and no later ones.
/// `advance()` cannot settle a block made by others, and neither any block after it.
pub fn check_l2_rules(genesis: &Genesis) -> Result<(), String> {
    // Every field has a name here, so that a new one does not compile until it has a place.
    let ChainConfig {
        chain_id,
        homestead_block,
        dao_fork_block,
        dao_fork_support: _, // Nothing without `dao_fork_block`.
        eip150_block,
        eip155_block,
        eip158_block,
        byzantium_block,
        constantinople_block,
        petersburg_block,
        istanbul_block,
        muir_glacier_block,
        berlin_block,
        london_block,
        arrow_glacier_block,
        gray_glacier_block,
        merge_netsplit_block,
        shanghai_time,
        cancun_time,
        prague_time,
        verkle_time,
        osaka_time,
        bpo1_time,
        bpo2_time,
        bpo3_time,
        bpo4_time,
        bpo5_time,
        amsterdam_time,
        hegota_time,
        lstar_time,
        terminal_total_difficulty,
        terminal_total_difficulty_passed,
        blob_schedule: _, // Compared below, by the entry in force.
        deposit_contract_address,
        enable_verkle_at_genesis,
    } = genesis.config;
    let block = |fork: Option<u64>| fork.map(|number| number == 0);
    let time = |fork: Option<u64>| fork.map(|time| time <= genesis.timestamp);
    let paris = terminal_total_difficulty_passed || terminal_total_difficulty == Some(U256::zero());

    // For each fork, whether it is active in the genesis, or `None` if it is not scheduled.
    let has_to_be_active = [
        ("Homestead", block(homestead_block)),
        ("EIP-150", block(eip150_block)),
        ("EIP-155", block(eip155_block)),
        ("EIP-158", block(eip158_block)),
        ("Byzantium", block(byzantium_block)),
        ("Constantinople", block(constantinople_block)),
        ("Petersburg", block(petersburg_block)),
        ("Istanbul", block(istanbul_block)),
        ("Berlin", block(berlin_block)),
        ("London", block(london_block)),
        ("Paris", Some(paris)),
        ("Shanghai", time(shanghai_time)),
        ("Cancun", time(cancun_time)),
        ("Prague", time(prague_time)),
        ("Amsterdam", time(amsterdam_time)),
    ];
    // These can be left out: Amsterdam has the rules of Osaka and its blob forks, and the others
    // change nothing after the merge. Later than the genesis, a blob fork would change the blob
    // schedule after the one that the precompile takes.
    let cannot_come_later = [
        ("Muir Glacier", block(muir_glacier_block)),
        ("Arrow Glacier", block(arrow_glacier_block)),
        ("Gray Glacier", block(gray_glacier_block)),
        ("the merge netsplit", block(merge_netsplit_block)),
        ("Osaka", time(osaka_time)),
        ("BPO1", time(bpo1_time)),
        ("BPO2", time(bpo2_time)),
    ];
    let cannot_be_scheduled = [
        ("the DAO fork", dao_fork_block.is_some()),
        ("BPO3", bpo3_time.is_some()),
        ("BPO4", bpo4_time.is_some()),
        ("BPO5", bpo5_time.is_some()),
        ("Hegota", hegota_time.is_some()),
        ("LStar", lstar_time.is_some()),
        ("Verkle", verkle_time.is_some() || enable_verkle_at_genesis),
    ];

    let inactive = has_to_be_active
        .into_iter()
        .filter(|(_, active)| *active != Some(true))
        .chain(
            cannot_come_later
                .into_iter()
                .filter(|(_, active)| *active == Some(false)),
        );
    let inactive: Vec<&str> = inactive.map(|(fork, _)| fork).collect();
    if !inactive.is_empty() {
        return Err(format!(
            "the L2 genesis has to activate {} from its own block on: advance() checks every \
             block by the rules of Amsterdam, so it cannot settle one made by earlier ones",
            inactive.join(", ")
        ));
    }
    let scheduled = cannot_be_scheduled.into_iter().filter(|(_, set)| *set);
    let scheduled: Vec<&str> = scheduled.map(|(fork, _)| fork).collect();
    if !scheduled.is_empty() {
        return Err(format!(
            "the L2 genesis cannot schedule {}: advance() checks every block by the rules of \
             Amsterdam, so it cannot settle one made by others",
            scheduled.join(", ")
        ));
    }

    let execute_config = amsterdam_chain_config(chain_id);
    let blob_schedule = genesis.config.get_fork_blob_schedule(genesis.timestamp);
    let execute_blob_schedule = execute_config.get_fork_blob_schedule(genesis.timestamp);
    if blob_schedule != execute_blob_schedule {
        return Err(format!(
            "the L2 genesis has the blob schedule {blob_schedule:?} in force, and advance() checks \
             every block by {execute_blob_schedule:?}"
        ));
    }
    let deposit_contract = execute_config.deposit_contract_address;
    if ![Address::zero(), deposit_contract].contains(&deposit_contract_address) {
        return Err(format!(
            "the L2 genesis has the deposit contract {deposit_contract_address:#x}, and advance() \
             checks the execution requests of every block by {deposit_contract:#x}: use that one, \
             or the zero address for none"
        ));
    }
    Ok(())
}

/// Regular gas that settling a block takes on L1: one with a gas limit of `l2_gas_limit`, an
/// EXECUTE input of `input_len` bytes and `l1_messages` L1 messages.
pub fn advance_regular_gas(l2_gas_limit: u64, input_len: usize, l1_messages: usize) -> u64 {
    let input_len = u64::try_from(input_len).unwrap_or(u64::MAX);
    let l1_messages = u64::try_from(l1_messages).unwrap_or(u64::MAX);
    let execute_gas =
        l2_gas_limit.saturating_add(input_len.saturating_mul(EXECUTE_GAS_PER_WITNESS_BYTE));
    let regular_gas = ADVANCE_BASE_GAS
        .saturating_add(input_len.saturating_mul(ADVANCE_GAS_PER_INPUT_BYTE))
        .saturating_add(l1_messages.saturating_mul(ADVANCE_GAS_PER_L1_MESSAGE))
        // A call gets at most 63/64 of the gas left (EIP-150).
        .saturating_add(execute_gas)
        .saturating_add(execute_gas.div_ceil(63));
    let calldata_floor = input_len
        .saturating_add(ADVANCE_CALLDATA_OVERHEAD)
        .saturating_mul(CALLDATA_FLOOR_GAS_PER_BYTE)
        .saturating_add(CALLDATA_FLOOR_BASE_GAS);
    regular_gas.max(calldata_floor)
}

/// The most bytes that the L1 transaction that settles a block with an EXECUTE input of
/// `input_len` bytes can have, whatever its nonce, its fees and its signature.
pub fn advance_tx_size(input_len: usize) -> usize {
    input_len
        .checked_next_multiple_of(32)
        .unwrap_or(usize::MAX)
        .saturating_add(ADVANCE_TX_OVERHEAD_BYTES)
}

/// Whether one L1 transaction can settle the block; see [`advance_regular_gas`] and
/// [`advance_tx_size`].
pub fn can_settle(l2_gas_limit: u64, input_len: usize, l1_messages: usize) -> bool {
    advance_regular_gas(l2_gas_limit, input_len, l1_messages) <= TX_MAX_GAS_LIMIT_AMSTERDAM
        && advance_tx_size(input_len) <= MAX_TX_SIZE
}

/// The gas limit of the L1 transaction that settles the block. What is over the EIP-7825 cap pays
/// only for state (EIP-8037).
pub fn advance_gas_limit(l2_gas_limit: u64, input_len: usize, l1_messages: usize) -> u64 {
    advance_regular_gas(l2_gas_limit, input_len, l1_messages).saturating_add(ADVANCE_STATE_GAS)
}

/// The calldata of the L1 transaction that settles a block with its EXECUTE `input`.
pub fn advance_calldata(input: Bytes, l1_messages: u16) -> Result<Bytes, NativeL1AdvancerError> {
    encode_calldata(
        "advance(uint16,bytes)",
        &[Value::Uint(U256::from(l1_messages)), Value::Bytes(input)],
    )
    .map(Bytes::from)
    .map_err(|e| NativeL1AdvancerError::Encoding(e.to_string()))
}

/// The EXECUTE input to settle `block`, a canonical block, with. It is the one that the block
/// producer checked and stored: making it again needs the state of the block's parent, which the
/// node keeps only for the last blocks. A block from before the producer stored them has none.
///
/// The EXECUTE precompile rejects a block with EIP-7685 requests, and the block producer never
/// makes one canonical, so there is no input to settle one with.
pub async fn settlement_input(
    rollup_store: &StoreRollup,
    blockchain: &Blockchain,
    block: &Block,
) -> Result<Vec<u8>, NativeL1AdvancerError> {
    if block
        .header
        .requests_hash
        .is_some_and(|hash| hash != *DEFAULT_REQUESTS_HASH)
    {
        return Err(NativeL1AdvancerError::Encoding(
            "the block has execution requests".into(),
        ));
    }
    match rollup_store.get_execute_input(block.hash()).await? {
        Some(input) => Ok(input),
        None => execute_input(blockchain, block).await,
    }
}

/// The input of the EXECUTE precompile for `block`, which is executed again, once, on its parent's
/// state to get its witness, its access list and its EIP-7685 requests. It is refused when the
/// requests are not the ones the header commits to. The block does not have to be stored.
pub async fn execute_input(
    blockchain: &Blockchain,
    block: &Block,
) -> Result<Vec<u8>, NativeL1AdvancerError> {
    // BlockchainType::L1 — None is correct for fee_configs.
    let (witness, outputs) = blockchain
        .generate_witness_and_outputs_for_blocks_with_fee_configs(std::slice::from_ref(block), None)
        .await?;
    let WitnessBlockOutput {
        block_access_list,
        requests,
    } = outputs.into_iter().next().ok_or_else(|| {
        NativeL1AdvancerError::Encoding("witness generation left out the block".into())
    })?;
    build_ssz_stateless_input_with_requests(
        &block.header,
        &block.body,
        &witness,
        block_access_list.as_ref(),
        &listed_requests(&requests),
    )
    .map_err(|e| NativeL1AdvancerError::Encoding(format!("SSZ encoding: {e}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use ethrex_common::types::{Fork, ForkBlobSchedule};
    use std::path::Path;

    type Change = fn(&mut ChainConfig);

    /// The genesis of a native rollup, a while after the UNIX epoch.
    fn native_genesis() -> Genesis {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/native_l2.json"
        );
        let mut genesis = Genesis::try_from(Path::new(path)).unwrap();
        assert_eq!(check_l2_rules(&genesis), Ok(()));
        genesis.timestamp = 1_000;
        genesis
    }

    /// The forks up to Amsterdam have to be active in the genesis, and no later one can be
    /// scheduled, not even for a time that is far away.
    #[test]
    fn l2_genesis_has_the_forks_of_the_execute_precompile() {
        let refused: [(&str, Change); 53] = [
            ("activate Homestead", |c| c.homestead_block = None),
            ("activate Homestead", |c| c.homestead_block = Some(1)),
            ("activate EIP-150", |c| c.eip150_block = None),
            ("activate EIP-150", |c| c.eip150_block = Some(1)),
            ("activate EIP-155", |c| c.eip155_block = None),
            ("activate EIP-155", |c| c.eip155_block = Some(1)),
            ("activate EIP-158", |c| c.eip158_block = None),
            ("activate EIP-158", |c| c.eip158_block = Some(1)),
            ("activate Byzantium", |c| c.byzantium_block = None),
            ("activate Byzantium", |c| c.byzantium_block = Some(1)),
            ("activate Constantinople", |c| c.constantinople_block = None),
            ("activate Constantinople", |c| {
                c.constantinople_block = Some(1)
            }),
            ("activate Petersburg", |c| c.petersburg_block = None),
            ("activate Petersburg", |c| c.petersburg_block = Some(1)),
            ("activate Istanbul", |c| c.istanbul_block = None),
            ("activate Istanbul", |c| c.istanbul_block = Some(1)),
            ("activate Berlin", |c| c.berlin_block = None),
            ("activate Berlin", |c| c.berlin_block = Some(1)),
            ("activate London", |c| c.london_block = None),
            ("activate London", |c| c.london_block = Some(1)),
            ("activate Paris", |c| {
                c.terminal_total_difficulty_passed = false;
                c.terminal_total_difficulty = Some(U256::one());
            }),
            ("activate Shanghai", |c| c.shanghai_time = None),
            ("activate Shanghai", |c| c.shanghai_time = Some(1_001)),
            ("activate Cancun", |c| c.cancun_time = None),
            ("activate Cancun", |c| c.cancun_time = Some(1_001)),
            ("activate Prague", |c| c.prague_time = None),
            ("activate Prague", |c| c.prague_time = Some(1_001)),
            ("activate Amsterdam", |c| c.amsterdam_time = None),
            ("activate Amsterdam", |c| c.amsterdam_time = Some(1_001)),
            ("activate Muir Glacier", |c| c.muir_glacier_block = Some(1)),
            ("activate Arrow Glacier", |c| {
                c.arrow_glacier_block = Some(1)
            }),
            ("activate Gray Glacier", |c| c.gray_glacier_block = Some(1)),
            ("activate the merge netsplit", |c| {
                c.merge_netsplit_block = Some(1)
            }),
            ("activate Osaka", |c| c.osaka_time = Some(1_001)),
            ("activate BPO1", |c| c.bpo1_time = Some(1_001)),
            ("activate BPO2", |c| c.bpo2_time = Some(1_001)),
            ("schedule the DAO fork", |c| c.dao_fork_block = Some(0)),
            ("schedule BPO3", |c| c.bpo3_time = Some(0)),
            ("schedule BPO3", |c| c.bpo3_time = Some(u64::MAX)),
            ("schedule BPO4", |c| c.bpo4_time = Some(0)),
            ("schedule BPO4", |c| c.bpo4_time = Some(u64::MAX)),
            ("schedule BPO5", |c| c.bpo5_time = Some(0)),
            ("schedule BPO5", |c| c.bpo5_time = Some(u64::MAX)),
            ("schedule Hegota", |c| c.hegota_time = Some(0)),
            ("schedule Hegota", |c| c.hegota_time = Some(u64::MAX)),
            ("schedule LStar", |c| c.lstar_time = Some(0)),
            ("schedule LStar", |c| c.lstar_time = Some(u64::MAX)),
            ("schedule Verkle", |c| c.verkle_time = Some(0)),
            ("schedule Verkle", |c| c.enable_verkle_at_genesis = true),
            // Prague's blob schedule, in the place of BPO2's.
            ("has the blob schedule", |c| {
                c.blob_schedule.amsterdam = None
            }),
            ("has the blob schedule", |c| {
                c.blob_schedule.amsterdam = Some(ForkBlobSchedule::default())
            }),
            ("has the deposit contract", |c| {
                c.deposit_contract_address = Address::repeat_byte(0xd0)
            }),
            ("activate London, Prague from", |c| {
                c.london_block = Some(1);
                c.prague_time = None;
            }),
        ];
        for (reason, change) in refused {
            let mut genesis = native_genesis();
            change(&mut genesis.config);
            let error = check_l2_rules(&genesis).unwrap_err();
            assert!(error.contains(reason), "{reason}: {error}");
        }
    }

    /// What the check takes has the fork and the blob schedule of the EXECUTE precompile in every
    /// block, and its deposit contract or none.
    #[test]
    fn l2_genesis_with_the_rules_of_the_execute_precompile_is_accepted() {
        let accepted: [Change; 7] = [
            |_| (),
            |c| *c = amsterdam_chain_config(c.chain_id),
            |c| c.deposit_contract_address = amsterdam_chain_config(1).deposit_contract_address,
            |c| {
                let genesis_time = Some(1_000);
                c.shanghai_time = genesis_time;
                c.cancun_time = genesis_time;
                c.prague_time = genesis_time;
                c.amsterdam_time = genesis_time;
            },
            |c| {
                c.osaka_time = Some(0);
                c.bpo1_time = Some(0);
                c.bpo2_time = Some(1_000);
                c.blob_schedule.amsterdam = None;
            },
            |c| {
                c.muir_glacier_block = Some(0);
                c.arrow_glacier_block = Some(0);
                c.gray_glacier_block = Some(0);
                c.merge_netsplit_block = Some(0);
            },
            |c| c.terminal_total_difficulty = None,
        ];
        for (index, change) in accepted.into_iter().enumerate() {
            let mut genesis = native_genesis();
            change(&mut genesis.config);
            assert_eq!(check_l2_rules(&genesis), Ok(()), "{index}");
            let of_execute = amsterdam_chain_config(genesis.config.chain_id);
            for time in [1_000, 1_001, u64::MAX] {
                assert_eq!(genesis.config.get_fork(time), Fork::Amsterdam);
                assert_eq!(
                    genesis.config.get_fork_blob_schedule(time),
                    of_execute.get_fork_blob_schedule(time)
                );
            }
        }
    }
}
