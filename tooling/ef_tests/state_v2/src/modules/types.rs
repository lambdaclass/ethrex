use crate::modules::{
    deserialize::{
        deserialize_access_lists, deserialize_authorization_lists,
        deserialize_ef_post_value_indexes, deserialize_post,
        deserialize_transaction_expected_exception,
    },
    error::RunnerError,
};
use std::str::FromStr;

use ethrex_common::{
    Address, Bytes, H160, H256, U256,
    constants::GAS_PER_BLOB,
    types::{
        AuthorizationTuple, BASE_FEE_MAX_CHANGE_DENOMINATOR, BlockHeader, ELASTICITY_MULTIPLIER,
        Fork, ForkBlobSchedule, GAS_LIMIT_MINIMUM, Genesis, GenesisAccount, TxKind,
        calc_excess_blob_gas, calculate_base_fee_per_gas,
    },
};
use ethrex_common::{
    serde_utils::{bytes, u64, u256},
    types::{BlobSchedule, ChainConfig},
};

use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
};

const DEFAULT_FORKS: [&str; 7] = [
    "Paris",
    "Shanghai",
    "Cancun",
    "Prague",
    "Osaka",
    "Amsterdam",
    "Hegota",
];

/// `Tests` structure is the result of parsing a whole `.json` file from the EF tests. This file includes at
/// least one general test enviroment and different test cases inside each enviroment.
#[derive(Debug)]
pub struct Tests(pub Vec<Test>);

/// Custom deserialize function for a `.json file`.
impl<'de> Deserialize<'de> for Tests {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // A single .json file can contain more than one Test.
        let mut ef_tests = Vec::new();
        // This will get a HashMap where the first String key is the name of the test in the file
        // and the String key in the inner HashMap represents the name of a particular field inside
        // the test.
        let test_file: HashMap<String, HashMap<String, serde_json::Value>> =
            HashMap::deserialize(deserializer)?;

        // Every test object that appears (identified with a String key, its name) will end up represented
        // by a `Test`.
        for test_name in test_file.keys() {
            let test_data = test_file
                .get(test_name)
                .ok_or(serde::de::Error::missing_field("test data value"))?;

            // Obtain the value of the `transaction` field in the JSON.
            let mut tx_field = test_data
                .get("transaction")
                .ok_or(serde::de::Error::missing_field("transaction"))?
                .clone();
            // An EIP-8141 frame transaction runs from its `post[].txbytes`, so its priority
            // fee is never read from here, and a case with an invalid one sets it past
            // 2**256, which would fail the whole file.
            if let Some(tx) = tx_field.as_object_mut()
                && tx.contains_key("frames")
            {
                tx.remove("maxPriorityFeePerGas");
            }
            // Parse the field value as a `RawTransaction`.
            let raw_tx: RawTransaction = serde_json::from_value(tx_field).map_err(|err| {
                serde::de::Error::custom(format!(
                    "Failed to deserialize `transaction` field in test {}. Serde error: {}",
                    test_name, err
                ))
            })?;
            // Obtain the value of the `post` field in the JSON.
            let post_field = test_data
                .get("post")
                .ok_or(serde::de::Error::missing_field("post"))?
                .clone();
            // Parse the field value as a `RawPost`.
            let post: RawPost = serde_json::from_value(post_field).map_err(|err| {
                serde::de::Error::custom(format!(
                    "Failed to deserialize `post` field in test {}. Serde error: {}",
                    test_name, err
                ))
            })?;

            let mut test_cases: Vec<TestCase> = Vec::new();
            // For every pair <fork, test_transaction> included in this test create a `TestCase`.
            // One fork can be used to execute more than one transaction, that will be given by the
            // different combinations of data, value and gas limit.
            for fork in post.forks.keys() {
                // We make sure we parse only the forks Ethrex supports (post Merge).
                if !DEFAULT_FORKS.contains(&(*fork).into()) {
                    continue;
                }
                let fork_test_cases = post.forks.get(fork).ok_or(serde::de::Error::custom(
                    "Failed to find fork in test post value",
                ))?;
                for case in fork_test_cases {
                    let test_case = Self::build_test_case(&raw_tx, fork, case)
                        .map_err(|e| serde::de::Error::custom(format!("{:?}", e)))?;
                    test_cases.push(test_case);
                }
            }
            // After we have obtained all the possible combinations of <fork, transaction> into test cases,
            // a `Test` is created, that includes the shared enviroment and all of the test cases that will be
            // executed under the same pre-conditions.
            let test = Self::build_test(test_name, test_data, test_cases)
                .map_err(|err| serde::de::Error::custom(err.to_string()))?;
            ef_tests.push(test);
        }
        Ok(Self(ef_tests))
    }
}

impl Tests {
    /// Returns a `Test` structure from the `.json` parsed data and the previously built
    /// test cases (<fork, transaction>).
    fn build_test(
        test_name: &str,
        test_data: &HashMap<String, Value>,
        test_cases: Vec<TestCase>,
    ) -> Result<Test, serde_json::Error> {
        // The `_info` field is optional — EF fixtures populate it but
        // goevmlab-generated fixtures may omit it.
        let test_info = match test_data.get("_info") {
            Some(info_field) => {
                Some(serde_json::from_value(info_field.clone()).map_err(|err| {
                    serde::de::Error::custom(format!(
                        "Failed to deserialize `info` field in test {}. Serde error: {}",
                        test_name, err
                    ))
                })?)
            }
            None => None,
        };
        // Obtain the value of the `env` field in the JSON.
        let env_field = test_data
            .get("env")
            .ok_or(serde::de::Error::missing_field("env"))?;
        // Parse the field value as `Env`.
        let test_env = serde_json::from_value(env_field.clone()).map_err(|err| {
            serde::de::Error::custom(format!(
                "Failed to deserialize `env` field in test {}. Serde error: {}",
                test_name, err
            ))
        })?;
        // Obtain the value of the `pre` field in the JSON.
        let pre_field = test_data
            .get("pre")
            .ok_or(serde::de::Error::missing_field("pre"))?;
        // Parse the field value as a `HashMap<Address, AccountState>`.
        let test_pre = serde_json::from_value(pre_field.clone()).map_err(|err| {
            serde::de::Error::custom(format!(
                "Failed to deserialize `pre` field in test {}. Serde error: {}",
                test_name, err
            ))
        })?;

        let test = Test {
            name: test_name.to_string(),
            path: PathBuf::default(), // Test file path gets updated afterwards, cannot be known from here.
            _info: test_info,
            env: test_env,
            pre: test_pre,
            test_cases,
        };
        Ok(test)
    }

    /// Builds a `TestCase` struct from previously parsed `.json` data.
    fn build_test_case(
        raw_tx: &RawTransaction,
        fork: &Fork,
        raw_post: &RawPostValue,
    ) -> Result<TestCase, RunnerError> {
        let (data_index, data) = indexed_entry(raw_post, "data", "data", &raw_tx.data)?;
        let (value_index, value) = indexed_entry(raw_post, "value", "value", &raw_tx.value)?;
        let (gas_index, gas) = indexed_entry(raw_post, "gas", "gasLimit", &raw_tx.gas_limit)?;
        // A transaction with access lists has one for each of its `data`.
        let access_list = match raw_tx.access_lists.as_deref() {
            None | Some([]) => Vec::new(),
            Some(lists) => indexed_entry(raw_post, "data", "accessLists", lists)?
                .1
                .clone(),
        };
        let test_case = TestCase {
            vector: (data_index, value_index, gas_index),
            data: data.clone(),
            value: *value,
            gas: *gas,
            tx_bytes: raw_post.txbytes.clone(),
            gas_price: raw_tx.gas_price,
            nonce: raw_tx.nonce,
            secret_key: raw_tx.secret_key,
            sender: match (raw_tx.sender, raw_tx.secret_key) {
                (Some(sender), _) => sender,
                (None, Some(key)) => {
                    let key = secp256k1::SecretKey::from_slice(key.as_bytes())
                        .map_err(|e| RunnerError::Custom(format!("invalid secretKey: {e}")))?;
                    ethrex_l2_rpc::signer::LocalSigner::new(key).address
                }
                (None, None) => {
                    return Err(RunnerError::Custom(
                        "transaction has neither `sender` nor `secretKey`".to_string(),
                    ));
                }
            },
            max_fee_per_blob_gas: raw_tx.max_fee_per_blob_gas,
            max_fee_per_gas: raw_tx.max_fee_per_gas,
            // geth: a fee-cap transaction without a tip cap pays up to its fee cap.
            max_priority_fee_per_gas: raw_tx.max_priority_fee_per_gas.or(raw_tx
                .max_fee_per_gas
                .filter(|_| raw_tx.gas_price.is_none())),
            to: raw_tx.to.clone(),
            fork: *fork,
            authorization_list: raw_tx.authorization_list.clone(),
            access_list,
            blob_versioned_hashes: raw_tx.blob_versioned_hashes.clone().unwrap_or_default(),
            post: Post {
                hash: raw_post.hash,
                logs: raw_post.logs,
                state: raw_post.state.clone(),
                expected_exceptions: raw_post.expect_exception.clone(),
            },
        };
        Ok(test_case)
    }
}

/// The entry of `entries`, the `transaction.<field>` list of a fixture, that the
/// `indexes.<index>` of a `post` case picks, and its position. An index that is missing or
/// past the end of the list is the fixture's error.
fn indexed_entry<'a, T>(
    raw_post: &RawPostValue,
    index: &str,
    field: &str,
    entries: &'a [T],
) -> Result<(usize, &'a T), RunnerError> {
    let position = *raw_post
        .indexes
        .get(index)
        .ok_or_else(|| RunnerError::FailedToGetIndexValue(index.to_string()))?;
    usize::try_from(position)
        .ok()
        .and_then(|position| Some((position, entries.get(position)?)))
        .ok_or_else(|| {
            RunnerError::Custom(format!(
                "indexes.{index} is {position}, but transaction.{field} has {} entries",
                entries.len()
            ))
        })
}

/// This structure represents the general enviroment for a set of specific test cases. It includes all the
/// information that is shared among the test cases.
#[derive(Debug, Clone)]
pub struct Test {
    pub name: String,  // The name of the test object inside the .json file.
    pub path: PathBuf, // The path of the .json file the Test can be found at.
    /// General information about the test (optional — present in EF fixtures,
    /// may be absent in goevmlab-generated ones).
    pub _info: Option<Info>,
    pub env: Env, // The block enviroment before the test transaction happens.
    pub pre: HashMap<Address, AccountState>, // The accounts state previous to the test transaction.
    pub test_cases: Vec<TestCase>, // A vector of specific cases to be tested under these conditions (transactions).
}

pub fn get_chain_config_from_fork(fork: &Fork) -> ChainConfig {
    let mut basic_chain_config = ChainConfig {
        chain_id: 1,
        homestead_block: Some(0),
        dao_fork_block: Some(0),
        dao_fork_support: true,
        eip150_block: Some(0),
        eip155_block: Some(0),
        eip158_block: Some(0),
        byzantium_block: Some(0),
        constantinople_block: Some(0),
        petersburg_block: Some(0),
        istanbul_block: Some(0),
        muir_glacier_block: Some(0),
        berlin_block: Some(0),
        london_block: Some(0),
        arrow_glacier_block: Some(0),
        gray_glacier_block: Some(0),
        merge_netsplit_block: Some(0),
        shanghai_time: None, // Time for forks will be set.
        cancun_time: None,
        prague_time: None,
        verkle_time: None,
        osaka_time: None,
        terminal_total_difficulty: Some(0),
        terminal_total_difficulty_passed: true,
        blob_schedule: BlobSchedule::default(),
        deposit_contract_address: H160::from_str("0x4242424242424242424242424242424242424242")
            .unwrap(), // Doesn't matter
        ..Default::default()
    };

    if *fork < Fork::Paris {
        panic!("We don't support pre Merge forks, what are you doing here?");
    }
    if *fork >= Fork::Shanghai {
        basic_chain_config.shanghai_time = Some(0);
    }
    if *fork >= Fork::Cancun {
        basic_chain_config.cancun_time = Some(0);
    }
    if *fork >= Fork::Prague {
        basic_chain_config.prague_time = Some(0);
    }
    if *fork >= Fork::Osaka {
        basic_chain_config.osaka_time = Some(0);
    }
    // The test forks after Osaka include the BPO forks before them, as in
    // EEST's fork definitions and geth's state-test configs: Amsterdam runs
    // with BPO2's blob schedule, which it inherits under EIP-7892.
    if *fork >= Fork::BPO1 {
        basic_chain_config.bpo1_time = Some(0);
    }
    if *fork >= Fork::BPO2 {
        basic_chain_config.bpo2_time = Some(0);
    }
    if *fork >= Fork::Amsterdam {
        basic_chain_config.amsterdam_time = Some(0);
    }
    if *fork >= Fork::Hegota {
        basic_chain_config.hegota_time = Some(0);
    }

    basic_chain_config
}

/// A fixture's `field` as the 64-bit integer a block header holds it as. A wider value is the
/// fixture's error: no block has it.
pub fn header_u64(field: &str, value: U256) -> Result<u64, RunnerError> {
    u64::try_from(value)
        .map_err(|_| RunnerError::Custom(format!("{field} {value:#x} does not fit in 64 bits")))
}

/// The base fee of a parent that used no gas and whose child's is `child`, in which
/// `calculate_base_fee_per_gas` lowers it by an eighth, rounded down: `parent - parent / 8`
/// is `child` for `parent = child * 8 / 7`, whatever the remainders.
///
/// A `child` that is a multiple of 7 has a second parent, one below that. It is the only one
/// of the highest base fee a child can have, `2**64 - 2**61`, whose other parent would be
/// `2**64`: so a parent past what a header holds gives way to the highest it does, and the
/// node's own function says whether that one leads to `child`.
fn parent_base_fee(child: u64) -> Result<u64, RunnerError> {
    let parent =
        u64::try_from(u128::from(child) * BASE_FEE_MAX_CHANGE_DENOMINATOR / 7).unwrap_or(u64::MAX);
    // Any gas limit does, as the parent used no gas.
    let leads_to = calculate_base_fee_per_gas(
        GAS_LIMIT_MINIMUM,
        GAS_LIMIT_MINIMUM,
        0,
        parent,
        ELASTICITY_MULTIPLIER,
    );
    if leads_to != Some(child) {
        return Err(RunnerError::Custom(format!(
            "no parent has the base fee that leads to currentBaseFee {child}"
        )));
    }
    Ok(parent)
}

/// The excess blob gas and blob gas used of a parent of base fee `base_fee` whose child's
/// excess blob gas `calc_excess_blob_gas` finds to be `excess`, `None` when no parent of that
/// base fee has such a child.
///
/// EIP-7918 updates the excess in two ways, by which of the parent's fees prices a blob higher,
/// so the parent's excess depends on its base fee: from Osaka on, one the target above
/// `excess` leads to it only while its blob base fee is at least the reserve price. Each blob
/// count a parent can carry gives one candidate under each update, and the node's own function
/// says which of them holds.
fn parent_blob_gas(
    excess: u64,
    base_fee: u64,
    schedule: ForkBlobSchedule,
    fork: Fork,
) -> Option<(u64, u64)> {
    let gas_per_blob = u64::from(GAS_PER_BLOB);
    let (target, max) = (u64::from(schedule.target), u64::from(schedule.max));
    (0..=max).find_map(|blobs| {
        let blob_gas_used = blobs.checked_mul(gas_per_blob)?;
        let over_target = target
            .checked_mul(gas_per_blob)
            .and_then(|target_gas| excess.checked_add(target_gas))
            .and_then(|sum| sum.checked_sub(blob_gas_used));
        let under_reserve_price = blob_gas_used
            .checked_mul(max.saturating_sub(target))
            .and_then(|scaled| scaled.checked_div(max))
            .and_then(|added| excess.checked_sub(added));
        [over_target, under_reserve_price]
            .into_iter()
            .flatten()
            .filter(|parent_excess| parent_excess.checked_add(blob_gas_used).is_some())
            .find(|parent_excess| {
                let parent = BlockHeader {
                    base_fee_per_gas: Some(base_fee),
                    excess_blob_gas: Some(*parent_excess),
                    blob_gas_used: Some(blob_gas_used),
                    ..Default::default()
                };
                calc_excess_blob_gas(&parent, schedule, fork) == excess
            })
            .map(|parent_excess| (parent_excess, blob_gas_used))
    })
}

/// The genesis holding the test's pre-state, whose block is a parent the test's block can
/// follow: its base fee and blob gas are those that lead to the block's by the rules header
/// validation applies.
///
/// A state test can name an excess blob gas no parent leads to at its base fee. It runs all
/// the same, as only a block has a parent: imported as one, its header is refused.
pub fn genesis_from_test_and_fork(test: &Test, fork: &Fork) -> Result<Genesis, RunnerError> {
    let chain_config = get_chain_config_from_fork(fork);
    let base_fee = test
        .env
        .current_base_fee
        .ok_or_else(|| RunnerError::Custom("currentBaseFee is missing".to_string()))?;
    let base_fee_per_gas = parent_base_fee(header_u64("currentBaseFee", base_fee)?)?;

    let excess_blob_gas = test
        .env
        .current_excess_blob_gas
        .map(|excess| header_u64("currentExcessBlobGas", excess))
        .transpose()?;
    // The schedule the fork runs with: its own, or the one it inherits.
    let (excess_blob_gas, blob_gas_used) =
        match (excess_blob_gas, chain_config.get_fork_blob_schedule(0)) {
            (Some(excess), Some(schedule)) => {
                let (parent_excess, blob_gas_used) =
                    parent_blob_gas(excess, base_fee_per_gas, schedule, *fork)
                        .unwrap_or((excess, 0));
                (Some(parent_excess), Some(blob_gas_used))
            }
            (excess, _) => (excess, None),
        };

    Ok(Genesis {
        alloc: {
            let mut alloc = BTreeMap::new();
            for (account, account_state) in &test.pre {
                alloc.insert(*account, GenesisAccount::from(account_state));
            }
            alloc
        },
        coinbase: test.env.current_coinbase,
        difficulty: U256::zero(),
        timestamp: 0,
        config: chain_config,
        gas_limit: test.env.current_gas_limit,
        base_fee_per_gas: Some(base_fee_per_gas),
        excess_blob_gas,
        blob_gas_used,
        ..Default::default()
    })
}

/// General information about the test. Matches the `_info` field in the `.json` file.
#[derive(Debug, Deserialize, Clone)]
pub struct Info {
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(rename = "filling-rpc-server", default)]
    pub filling_rpc_server: Option<String>,
    #[serde(rename = "filling-tool-version", default)]
    pub filling_tool_version: Option<String>,
    #[serde(rename = "generatedTestHash", default)]
    pub generated_test_hash: Option<H256>,
    #[serde(default)]
    pub labels: Option<HashMap<u64, String>>,
    #[serde(default)]
    pub lllcversion: Option<String>,
    #[serde(default)]
    pub solidity: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(rename = "sourceHash", default)]
    pub source_hash: Option<H256>,
    // These fields are implemented in the new version of the test vectors (Prague).
    #[serde(rename = "hash", default)]
    pub hash: Option<H256>,
    #[serde(rename = "filling-transition-tool", default)]
    pub filling_transition_tool: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(rename = "fixture_format", default)]
    pub fixture_format: Option<String>,
    #[serde(rename = "reference-spec", default)]
    pub reference_spec: Option<String>,
    #[serde(rename = "reference-spec-version", default)]
    pub reference_spec_version: Option<String>,
}

fn default_current_base_fee() -> Option<U256> {
    Some(U256::from(0x0a))
}

/// An explicit `null` gets the default too, as in geth.
fn deser_current_base_fee<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<U256>, D::Error> {
    Ok(u256::deser_hex_str_opt(d)?.or_else(default_current_base_fee))
}

/// Block enviroment previous to the execution of the transaction. Matches the `env` field in the
/// `.json` file.
#[derive(Debug, Deserialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
pub struct Env {
    /// geth's state-test runner uses 0x0a when a London-or-later fixture omits it, and every
    /// fork ethrex executes is past London; so does this runner.
    #[serde(
        default = "default_current_base_fee",
        deserialize_with = "deser_current_base_fee"
    )]
    pub current_base_fee: Option<U256>,
    pub current_coinbase: Address,
    #[serde(deserialize_with = "u256::deser_hex_str")]
    pub current_difficulty: U256,
    #[serde(default, deserialize_with = "u256::deser_hex_str_opt")]
    pub current_excess_blob_gas: Option<U256>,
    #[serde(with = "u64::hex_str")]
    pub current_gas_limit: u64,
    #[serde(deserialize_with = "u256::deser_hex_str")]
    pub current_number: U256,
    pub current_random: Option<H256>,
    #[serde(deserialize_with = "u256::deser_hex_str")]
    pub current_timestamp: U256,
    #[serde(default, deserialize_with = "u256::deser_hex_str_opt")]
    pub slot_number: Option<U256>,
}

/// This structure represents a specific test case under general test conditions (`Test` struct). It is mainly
/// composed of a particular transaction combined with a particular fork. It includes the expected post state
/// after the transaction is executed.
#[derive(Deserialize, Debug, Clone)]
pub struct TestCase {
    pub vector: (usize, usize, usize),
    pub data: Bytes,
    pub gas: u64,
    pub value: U256,
    pub tx_bytes: Bytes,
    pub gas_price: Option<U256>,
    pub max_fee_per_gas: Option<U256>,
    pub max_priority_fee_per_gas: Option<U256>,
    pub max_fee_per_blob_gas: Option<U256>,
    pub nonce: u64,
    pub secret_key: Option<H256>,
    pub sender: Address,
    pub to: TxKind,
    pub fork: Fork,
    pub post: Post,
    pub blob_versioned_hashes: Vec<H256>,
    pub access_list: Vec<AccessListItem>,
    pub authorization_list: Option<Vec<AuthorizationListTuple>>,
}

/// Indicates the expected post state that should be obtained after executing a test case.
#[derive(Debug, Deserialize, Clone)]
pub struct Post {
    pub hash: H256,                                    // Expected post root hash.
    pub logs: H256,                                    // Expected output logs.
    pub state: Option<HashMap<Address, AccountState>>, // For new tests, the state field indicates the expected state of the involved accounts after executing the transaction.
    pub expected_exceptions: Option<Vec<TransactionExpectedException>>, // Expected exceptions. The output exception should match one of these.
}

/// The state an involved account is expected to have after executing the test case transaction.
#[derive(Debug, Deserialize, Clone)]
pub struct AccountState {
    #[serde(deserialize_with = "u256::deser_hex_str")]
    pub balance: U256,
    #[serde(with = "bytes")]
    pub code: Bytes,
    #[serde(with = "u64::hex_str")]
    pub nonce: u64,
    #[serde(with = "u256::hashmap")]
    pub storage: HashMap<U256, U256>,
}

impl From<&AccountState> for GenesisAccount {
    fn from(value: &AccountState) -> Self {
        Self {
            code: value.code.clone(),
            storage: value.storage.iter().map(|(&k, &v)| (k, v)).collect(),
            balance: value.balance,
            nonce: value.nonce,
        }
    }
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
pub enum TransactionExpectedException {
    InitcodeSizeExceeded,
    NonceIsMax,
    Type3TxBlobCountExceeded,
    Type3TxMaxBlobGasAllowanceExceeded,
    Type3TxZeroBlobs,
    Type3TxContractCreation,
    Type3TxInvalidBlobVersionedHash,
    Type4TxContractCreation,
    IntrinsicGasTooLow,
    IntrinsicGasBelowFloorGasCost,
    InsufficientAccountFunds,
    SenderNotEoa,
    PriorityGreaterThanMaxFeePerGas,
    GasAllowanceExceeded,
    InsufficientMaxFeePerGas,
    RlpInvalidValue,
    GasLimitPriceProductOverflow,
    Type3TxPreFork,
    InsufficientMaxFeePerBlobGas,
    InvalidSignatureVrs,
    InvalidChainId,
    TxMaxGasLimitExceeded,
    NonceMismatchTooLow,
    NonceMismatchTooHigh,
    Type4TxPreFork,
    Type4EmptyAuthorizationList,
    Type6InvalidFrameExecution,
    Type6InvalidFrameFormat,
    Type6FieldWidthExceeded,
    GasPriceOverflow,
    PriorityOverflow,
    /// An exception this runner has no error for, by its name in the fixture. No refusal is
    /// known to be it, so none passes a test that expects it.
    Unsupported(String),
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AccessListItem {
    pub address: Address,
    pub storage_keys: Vec<H256>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizationListTuple {
    #[serde(deserialize_with = "u256::deser_hex_str")]
    pub chain_id: U256,
    pub address: Address,
    #[serde(with = "u64::hex_str")]
    pub nonce: u64,
    #[serde(deserialize_with = "u256::deser_hex_str")]
    pub v: U256,
    #[serde(deserialize_with = "u256::deser_hex_str")]
    pub r: U256,
    #[serde(deserialize_with = "u256::deser_hex_str")]
    pub s: U256,
    pub signer: Option<Address>,
}
impl AuthorizationListTuple {
    pub fn into_authorization_tuple(self) -> AuthorizationTuple {
        AuthorizationTuple {
            chain_id: self.chain_id,
            address: self.address,
            nonce: self.nonce,
            y_parity: self.v,
            r_signature: self.r,
            s_signature: self.s,
        }
    }
}

// ---- Raw structures ----
// Exactly as they are defined in the .json test files, mainly used for parsing purposes or
// as intermediate structures.

#[derive(Debug, Deserialize)]
pub struct RawPost {
    #[serde(flatten)]
    #[serde(deserialize_with = "deserialize_post")]
    pub forks: HashMap<Fork, Vec<RawPostValue>>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RawPostValue {
    #[serde(
        rename = "expectException",
        default,
        deserialize_with = "deserialize_transaction_expected_exception"
    )]
    pub expect_exception: Option<Vec<TransactionExpectedException>>,
    pub hash: H256,
    #[serde(deserialize_with = "deserialize_ef_post_value_indexes")]
    pub indexes: HashMap<String, U256>,
    pub logs: H256,
    // we add the default because some tests don't have this field
    #[serde(default, with = "bytes")]
    pub txbytes: Bytes,
    pub state: Option<HashMap<Address, AccountState>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawTransaction {
    #[serde(with = "bytes::vec")]
    pub data: Vec<Bytes>,
    #[serde(deserialize_with = "u64::hex_str::deser_vec")]
    pub gas_limit: Vec<u64>,
    #[serde(default, deserialize_with = "u256::deser_hex_str_opt")]
    pub gas_price: Option<U256>,
    #[serde(with = "u64::hex_str")]
    pub nonce: u64,
    // Absent in transaction-validation tests with a deliberately invalid signature
    // (no private key can produce a bad signature); the signed tx lives in `post[].txbytes`.
    #[serde(default)]
    pub secret_key: Option<H256>,
    /// geth derives it from `secretKey` when absent.
    #[serde(default)]
    pub sender: Option<Address>,
    pub to: TxKind,
    #[serde(with = "u256::vec")]
    pub value: Vec<U256>,
    #[serde(default, deserialize_with = "u256::deser_hex_str_opt")]
    pub max_fee_per_gas: Option<U256>,
    #[serde(default, deserialize_with = "u256::deser_hex_str_opt")]
    pub max_priority_fee_per_gas: Option<U256>,
    #[serde(default, deserialize_with = "u256::deser_hex_str_opt")]
    pub max_fee_per_blob_gas: Option<U256>,
    pub blob_versioned_hashes: Option<Vec<H256>>,
    #[serde(default, deserialize_with = "deserialize_access_lists")]
    pub access_lists: Option<Vec<Vec<AccessListItem>>>,
    #[serde(default, deserialize_with = "deserialize_authorization_lists")]
    pub authorization_list: Option<Vec<AuthorizationListTuple>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each test fork runs with the blob schedule EEST and geth give it:
    /// Prague's for Prague and Osaka, BPO2's for Amsterdam and Hegota (EIP-7892: a
    /// named fork inherits the latest BPO entry). Prague's schedule under Amsterdam
    /// made BLOBBASEFEE 2 instead of 1 at an excess blob gas of 5,000,000.
    #[test]
    fn test_forks_use_their_blob_schedule() {
        let schedule = BlobSchedule::default();
        let at = |fork| get_chain_config_from_fork(&fork).get_fork_blob_schedule(1000);
        assert_eq!(at(Fork::Prague), Some(schedule.prague));
        assert_eq!(at(Fork::Osaka), Some(schedule.osaka));
        assert_eq!(at(Fork::Amsterdam), Some(schedule.bpo2));
        assert_eq!(at(Fork::Hegota), Some(schedule.bpo2));
    }

    /// The highest base fee a block can have after a parent that used no gas, whose own is
    /// then the highest a header holds.
    const HIGHEST_BASE_FEE: u64 = 16_140_901_064_495_857_664;

    /// The parent of the highest base fee a child can have is the highest a header holds, and
    /// one above it has no parent. Every other base fee keeps the parent `child * 8 / 7`.
    #[test]
    fn the_highest_base_fee_has_a_parent() {
        assert_eq!(HIGHEST_BASE_FEE, u64::MAX - u64::MAX / 8);
        assert_eq!(parent_base_fee(HIGHEST_BASE_FEE).unwrap(), u64::MAX);
        assert_eq!(parent_base_fee(HIGHEST_BASE_FEE - 1).unwrap(), u64::MAX - 1);
        for unreachable in [HIGHEST_BASE_FEE + 1, u64::MAX] {
            let error = parent_base_fee(unreachable).expect_err("no parent");
            assert!(
                matches!(&error, RunnerError::Custom(reason) if reason.contains("currentBaseFee")),
                "{error:?}"
            );
        }
        for (child, parent) in [(0, 0), (1, 1), (7, 8), (14, 16), (70, 80)] {
            assert_eq!(parent_base_fee(child).unwrap(), parent);
        }
    }

    /// The genesis of a test is a parent whose child, by the rules header validation applies,
    /// has the test's base fee and excess blob gas, at every fork and under both of EIP-7918's
    /// updates.
    #[test]
    fn the_genesis_leads_to_the_base_fee_and_excess_blob_gas_of_its_test() {
        let gas_per_blob = u64::from(GAS_PER_BLOB);
        let json = fixture_json(false);
        let mut test = serde_json::from_str::<Tests>(&json).unwrap().0.remove(0);
        test.env.current_gas_limit = 30_000_000;
        let header = |test: &Test, fork: Fork| {
            genesis_from_test_and_fork(test, &fork)
                .unwrap()
                .get_block()
                .header
        };
        let child_excess = |parent: &BlockHeader, fork: Fork| {
            let schedule = get_chain_config_from_fork(&fork)
                .get_fork_blob_schedule(1)
                .expect("a blob schedule");
            calc_excess_blob_gas(parent, schedule, fork)
        };
        for fork in [
            Fork::Cancun,
            Fork::Prague,
            Fork::Osaka,
            Fork::Amsterdam,
            Fork::Hegota,
        ] {
            for base_fee in [
                0,
                1,
                6,
                7,
                8,
                13,
                14,
                16,
                70,
                1_000_000_007,
                u64::MAX / 8 * 7,
                HIGHEST_BASE_FEE,
            ] {
                for excess in [
                    0,
                    5 * gas_per_blob,
                    14 * gas_per_blob + 1,
                    200 * gas_per_blob,
                ] {
                    test.env.current_base_fee = Some(base_fee.into());
                    test.env.current_excess_blob_gas = Some(excess.into());
                    let parent = header(&test, fork);
                    let what = format!("{fork:?}, base fee {base_fee}, excess {excess}");
                    assert_eq!(
                        calculate_base_fee_per_gas(
                            parent.gas_limit,
                            parent.gas_limit,
                            parent.gas_used,
                            parent.base_fee_per_gas.unwrap(),
                            ELASTICITY_MULTIPLIER,
                        ),
                        Some(base_fee),
                        "{what}"
                    );
                    assert_eq!(child_excess(&parent, fork), excess, "{what}");
                }
            }
        }

        // The case of a reserve price above the blob base fee: the parent has no excess, where
        // the target's would lead to 14 blobs' worth of it.
        test.env.current_base_fee = Some(70.into());
        test.env.current_excess_blob_gas = Some(U256::zero());
        let parent = header(&test, Fork::Hegota);
        assert_eq!(parent.base_fee_per_gas, Some(80));
        assert_eq!(parent.excess_blob_gas, Some(0));
        let over_target = BlockHeader {
            excess_blob_gas: Some(14 * gas_per_blob),
            ..parent
        };
        assert_eq!(child_excess(&over_target, Fork::Hegota), 14 * gas_per_blob);

        // No parent leads to one blob of excess at this base fee. A state test has a genesis
        // all the same, and only its import as a block finds the header invalid.
        test.env.current_excess_blob_gas = Some(gas_per_blob.into());
        let parent = header(&test, Fork::Hegota);
        assert_ne!(child_excess(&parent, Fork::Hegota), gas_per_blob);

        // The largest numbers a header holds overflow nothing.
        test.env.current_excess_blob_gas = Some(u64::MAX.into());
        header(&test, Fork::Hegota);
        test.env.current_base_fee = Some(u64::MAX.into());
        assert!(genesis_from_test_and_fork(&test, &Fork::Hegota).is_err());
    }

    /// Minimal fixture body — Tests::deserialize parses every test object as a
    /// (test_name -> raw fields) map, so the inner fields just need to be
    /// shape-correct enough for the per-field parsers downstream.
    fn fixture_json(with_info: bool) -> String {
        let info = if with_info {
            r#""_info": { "comment": "goevmlab-generated" },"#
        } else {
            ""
        };
        format!(
            r#"{{
                "blockhash_divergence": {{
                    {info}
                    "env": {{
                        "currentCoinbase": "0xb94f5374fce5edbc8e2a8697c15331677e6ebf0b",
                        "currentDifficulty": "0x200000",
                        "currentRandom": "0x0000000000000000000000000000000000000000000000000000000000200000",
                        "currentGasLimit": "0x26e1f476fe1e22",
                        "currentNumber": "0x1",
                        "currentTimestamp": "0x3e8",
                        "previousHash": "0x044852b2a670ade5407e78fb2863c51de9fcb96542a07186fe3aeda6bb8a116d",
                        "currentBaseFee": "0x10"
                    }},
                    "pre": {{}},
                    "transaction": {{
                        "gasPrice": "0x10",
                        "nonce": "0x0",
                        "to": "0x00000000000000000000000000000000000000f1",
                        "data": ["0x"],
                        "gasLimit": ["0x5f5e100"],
                        "value": ["0x0"],
                        "secretKey": "0x45a915e4d060149eb4365960e6a7a45f334393093061116b197e3240065ff2d8",
                        "sender": "0xa94f5374fce5edbc8e2a8697c15331677e6ebf0b"
                    }},
                    "post": {{
                        "Prague": [
                            {{
                                "hash": "0x0000000000000000000000000000000000000000000000000000000000000000",
                                "logs": "0x0000000000000000000000000000000000000000000000000000000000000000",
                                "indexes": {{ "data": 0, "gas": 0, "value": 0 }}
                            }}
                        ]
                    }}
                }}
            }}"#
        )
    }

    /// A `post` case that picks an entry its transaction does not have, or names none, makes
    /// the fixture an error that says which, never a panic.
    #[test]
    fn indexes_past_their_lists_are_errors_of_the_fixture() {
        let parse = |edit: &dyn Fn(&mut Value)| {
            let mut json: Value = serde_json::from_str(&fixture_json(false)).unwrap();
            edit(&mut json["blockhash_divergence"]);
            serde_json::from_value::<Tests>(json)
        };
        let set = |index: &'static str, position: Value| {
            move |test: &mut Value| test["post"]["Prague"][0]["indexes"][index] = position.clone()
        };
        for (index, field) in [("data", "data"), ("value", "value"), ("gas", "gasLimit")] {
            assert!(parse(&set(index, 0.into())).is_ok());
            for position in [1, u64::MAX] {
                let error = parse(&set(index, position.into())).expect_err("out of range");
                let reason =
                    format!("indexes.{index} is {position}, but transaction.{field} has 1 entries");
                assert!(error.to_string().contains(&reason), "{error}");
            }
            let missing = |test: &mut Value| {
                let indexes = &mut test["post"]["Prague"][0]["indexes"];
                indexes.as_object_mut().unwrap().remove(index);
            };
            let error = parse(&missing).expect_err("no index");
            let reason = format!("FailedToGetIndexValue(\"{index}\")");
            assert!(error.to_string().contains(&reason), "{error}");
        }

        // Fewer access lists than `data`: the second one has none. No access list at all is a
        // transaction without any.
        let with_access_lists = |lists: Value, position: u64| {
            move |test: &mut Value| {
                test["transaction"]["data"] = serde_json::json!(["0x", "0x01"]);
                test["transaction"]["accessLists"] = lists.clone();
                test["post"]["Prague"][0]["indexes"]["data"] = position.into();
            }
        };
        let list = serde_json::json!([[{"address": Address::zero(), "storageKeys": []}]]);
        let test = parse(&with_access_lists(list.clone(), 0)).unwrap();
        assert_eq!(test.0[0].test_cases[0].access_list.len(), 1);
        let error = parse(&with_access_lists(list, 1)).expect_err("out of range");
        assert!(
            error
                .to_string()
                .contains("indexes.data is 1, but transaction.accessLists has 1 entries"),
            "{error}"
        );
        let test = parse(&with_access_lists(serde_json::json!([]), 1)).unwrap();
        assert!(test.0[0].test_cases[0].access_list.is_empty());
    }

    #[test]
    fn fixture_without_info_parses() {
        let json = fixture_json(false);
        let tests: Tests = serde_json::from_str(&json).expect("must parse without _info");
        assert_eq!(tests.0.len(), 1);
        assert!(
            tests.0[0]._info.is_none(),
            "_info should be None when absent"
        );
    }

    #[test]
    fn fixture_with_info_still_parses() {
        let json = fixture_json(true);
        let tests: Tests = serde_json::from_str(&json).expect("must parse with _info");
        assert_eq!(tests.0.len(), 1);
        let info = tests.0[0]
            ._info
            .as_ref()
            .expect("_info should be Some when present");
        assert_eq!(info.comment.as_deref(), Some("goevmlab-generated"));
    }
}
