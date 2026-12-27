//! One fuzz case: a pre-state, a block environment and one transaction, the triple every oracle
//! runs (`run(pre, env, tx)`). The transaction is kept as fields and keys, and signed on
//! demand, so the minimizer can shrink a field and the signature follows.

use std::collections::BTreeMap;

use crypto::{Crypto, HostCrypto};
use primitives::{Address, B256, U256};

use crate::json::Json;

/// The chain every case runs on; a transaction may name another one.
pub const CHAIN_ID: u64 = 1;

/// secp256k1's group order.
pub const SECP256K1N: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
    0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Env {
    pub coinbase: Address,
    pub gas_limit: u64,
    pub number: u64,
    pub timestamp: u64,
    pub prev_randao: B256,
    pub base_fee: u64,
    pub excess_blob_gas: u64,
    pub slot_number: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Account {
    pub nonce: u64,
    pub balance: U256,
    pub code: Vec<u8>,
    /// Nonzero values only.
    pub storage: BTreeMap<B256, U256>,
}

impl Account {
    /// EIP-161's empty account: no nonce, balance or code, whatever its storage.
    pub fn is_empty(&self) -> bool {
        self.nonce == 0 && self.balance.is_zero() && self.code.is_empty()
    }
}

pub type World = BTreeMap<Address, Account>;

/// How a signature is made: valid, or broken in one way a client must reject.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signature {
    Valid,
    /// `s` replaced by `n - s` (and the parity flipped): the same key recovers, but EIP-2
    /// forbids it.
    HighS,
    ZeroR,
    /// `r = n`.
    ROverflow,
    /// A parity of 2, or a legacy `v` of 29.
    BadParity,
}

impl Signature {
    const ALL: [(Self, &'static str); 5] = [
        (Self::Valid, "valid"),
        (Self::HighS, "high-s"),
        (Self::ZeroR, "zero-r"),
        (Self::ROverflow, "r-overflow"),
        (Self::BadParity, "bad-parity"),
    ];

    pub fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(shape, _)| *shape == self)
            .map_or("valid", |(_, name)| name)
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, known)| *known == name)
            .map(|(shape, _)| *shape)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Authorization {
    pub chain_id: U256,
    pub address: Address,
    pub nonce: u64,
    pub key: [u8; 32],
    pub signature: Signature,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tx {
    /// 0 legacy, 1 access list, 2 fee market, 3 blob, 4 set code.
    pub tx_type: u8,
    /// A legacy transaction without one is signed before EIP-155.
    pub chain_id: Option<u64>,
    pub nonce: u64,
    pub gas_limit: u64,
    /// The gas price, or the fee cap from type 2 on.
    pub gas_price: u128,
    pub priority_fee: u128,
    /// `None` for a contract creation.
    pub to: Option<Address>,
    pub value: U256,
    pub data: Vec<u8>,
    pub access_list: Vec<(Address, Vec<B256>)>,
    pub max_fee_per_blob_gas: u128,
    pub blob_hashes: Vec<B256>,
    pub authorizations: Vec<Authorization>,
    pub key: [u8; 32],
    pub signature: Signature,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Case {
    /// The rules every executor runs the case under.
    pub fork: CaseFork,
    pub env: Env,
    pub pre: World,
    pub tx: Tx,
}

/// The rules a case runs under: Amsterdam's, or BPO2's (`src/ethereum/forks/bpo2/`), which the
/// oracles run as
/// their own BPO2 or, where they have none, as Osaka with BPO2's blob schedule.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum CaseFork {
    #[default]
    Amsterdam,
    Bpo2,
}

impl CaseFork {
    /// The fork's name in a t8n's `--state.fork`.
    pub fn t8n_name(self) -> &'static str {
        match self {
            Self::Amsterdam => "Amsterdam",
            Self::Bpo2 => "BPO2",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Amsterdam => "amsterdam",
            Self::Bpo2 => "bpo2",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "amsterdam" => Some(Self::Amsterdam),
            "bpo2" => Some(Self::Bpo2),
            _ => None,
        }
    }

    /// `calculate_intrinsic_cost` of the case's fork: its execution part and the larger of it
    /// and the calldata floor.
    pub fn intrinsic(self, tx: &evm::transaction::Transaction<'_>, sender: &Address) -> (u64, u64) {
        let cost = match self {
            Self::Amsterdam => evm::gas::intrinsic_cost::<evm::fork::Amsterdam>(tx, sender),
            Self::Bpo2 => evm::gas::intrinsic_cost::<evm::fork::Bpo2>(tx, sender),
        };
        (cost.execution, cost.execution.max(cost.calldata_floor))
    }
}

/// A signature as encoded: the parity or legacy `v`, `r` and `s`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signed {
    pub v: u64,
    pub r: [u8; 32],
    pub s: [u8; 32],
}

/// The address of a secret key.
pub fn address_of(key: &[u8; 32]) -> Address {
    let Ok(signing) = k256::ecdsa::SigningKey::from_slice(key) else {
        return Address::ZERO;
    };
    let point = signing.verifying_key().to_sec1_point(false);
    let hash = HostCrypto.keccak256(point.as_bytes().get(1..).unwrap_or_default());
    let mut address = [0u8; 20];
    address.copy_from_slice(&hash.0[12..]);
    Address(address)
}

fn sub_from_order(value: &[u8; 32]) -> [u8; 32] {
    U256::from_be_bytes(&SECP256K1N)
        .wrapping_sub(U256::from_be_bytes(value))
        .to_be_bytes()
}

/// Signs `hash` with `key` (low `s`), then breaks the signature as `shape` says. The parity
/// is 0 or 1, or 2 for [`Signature::BadParity`].
fn sign(key: &[u8; 32], hash: &B256, shape: Signature) -> (u8, [u8; 32], [u8; 32]) {
    let Ok(signing) = k256::ecdsa::SigningKey::from_slice(key) else {
        return (0, [0; 32], [0; 32]);
    };
    let (signature, recovery) = signing.sign_prehash_recoverable(&hash.0);
    let bytes = signature.to_bytes();
    let mut r = [0u8; 32];
    let mut s = [0u8; 32];
    r.copy_from_slice(&bytes[..32]);
    s.copy_from_slice(&bytes[32..]);
    let mut parity = u8::from(recovery.is_y_odd());
    let half = U256::from_be_bytes(&SECP256K1N).shift_right(U256::ONE);
    if U256::from_be_bytes(&s) > half {
        s = sub_from_order(&s);
        parity ^= 1;
    }
    match shape {
        Signature::Valid => {}
        Signature::HighS => {
            s = sub_from_order(&s);
            parity ^= 1;
        }
        Signature::ZeroR => r = [0; 32],
        Signature::ROverflow => r = SECP256K1N,
        Signature::BadParity => parity = 2,
    }
    (parity, r, s)
}

/// Minimal RLP: byte strings, big-endian integers without leading zeros, lists of encodings.
pub mod rlp {
    pub fn bytes(out: &mut Vec<u8>, bytes: &[u8]) {
        match bytes {
            [byte] if *byte < 0x80 => out.push(*byte),
            _ => {
                header(out, 0x80, bytes.len());
                out.extend_from_slice(bytes);
            }
        }
    }

    pub fn uint(out: &mut Vec<u8>, big_endian: &[u8]) {
        let start = big_endian
            .iter()
            .position(|byte| *byte != 0)
            .unwrap_or(big_endian.len());
        bytes(out, &big_endian[start..]);
    }

    pub fn u64(out: &mut Vec<u8>, value: u64) {
        uint(out, &value.to_be_bytes());
    }

    pub fn list(out: &mut Vec<u8>, payload: &[u8]) {
        header(out, 0xc0, payload.len());
        out.extend_from_slice(payload);
    }

    fn header(out: &mut Vec<u8>, base: u8, len: usize) {
        if len <= 55 {
            out.push(base + len as u8);
        } else {
            let len_bytes = len.to_be_bytes();
            let start = len_bytes.iter().position(|byte| *byte != 0).unwrap_or(7);
            out.push(base + 55 + (8 - start) as u8);
            out.extend_from_slice(&len_bytes[start..]);
        }
    }
}

impl Authorization {
    /// `keccak256(0x05 || rlp([chain_id, address, nonce]))`.
    pub fn signing_hash(&self) -> B256 {
        let mut payload = Vec::new();
        rlp::uint(&mut payload, &self.chain_id.to_be_bytes());
        rlp::bytes(&mut payload, &self.address.0);
        rlp::u64(&mut payload, self.nonce);
        let mut message = vec![0x05];
        rlp::list(&mut message, &payload);
        HostCrypto.keccak256(&message)
    }

    pub fn signed(&self) -> Signed {
        let (parity, r, s) = sign(&self.key, &self.signing_hash(), self.signature);
        Signed {
            v: u64::from(parity),
            r,
            s,
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let signed = self.signed();
        let mut payload = Vec::new();
        rlp::uint(&mut payload, &self.chain_id.to_be_bytes());
        rlp::bytes(&mut payload, &self.address.0);
        rlp::u64(&mut payload, self.nonce);
        rlp::u64(&mut payload, signed.v);
        rlp::uint(&mut payload, &signed.r);
        rlp::uint(&mut payload, &signed.s);
        rlp::list(out, &payload);
    }
}

impl Tx {
    pub fn sender(&self) -> Address {
        address_of(&self.key)
    }

    /// `fork.py:check_transaction`'s effective gas price at `base_fee`: the gas price, or from
    /// type 2 on the base fee plus the tip the fee cap leaves room for. `None` when the price is
    /// below the base fee, which rejects the transaction.
    pub fn effective_gas_price(&self, base_fee: u64) -> Option<u128> {
        let base_fee = u128::from(base_fee);
        let headroom = self.gas_price.checked_sub(base_fee)?;
        if self.tx_type < 2 {
            return Some(self.gas_price);
        }
        Some(self.priority_fee.min(headroom) + base_fee)
    }

    pub fn is_legacy(&self) -> bool {
        self.tx_type == 0
    }

    /// The fields before the signature, each type's order (`transactions.py`).
    fn unsigned_fields(&self) -> Vec<u8> {
        let mut fields = Vec::new();
        let chain_id = self.chain_id.unwrap_or(CHAIN_ID);
        if !self.is_legacy() {
            rlp::u64(&mut fields, chain_id);
        }
        rlp::u64(&mut fields, self.nonce);
        if self.tx_type >= 2 {
            rlp::uint(&mut fields, &self.priority_fee.to_be_bytes());
        }
        rlp::uint(&mut fields, &self.gas_price.to_be_bytes());
        rlp::u64(&mut fields, self.gas_limit);
        rlp::bytes(&mut fields, self.to.as_ref().map_or(&[][..], |to| &to.0));
        rlp::uint(&mut fields, &self.value.to_be_bytes());
        rlp::bytes(&mut fields, &self.data);
        if !self.is_legacy() {
            let mut entries = Vec::new();
            for (address, keys) in &self.access_list {
                let mut entry = Vec::new();
                rlp::bytes(&mut entry, &address.0);
                let mut key_list = Vec::new();
                for key in keys {
                    rlp::bytes(&mut key_list, &key.0);
                }
                rlp::list(&mut entry, &key_list);
                rlp::list(&mut entries, &entry);
            }
            rlp::list(&mut fields, &entries);
        }
        if self.tx_type == 3 {
            rlp::uint(&mut fields, &self.max_fee_per_blob_gas.to_be_bytes());
            let mut hashes = Vec::new();
            for hash in &self.blob_hashes {
                rlp::bytes(&mut hashes, &hash.0);
            }
            rlp::list(&mut fields, &hashes);
        }
        if self.tx_type == 4 {
            let mut list = Vec::new();
            for authorization in &self.authorizations {
                authorization.encode(&mut list);
            }
            rlp::list(&mut fields, &list);
        }
        fields
    }

    /// The signing hash: `keccak256(type || rlp(fields))`, or for a legacy transaction the
    /// fields with `[chain_id, 0, 0]` appended under EIP-155.
    pub fn signing_hash(&self) -> B256 {
        let mut fields = self.unsigned_fields();
        let mut message = Vec::new();
        if self.is_legacy() {
            if let Some(chain_id) = self.chain_id {
                rlp::u64(&mut fields, chain_id);
                rlp::u64(&mut fields, 0);
                rlp::u64(&mut fields, 0);
            }
        } else {
            message.push(self.tx_type);
        }
        rlp::list(&mut message, &fields);
        HostCrypto.keccak256(&message)
    }

    pub fn signed(&self) -> Signed {
        let (parity, r, s) = sign(&self.key, &self.signing_hash(), self.signature);
        let v = if !self.is_legacy() {
            u64::from(parity)
        } else if parity > 1 {
            29
        } else {
            match self.chain_id {
                Some(chain_id) => chain_id
                    .saturating_mul(2)
                    .saturating_add(35 + u64::from(parity)),
                None => 27 + u64::from(parity),
            }
        };
        Signed { v, r, s }
    }

    /// The signed transaction as it goes in a block: `type || rlp(fields ++ signature)`.
    pub fn encode(&self) -> Vec<u8> {
        let signed = self.signed();
        let mut fields = self.unsigned_fields();
        rlp::u64(&mut fields, signed.v);
        rlp::uint(&mut fields, &signed.r);
        rlp::uint(&mut fields, &signed.s);
        let mut out = Vec::new();
        if !self.is_legacy() {
            out.push(self.tx_type);
        }
        rlp::list(&mut out, &fields);
        out
    }
}

pub fn hex(bytes: &[u8]) -> String {
    format!("0x{}", primitives::hex::encode(bytes))
}

/// `0x` and the value without leading zeros, `0x0` for zero.
pub fn quantity(big_endian: &[u8]) -> String {
    let digits = primitives::hex::encode(big_endian);
    let trimmed = digits.trim_start_matches('0');
    format!("0x{}", if trimmed.is_empty() { "0" } else { trimmed })
}

pub fn quantity_u64(value: u64) -> String {
    format!("{value:#x}")
}

pub fn parse_bytes(text: &str) -> Option<Vec<u8>> {
    let digits = text.strip_prefix("0x").unwrap_or(text);
    if digits.len() % 2 == 1 {
        primitives::hex::decode(&format!("0{digits}"))
    } else {
        primitives::hex::decode(digits)
    }
}

/// A hex quantity or data of at most 32 bytes, as a big-endian word.
pub fn parse_word(text: &str) -> Option<[u8; 32]> {
    let bytes = parse_bytes(text)?;
    let start = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len());
    let significant = &bytes[start..];
    if significant.len() > 32 {
        return None;
    }
    let mut word = [0u8; 32];
    word[32 - significant.len()..].copy_from_slice(significant);
    Some(word)
}

pub fn parse_u256(text: &str) -> Option<U256> {
    parse_word(text).map(|word| U256::from_be_bytes(&word))
}

pub fn parse_u64(text: &str) -> Option<u64> {
    parse_u256(text)?.to_u64()
}

pub fn parse_u128(text: &str) -> Option<u128> {
    let word = parse_word(text)?;
    if word[..16].iter().any(|byte| *byte != 0) {
        return None;
    }
    let mut low = [0u8; 16];
    low.copy_from_slice(&word[16..]);
    Some(u128::from_be_bytes(low))
}

pub fn parse_address(text: &str) -> Option<Address> {
    Address::from_slice(&parse_bytes(text)?)
}

pub fn parse_b256(text: &str) -> Option<B256> {
    B256::from_slice(&parse_bytes(text)?)
}

/// The pre-state in t8n's `alloc` layout. Slot values are full 32-byte words: geth reads them
/// as hashes and refuses a short quantity.
pub fn alloc_json(world: &World) -> Json {
    Json::Object(
        world
            .iter()
            .map(|(address, account)| {
                let storage = account
                    .storage
                    .iter()
                    .map(|(key, value)| (hex(&key.0), Json::str(hex(&value.to_be_bytes()))))
                    .collect();
                (
                    hex(&address.0),
                    Json::object(vec![
                        ("nonce", Json::str(quantity_u64(account.nonce))),
                        (
                            "balance",
                            Json::str(quantity(&account.balance.to_be_bytes())),
                        ),
                        ("code", Json::str(hex(&account.code))),
                        ("storage", Json::Object(storage)),
                    ]),
                )
            })
            .collect(),
    )
}

/// t8n's `alloc` layout back into a world: absent fields are zero, zero slots are dropped.
pub fn world_from_alloc(alloc: &Json) -> Result<World, String> {
    let entries = alloc.as_object().ok_or("alloc is not an object")?;
    let mut world = World::new();
    for (address, fields) in entries {
        let address = parse_address(address).ok_or_else(|| format!("bad address {address}"))?;
        let text = |name: &str| fields.get(name).and_then(Json::as_str);
        let nonce = match text("nonce") {
            Some(nonce) => parse_u64(nonce).ok_or_else(|| format!("bad nonce {nonce}"))?,
            None => 0,
        };
        let balance = match text("balance") {
            Some(balance) => parse_u256(balance).ok_or_else(|| format!("bad balance {balance}"))?,
            None => U256::ZERO,
        };
        let code = match text("code") {
            Some(code) => parse_bytes(code).ok_or_else(|| format!("bad code {code}"))?,
            None => Vec::new(),
        };
        let mut storage = BTreeMap::new();
        if let Some(slots) = fields.get("storage").and_then(Json::as_object) {
            for (key, value) in slots {
                let key = parse_word(key).ok_or_else(|| format!("bad slot {key}"))?;
                let value = value
                    .as_str()
                    .and_then(parse_u256)
                    .ok_or_else(|| format!("bad slot value {value:?}"))?;
                if !value.is_zero() {
                    storage.insert(B256(key), value);
                }
            }
        }
        world.insert(
            address,
            Account {
                nonce,
                balance,
                code,
                storage,
            },
        );
    }
    Ok(world)
}

/// The hash every executor gives block `number`: the state tests' convention (geth's
/// `vmTestBlockHash`, revm's `EmptyDB`), `keccak256` of the number in decimal.
pub fn block_hash(number: u64) -> B256 {
    HostCrypto.keccak256(number.to_string().as_bytes())
}

/// The numbers of the blocks BLOCKHASH can reach from block `number`, oldest first: the 256
/// before it, or all of them when there are fewer.
pub fn ancestors(number: u64) -> std::ops::Range<u64> {
    number.saturating_sub(256)..number
}

/// The block environment in t8n's `env` layout, without what only a block needs; `blockHashes`
/// holds every ancestor BLOCKHASH can reach.
pub fn env_json(env: &Env) -> Vec<(&'static str, Json)> {
    let hashes = ancestors(env.number)
        .map(|number| (quantity_u64(number), Json::str(hex(&block_hash(number).0))))
        .collect();
    vec![
        ("currentCoinbase", Json::str(hex(&env.coinbase.0))),
        ("currentGasLimit", Json::str(quantity_u64(env.gas_limit))),
        ("currentNumber", Json::str(quantity_u64(env.number))),
        ("currentTimestamp", Json::str(quantity_u64(env.timestamp))),
        ("currentRandom", Json::str(hex(&env.prev_randao.0))),
        ("currentDifficulty", Json::str("0x0")),
        ("currentBaseFee", Json::str(quantity_u64(env.base_fee))),
        (
            "currentExcessBlobGas",
            Json::str(quantity_u64(env.excess_blob_gas)),
        ),
        ("slotNumber", Json::str(quantity_u64(env.slot_number))),
        ("blockHashes", Json::Object(hashes)),
    ]
}

/// The signed transaction as t8n's JSON: every field, the signature included.
pub fn tx_json(tx: &Tx) -> Json {
    let signed = tx.signed();
    let mut fields = vec![
        ("type", Json::str(quantity_u64(u64::from(tx.tx_type)))),
        ("nonce", Json::str(quantity_u64(tx.nonce))),
        ("gas", Json::str(quantity_u64(tx.gas_limit))),
        // The spec's t8n loader reads an empty `to` as a contract creation.
        (
            "to",
            Json::str(tx.to.map_or(String::new(), |to| hex(&to.0))),
        ),
        ("value", Json::str(quantity(&tx.value.to_be_bytes()))),
        ("data", Json::str(hex(&tx.data))),
        ("v", Json::str(quantity_u64(signed.v))),
        ("r", Json::str(quantity(&signed.r))),
        ("s", Json::str(quantity(&signed.s))),
    ];
    if let Some(chain_id) = tx.chain_id {
        fields.push(("chainId", Json::str(quantity_u64(chain_id))));
    }
    if tx.tx_type >= 2 {
        fields.push((
            "maxFeePerGas",
            Json::str(quantity(&tx.gas_price.to_be_bytes())),
        ));
        fields.push((
            "maxPriorityFeePerGas",
            Json::str(quantity(&tx.priority_fee.to_be_bytes())),
        ));
    } else {
        fields.push(("gasPrice", Json::str(quantity(&tx.gas_price.to_be_bytes()))));
    }
    if !tx.is_legacy() {
        fields.push((
            "accessList",
            Json::Array(
                tx.access_list
                    .iter()
                    .map(|(address, keys)| {
                        Json::object(vec![
                            ("address", Json::str(hex(&address.0))),
                            (
                                "storageKeys",
                                Json::Array(
                                    keys.iter().map(|key| Json::str(hex(&key.0))).collect(),
                                ),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ));
    }
    if tx.tx_type == 3 {
        fields.push((
            "maxFeePerBlobGas",
            Json::str(quantity(&tx.max_fee_per_blob_gas.to_be_bytes())),
        ));
        fields.push((
            "blobVersionedHashes",
            Json::Array(
                tx.blob_hashes
                    .iter()
                    .map(|hash| Json::str(hex(&hash.0)))
                    .collect(),
            ),
        ));
    }
    if tx.tx_type == 4 {
        fields.push((
            "authorizationList",
            Json::Array(
                tx.authorizations
                    .iter()
                    .map(|authorization| {
                        let signed = authorization.signed();
                        Json::object(vec![
                            (
                                "chainId",
                                Json::str(quantity(&authorization.chain_id.to_be_bytes())),
                            ),
                            ("address", Json::str(hex(&authorization.address.0))),
                            ("nonce", Json::str(quantity_u64(authorization.nonce))),
                            ("v", Json::str(quantity_u64(signed.v))),
                            ("r", Json::str(quantity(&signed.r))),
                            ("s", Json::str(quantity(&signed.s))),
                        ])
                    })
                    .collect(),
            ),
        ));
    }
    Json::object(fields)
}

impl Case {
    /// The case as the crasher file keeps it: every input field, with the signed bytes beside
    /// them for reading.
    pub fn to_json(&self) -> Json {
        let env = &self.env;
        let tx = &self.tx;
        Json::object(vec![
            ("fork", Json::str(self.fork.name())),
            (
                "env",
                Json::object(vec![
                    ("coinbase", Json::str(hex(&env.coinbase.0))),
                    ("gasLimit", Json::str(quantity_u64(env.gas_limit))),
                    ("number", Json::str(quantity_u64(env.number))),
                    ("timestamp", Json::str(quantity_u64(env.timestamp))),
                    ("prevRandao", Json::str(hex(&env.prev_randao.0))),
                    ("baseFee", Json::str(quantity_u64(env.base_fee))),
                    (
                        "excessBlobGas",
                        Json::str(quantity_u64(env.excess_blob_gas)),
                    ),
                    ("slotNumber", Json::str(quantity_u64(env.slot_number))),
                ]),
            ),
            ("pre", alloc_json(&self.pre)),
            (
                "tx",
                Json::object(vec![
                    ("type", Json::str(quantity_u64(u64::from(tx.tx_type)))),
                    (
                        "chainId",
                        tx.chain_id
                            .map_or(Json::Null, |id| Json::str(quantity_u64(id))),
                    ),
                    ("nonce", Json::str(quantity_u64(tx.nonce))),
                    ("gasLimit", Json::str(quantity_u64(tx.gas_limit))),
                    ("gasPrice", Json::str(quantity(&tx.gas_price.to_be_bytes()))),
                    (
                        "priorityFee",
                        Json::str(quantity(&tx.priority_fee.to_be_bytes())),
                    ),
                    (
                        "to",
                        Json::str(tx.to.map_or(String::new(), |to| hex(&to.0))),
                    ),
                    ("value", Json::str(quantity(&tx.value.to_be_bytes()))),
                    ("data", Json::str(hex(&tx.data))),
                    (
                        "accessList",
                        Json::Array(
                            tx.access_list
                                .iter()
                                .map(|(address, keys)| {
                                    Json::object(vec![
                                        ("address", Json::str(hex(&address.0))),
                                        (
                                            "keys",
                                            Json::Array(
                                                keys.iter()
                                                    .map(|key| Json::str(hex(&key.0)))
                                                    .collect(),
                                            ),
                                        ),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                    (
                        "maxFeePerBlobGas",
                        Json::str(quantity(&tx.max_fee_per_blob_gas.to_be_bytes())),
                    ),
                    (
                        "blobHashes",
                        Json::Array(
                            tx.blob_hashes
                                .iter()
                                .map(|hash| Json::str(hex(&hash.0)))
                                .collect(),
                        ),
                    ),
                    (
                        "authorizations",
                        Json::Array(
                            tx.authorizations
                                .iter()
                                .map(|authorization| {
                                    Json::object(vec![
                                        (
                                            "chainId",
                                            Json::str(quantity(
                                                &authorization.chain_id.to_be_bytes(),
                                            )),
                                        ),
                                        ("address", Json::str(hex(&authorization.address.0))),
                                        ("nonce", Json::str(quantity_u64(authorization.nonce))),
                                        ("key", Json::str(hex(&authorization.key))),
                                        ("signature", Json::str(authorization.signature.name())),
                                        (
                                            "authority",
                                            Json::str(hex(&address_of(&authorization.key).0)),
                                        ),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                    ("key", Json::str(hex(&tx.key))),
                    ("signature", Json::str(tx.signature.name())),
                    ("sender", Json::str(hex(&tx.sender().0))),
                    ("raw", Json::str(hex(&tx.encode()))),
                ]),
            ),
        ])
    }

    pub fn from_json(value: &Json) -> Result<Case, String> {
        let env = value.get("env").ok_or("no env")?;
        let tx = value.get("tx").ok_or("no tx")?;
        let field = |object: &Json, name: &str| -> Result<String, String> {
            object
                .get(name)
                .and_then(Json::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("missing {name}"))
        };
        let number = |object: &Json, name: &str| -> Result<u64, String> {
            parse_u64(&field(object, name)?).ok_or_else(|| format!("bad {name}"))
        };
        let wide = |object: &Json, name: &str| -> Result<u128, String> {
            parse_u128(&field(object, name)?).ok_or_else(|| format!("bad {name}"))
        };
        let word = |object: &Json, name: &str| -> Result<U256, String> {
            parse_u256(&field(object, name)?).ok_or_else(|| format!("bad {name}"))
        };
        let address = |object: &Json, name: &str| -> Result<Address, String> {
            parse_address(&field(object, name)?).ok_or_else(|| format!("bad {name}"))
        };
        let key = |object: &Json, name: &str| -> Result<[u8; 32], String> {
            parse_word(&field(object, name)?).ok_or_else(|| format!("bad {name}"))
        };
        let signature = |object: &Json| -> Result<Signature, String> {
            Signature::from_name(&field(object, "signature")?).ok_or("bad signature".into())
        };
        let hashes = |items: Option<&Json>| -> Result<Vec<B256>, String> {
            items
                .and_then(Json::as_array)
                .unwrap_or_default()
                .iter()
                .map(|item| {
                    item.as_str()
                        .and_then(parse_b256)
                        .ok_or("bad hash".to_string())
                })
                .collect()
        };
        let access_list = tx
            .get("accessList")
            .and_then(Json::as_array)
            .unwrap_or_default()
            .iter()
            .map(|entry| Ok((address(entry, "address")?, hashes(entry.get("keys"))?)))
            .collect::<Result<Vec<_>, String>>()?;
        let authorizations = tx
            .get("authorizations")
            .and_then(Json::as_array)
            .unwrap_or_default()
            .iter()
            .map(|entry| {
                Ok(Authorization {
                    chain_id: word(entry, "chainId")?,
                    address: address(entry, "address")?,
                    nonce: number(entry, "nonce")?,
                    key: key(entry, "key")?,
                    signature: signature(entry)?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        // A crasher without `fork` runs under Amsterdam.
        let fork = match value.get("fork") {
            None => CaseFork::Amsterdam,
            Some(fork) => fork.as_str().and_then(CaseFork::parse).ok_or("bad fork")?,
        };
        Ok(Case {
            fork,
            env: Env {
                coinbase: address(env, "coinbase")?,
                gas_limit: number(env, "gasLimit")?,
                number: number(env, "number")?,
                timestamp: number(env, "timestamp")?,
                prev_randao: B256(key(env, "prevRandao")?),
                base_fee: number(env, "baseFee")?,
                excess_blob_gas: number(env, "excessBlobGas")?,
                slot_number: number(env, "slotNumber")?,
            },
            pre: world_from_alloc(value.get("pre").ok_or("no pre")?)?,
            tx: Tx {
                tx_type: u8::try_from(number(tx, "type")?).map_err(|_| "bad type")?,
                chain_id: match tx.get("chainId") {
                    Some(Json::Null) | None => None,
                    Some(_) => Some(number(tx, "chainId")?),
                },
                nonce: number(tx, "nonce")?,
                gas_limit: number(tx, "gasLimit")?,
                gas_price: wide(tx, "gasPrice")?,
                priority_fee: wide(tx, "priorityFee")?,
                to: match field(tx, "to")?.as_str() {
                    "" => None,
                    to => Some(parse_address(to).ok_or("bad to")?),
                },
                value: word(tx, "value")?,
                data: parse_bytes(&field(tx, "data")?).ok_or("bad data")?,
                access_list,
                max_fee_per_blob_gas: wide(tx, "maxFeePerBlobGas")?,
                blob_hashes: hashes(tx.get("blobHashes"))?,
                authorizations,
                key: key(tx, "key")?,
                signature: signature(tx)?,
            },
        })
    }
}

/// A type-2 call of a contract running `code`, with `extra` gas above the intrinsic cost: the
/// shape the unit tests pin an oracle's behaviour on.
#[cfg(test)]
pub(crate) fn call_case(code: &[u8], extra: u64) -> Case {
    let key = [0x11u8; 32];
    let target = Address([0xc0; 20]);
    let mut pre = World::new();
    pre.insert(
        address_of(&key),
        Account {
            balance: U256::from_u64(1 << 60),
            ..Account::default()
        },
    );
    pre.insert(
        target,
        Account {
            nonce: 1,
            code: code.to_vec(),
            ..Account::default()
        },
    );
    let mut case = Case {
        fork: CaseFork::Amsterdam,
        env: Env {
            coinbase: Address([0xcb; 20]),
            gas_limit: 30_000_000,
            number: 1,
            timestamp: 1_000,
            prev_randao: B256([2; 32]),
            base_fee: 7,
            excess_blob_gas: 0,
            slot_number: 1,
        },
        pre,
        tx: Tx {
            tx_type: 2,
            chain_id: Some(CHAIN_ID),
            nonce: 0,
            gas_limit: 0,
            gas_price: 10,
            priority_fee: 1,
            to: Some(target),
            value: U256::ZERO,
            data: Vec::new(),
            access_list: Vec::new(),
            max_fee_per_blob_gas: 0,
            blob_hashes: Vec::new(),
            authorizations: Vec::new(),
            key,
            signature: Signature::Valid,
        },
    };
    let raw = case.tx.encode();
    let decoded = evm::transaction::decode_transaction(&raw).expect("a well-formed call");
    let intrinsic = evm::gas::intrinsic_cost::<evm::fork::Amsterdam>(&decoded, &case.tx.sender());
    case.tx.gas_limit = intrinsic.execution.max(intrinsic.calldata_floor) + extra;
    case
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Case {
        let key = [0x11u8; 32];
        let mut storage = BTreeMap::new();
        storage.insert(B256([1; 32]), U256::from_u64(5));
        let mut pre = World::new();
        pre.insert(
            Address([0xc0; 20]),
            Account {
                nonce: 1,
                balance: U256::from_u64(7),
                code: vec![0x60, 0x01],
                storage,
            },
        );
        Case {
            fork: CaseFork::Amsterdam,
            env: Env {
                coinbase: Address([0xcb; 20]),
                gas_limit: 30_000_000,
                number: 1,
                timestamp: 1000,
                prev_randao: B256([2; 32]),
                base_fee: 7,
                excess_blob_gas: 0,
                slot_number: 3,
            },
            pre,
            tx: Tx {
                tx_type: 4,
                chain_id: Some(CHAIN_ID),
                nonce: 0,
                gas_limit: 100_000,
                gas_price: 10,
                priority_fee: 1,
                to: Some(Address([0xc0; 20])),
                value: U256::from_u64(1),
                data: vec![1, 2, 3],
                access_list: vec![(Address([0xaa; 20]), vec![B256([3; 32])])],
                max_fee_per_blob_gas: 0,
                blob_hashes: vec![],
                authorizations: vec![Authorization {
                    chain_id: U256::ZERO,
                    address: Address([0xc0; 20]),
                    nonce: 0,
                    key: [0x22; 32],
                    signature: Signature::HighS,
                }],
                key,
                signature: Signature::Valid,
            },
        }
    }

    #[test]
    fn a_case_round_trips_through_its_json() {
        let case = sample();
        let text = case.to_json().pretty();
        let back = Case::from_json(&Json::parse(&text).unwrap()).unwrap();
        assert_eq!(back, case);
    }

    #[test]
    fn signatures_recover_the_key_and_breaks_are_as_named() {
        let case = sample();
        let tx = &case.tx;
        let signed = tx.signed();
        let mut signature = [0u8; 64];
        signature[..32].copy_from_slice(&signed.r);
        signature[32..].copy_from_slice(&signed.s);
        let hash = tx.signing_hash();
        let recovered = HostCrypto.secp256k1_recover(&hash, &signature, signed.v as u8);
        assert_eq!(recovered, Some(tx.sender()));
        let half = U256::from_be_bytes(&SECP256K1N).shift_right(U256::ONE);
        assert!(U256::from_be_bytes(&signed.s) <= half);

        // High s is the same key's other signature.
        let authorization = &tx.authorizations[0];
        let high = authorization.signed();
        assert!(U256::from_be_bytes(&high.s) > half);
        signature[..32].copy_from_slice(&high.r);
        signature[32..].copy_from_slice(&high.s);
        assert_eq!(
            HostCrypto.secp256k1_recover(&authorization.signing_hash(), &signature, high.v as u8),
            Some(address_of(&authorization.key))
        );

        let mut legacy = tx.clone();
        legacy.tx_type = 0;
        legacy.chain_id = None;
        assert!(matches!(legacy.signed().v, 27 | 28));
        legacy.chain_id = Some(1);
        assert!(matches!(legacy.signed().v, 37 | 38));
        legacy.signature = Signature::BadParity;
        assert_eq!(legacy.signed().v, 29);
    }

    #[test]
    fn encodings_follow_rlp() {
        let mut out = Vec::new();
        rlp::bytes(&mut out, &[0x7f]);
        rlp::bytes(&mut out, &[0x80]);
        rlp::u64(&mut out, 0);
        rlp::u64(&mut out, 1024);
        assert_eq!(out, [0x7f, 0x81, 0x80, 0x80, 0x82, 0x04, 0x00]);
        let mut long = Vec::new();
        rlp::bytes(&mut long, &[0xaa; 56]);
        assert_eq!(&long[..2], &[0xb8, 56]);
        let mut list = Vec::new();
        rlp::list(&mut list, &[0x01; 60]);
        assert_eq!(&list[..2], &[0xf8, 60]);
        // The encoded transaction decodes in the guest's EVM with the same fields.
        let case = sample();
        let raw = case.tx.encode();
        let decoded = evm::transaction::decode_transaction(&raw).unwrap();
        assert_eq!(decoded.chain_id, Some(CHAIN_ID));
        assert_eq!(decoded.to, case.tx.to);
        assert_eq!(decoded.data, &case.tx.data[..]);
        assert_eq!(decoded.authorizations.len(), 1);
    }
}
