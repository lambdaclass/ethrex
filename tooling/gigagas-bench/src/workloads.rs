use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use ethrex_common::types::{EIP1559Transaction, Transaction, TxKind};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H160, H256, U256};
use rayon::prelude::*;
use secp256k1::{Message, SECP256K1, SecretKey};
use serde::{Deserialize, Serialize};

/// Deployed ERC-20 benchmark contract address.
pub const ERC20_ADDR: Address = H160([
    0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x01,
]);

/// Deployed synthetic constant-product AMM pool benchmark contract address.
pub const DEFI_POOL_ADDR: Address = H160([
    0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x02,
]);

/// One distinct EIP-7702 authority and implementation per transaction index.
pub(crate) fn delegate_once_addresses(index: usize) -> (Address, Address) {
    // The probe is capped at 2,048 transactions. Keep both ranges disjoint.
    (
        Address::from_low_u64_be(0x10000 + index as u64),
        Address::from_low_u64_be(0x20000 + index as u64),
    )
}

/// Block fee recipient (coinbase) used by generated benchmark blocks.
pub const FEE_RECIPIENT: Address = Address::repeat_byte(0xfe);

/// Number of hot AMM liquidity pools shared by contended `mixed-defi` swaps.
pub const NUM_HOT_POOLS: u64 = 4;

/// Initial token balance pre-seeded for every benchmark account in `ERC20_ADDR`.
pub const INITIAL_ERC20_BALANCE: u128 = 1_000_000_000_000;

/// Initial reserve0 / reserve1 pre-seeded in each hot AMM pool (`10^18`).
pub const INITIAL_POOL_RESERVE: u128 = 1_000_000_000_000_000_000;

/// ERC-20 `transfer(address,uint256)` 4-byte selector (`0xa9059cbb`).
pub const ERC20_TRANSFER_SELECTOR: [u8; 4] = [0xa9, 0x05, 0x9c, 0xbb];

/// ERC-20 `Transfer(address,address,uint256)` topic0 hash.
pub const ERC20_TRANSFER_TOPIC: [u8; 32] = [
    0xdd, 0xf2, 0x52, 0xad, 0x1b, 0xe2, 0xc8, 0x9b, 0x69, 0xc2, 0xb0, 0x68, 0xfc, 0x37, 0x8d, 0xaa,
    0x95, 0x2b, 0xa7, 0xf1, 0x63, 0xc4, 0xa1, 0x16, 0x28, 0xf5, 0x5a, 0x4d, 0xf5, 0x23, 0xb3, 0xef,
];

/// AMM `swap(uint256,uint256)` 4-byte selector (`keccak256("swap(uint256,uint256)")[..4]`).
pub const DEFI_SWAP_SELECTOR: [u8; 4] = [0xd9, 0x60, 0x73, 0xcf];

/// AMM `Swap(uint256,uint256,uint256)` topic0 hash (`keccak256("Swap(uint256,uint256,uint256)")`).
pub const DEFI_SWAP_TOPIC: [u8; 32] = [
    0x92, 0xd9, 0x41, 0xe0, 0xc1, 0x14, 0xcd, 0x43, 0x79, 0xba, 0x1e, 0x7d, 0x06, 0x8a, 0x43, 0x3f,
    0x9e, 0x84, 0x07, 0x0e, 0x2b, 0xd5, 0x21, 0x30, 0x06, 0x93, 0x50, 0x01, 0xf2, 0x72, 0x0c, 0x3c,
];

/// Gas limit attached to native ETH transfer transactions (`21,000` intrinsic gas).
const ETH_TRANSFER_GAS_LIMIT: u64 = 21_000;

/// Gas limit attached to ERC-20 `transfer(address,uint256)` transactions.
const ERC20_TRANSFER_GAS_LIMIT: u64 = 100_000;

/// Gas limit attached to AMM `swap(uint256,uint256)` transactions.
const DEFI_SWAP_GAS_LIMIT: u64 = 150_000;

/// Supported benchmark workload profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkloadKind {
    /// Disjoint EOA-to-EOA native ETH transfers (`21,000` gas each).
    EthTransfers,
    /// Real deployed ERC-20 `transfer` calls (`KECCAK256` + `SLOAD` + `SSTORE` + `LOG3`).
    Erc20Transfers,
    /// Realistic mix of disjoint ETH/ERC-20 transfers plus contended hot AMM pool swaps.
    MixedDefi,
    /// SHA-256 precompile with distinct inputs. Opt in separately from the original suite.
    Sha256,
    OsakaMixed,
    OsakaCold,
    OsakaChurn,
    OsakaJumpStatic,
    OsakaJumpComputed,
    OsakaDirty,
    OsakaDelegateOnce,
    OsakaDelegated,
    OsakaCalls,
    OsakaNested,
}

impl WorkloadKind {
    pub fn osaka(self) -> bool {
        matches!(
            self,
            Self::OsakaMixed
                | Self::OsakaCold
                | Self::OsakaChurn
                | Self::OsakaJumpStatic
                | Self::OsakaJumpComputed
                | Self::OsakaDirty
                | Self::OsakaDelegateOnce
                | Self::OsakaDelegated
                | Self::OsakaCalls
                | Self::OsakaNested
        )
    }

    pub const ALL: [WorkloadKind; 3] = [
        WorkloadKind::EthTransfers,
        WorkloadKind::Erc20Transfers,
        WorkloadKind::MixedDefi,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            WorkloadKind::EthTransfers => "eth-transfers",
            WorkloadKind::Erc20Transfers => "erc20-transfers",
            WorkloadKind::MixedDefi => "mixed-defi",
            Self::OsakaMixed => "osaka-mixed",
            Self::OsakaChurn => "osaka-churn",
            Self::OsakaCold => "osaka-cold",
            Self::OsakaJumpStatic => "osaka-jump-static",
            Self::OsakaJumpComputed => "osaka-jump-computed",
            Self::OsakaDirty => "osaka-dirty",
            Self::OsakaDelegateOnce => "osaka-delegate-once",
            Self::OsakaDelegated => "osaka-delegated",
            Self::OsakaCalls => "osaka-calls",
            Self::OsakaNested => "osaka-nested",
            WorkloadKind::Sha256 => "sha256",
        }
    }

    /// Default contention fraction for this workload when not overridden by the user.
    pub fn default_conflict_ratio(self) -> f64 {
        match self {
            WorkloadKind::EthTransfers | WorkloadKind::Erc20Transfers => 0.0,
            WorkloadKind::MixedDefi | Self::OsakaMixed => 0.25,
            Self::OsakaChurn
            | Self::OsakaCold
            | Self::OsakaJumpStatic
            | Self::OsakaJumpComputed
            | Self::OsakaDirty
            | Self::OsakaDelegateOnce
            | Self::OsakaDelegated
            | Self::OsakaCalls
            | Self::OsakaNested => 0.0,
            WorkloadKind::Sha256 => 0.0,
        }
    }

    /// Conservative upper bound on gas per transaction used to size the block gas limit.
    pub fn max_gas_per_tx(self) -> u64 {
        match self {
            WorkloadKind::EthTransfers => ETH_TRANSFER_GAS_LIMIT,
            WorkloadKind::Erc20Transfers => ERC20_TRANSFER_GAS_LIMIT,
            WorkloadKind::MixedDefi | Self::OsakaMixed => DEFI_SWAP_GAS_LIMIT,
            Self::OsakaChurn
            | Self::OsakaCold
            | Self::OsakaJumpStatic
            | Self::OsakaJumpComputed
            | Self::OsakaDirty
            | Self::OsakaDelegateOnce
            | Self::OsakaDelegated
            | Self::OsakaCalls
            | Self::OsakaNested => 400_000,
            WorkloadKind::Sha256 => 100_000,
        }
    }

    /// Conservative per-block transaction cap staying strictly within Ethereum's 8 MiB Osaka RLP
    /// block-size limit (`8,388,608` bytes) with headroom for signatures, BAL, and RLP framing.
    pub fn max_txs_per_block(self) -> usize {
        match self {
            WorkloadKind::EthTransfers => 50_000,
            WorkloadKind::Erc20Transfers => 35_000,
            WorkloadKind::MixedDefi | Self::OsakaMixed => 35_000,
            Self::OsakaChurn
            | Self::OsakaCold
            | Self::OsakaJumpStatic
            | Self::OsakaJumpComputed
            | Self::OsakaDirty
            | Self::OsakaDelegateOnce
            | Self::OsakaDelegated
            | Self::OsakaCalls
            | Self::OsakaNested => 2048,
            WorkloadKind::Sha256 => 12_000,
        }
    }
}

/// Deterministic funded EOA keypair used to sign benchmark transactions.
#[derive(Clone)]
pub struct BenchAccount {
    pub secret_key: SecretKey,
    pub address: Address,
}

impl BenchAccount {
    /// Derive a deterministic secp256k1 account from `(seed, index)`.
    pub fn from_seed(seed: u64, index: usize) -> Result<Self> {
        let mut salt = [0u8; 24];
        salt[0..8].copy_from_slice(&seed.to_be_bytes());
        salt[8..16].copy_from_slice(&(index as u64).to_be_bytes());
        for attempt in 0u64..16 {
            salt[16..24].copy_from_slice(&attempt.to_be_bytes());
            let digest = keccak(salt);
            if let Ok(secret_key) = SecretKey::from_slice(digest.as_bytes()) {
                let pubkey = secret_key.public_key(SECP256K1).serialize_uncompressed();
                let addr_hash = keccak(&pubkey[1..]);
                let address = Address::from_slice(&addr_hash.as_bytes()[12..]);
                return Ok(Self {
                    secret_key,
                    address,
                });
            }
        }
        anyhow::bail!("failed to derive secp256k1 secret key for account {index}");
    }

    /// Sign a real EIP-1559 transaction with secp256k1 ECDSA.
    pub fn sign_eip1559(
        &self,
        chain_id: u64,
        nonce: u64,
        to: Address,
        value: U256,
        data: Vec<u8>,
        gas_limit: u64,
    ) -> Result<Transaction> {
        let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: U256::from(2_000_000_000_u64),
            max_fee_per_gas: U256::from(100_000_000_000_u64),
            gas_limit,
            to: TxKind::Call(to),
            value,
            data: Bytes::from(data),
            access_list: Vec::new(),
            ..Default::default()
        });
        let (payload, _) = tx
            .signing_payload()
            .context("compute EIP-1559 signing payload")?
            .context("EIP-1559 transaction missing signing payload")?;
        let digest = keccak(&payload).0;
        let msg = Message::from_digest(digest);
        let (rec_id, sig) = SECP256K1
            .sign_ecdsa_recoverable(&msg, &self.secret_key)
            .serialize_compact();
        let y_parity = match i32::from(rec_id) {
            0 => 0u8,
            1 => 1u8,
            other => anyhow::bail!("unrepresentable EIP-1559 ECDSA recovery id: {other}"),
        };
        if let Transaction::EIP1559Transaction(inner) = &mut tx {
            inner.signature_r = U256::from_big_endian(&sig[..32]);
            inner.signature_s = U256::from_big_endian(&sig[32..]);
            inner.signature_y_parity = U256::from(y_parity);
        }
        Ok(tx)
    }
}

/// Generate `count` deterministic benchmark accounts in parallel.
pub fn generate_accounts(seed: u64, count: usize) -> Result<Vec<BenchAccount>> {
    ensure!(count >= 2, "at least 2 benchmark accounts are required");
    (0..count)
        .into_par_iter()
        .map(|idx| BenchAccount::from_seed(seed, idx))
        .collect()
}

/// Minimal label-resolving EVM assembler so contract bytecode has zero manual jump offsets.
struct EvmAsm {
    code: Vec<u8>,
    patches: Vec<(usize, &'static str)>,
    labels: BTreeMap<&'static str, usize>,
}

impl EvmAsm {
    fn new() -> Self {
        Self {
            code: Vec::new(),
            patches: Vec::new(),
            labels: BTreeMap::new(),
        }
    }

    fn op(&mut self, byte: u8) -> &mut Self {
        self.code.push(byte);
        self
    }

    fn push1(&mut self, v: u8) -> &mut Self {
        self.code.push(0x60);
        self.code.push(v);
        self
    }

    fn push4(&mut self, bytes: &[u8; 4]) -> &mut Self {
        self.code.push(0x63);
        self.code.extend_from_slice(bytes);
        self
    }

    fn push20(&mut self, bytes: &[u8; 20]) -> &mut Self {
        self.code.push(0x73);
        self.code.extend_from_slice(bytes);
        self
    }

    fn push32(&mut self, bytes: &[u8; 32]) -> &mut Self {
        self.code.push(0x7f);
        self.code.extend_from_slice(bytes);
        self
    }

    fn push_label(&mut self, label: &'static str) -> &mut Self {
        self.code.push(0x61); // PUSH2
        let patch_at = self.code.len();
        self.code.extend_from_slice(&[0x00, 0x00]);
        self.patches.push((patch_at, label));
        self
    }

    fn label(&mut self, name: &'static str) -> &mut Self {
        let pc = self.code.len();
        self.labels.insert(name, pc);
        self.code.push(0x5b); // JUMPDEST
        self
    }

    fn finish(mut self) -> Result<Bytes> {
        for (pos, name) in self.patches {
            let target = *self
                .labels
                .get(name)
                .with_context(|| format!("undefined EVM label `{name}`"))?;
            let target_u16 = u16::try_from(target)
                .with_context(|| format!("EVM label `{name}` offset overflow: {target}"))?;
            let bytes = target_u16.to_be_bytes();
            self.code[pos] = bytes[0];
            self.code[pos + 1] = bytes[1];
        }
        Ok(Bytes::from(self.code))
    }
}

/// The child increments the sender's mapping entry. Odd calls revert after
/// writing. Check both the status and return size so an exceptional halt cannot
/// masquerade as an expected revert.
pub(crate) fn nested_storage_code() -> Result<(Bytes, Bytes)> {
    let mut child = EvmAsm::new();
    child.op(0x5f).op(0x35).op(0x5f).op(0x52); // mstore(0, calldataload(0))
    child.push1(64).op(0x5f).op(0x20); // keccak256(sender, 0)
    child.op(0x80).op(0x54).push1(1).op(0x01).op(0x90).op(0x55); // increment
    child
        .op(0x36)
        .push1(33)
        .op(0x14)
        .push_label("rollback")
        .op(0x57);
    child.push1(32).op(0x5f).op(0xf3);
    child.label("rollback").push1(32).op(0x5f).op(0xfd);

    let mut parent = EvmAsm::new();
    parent.op(0x33).op(0x5f).op(0x52); // mstore(0, caller)
    for i in 0..8 {
        parent
            .push1(32)
            .push1(64)
            .push1(32 + i % 2)
            .op(0x5f)
            .op(0x5f)
            .push20(DEFI_POOL_ADDR.as_fixed_bytes())
            .op(0x5a)
            .op(0xf1);
        if i % 2 == 0 {
            parent.op(0x15);
        }
        parent.push_label("fail").op(0x57);
        parent
            .op(0x3d)
            .push1(32)
            .op(0x14)
            .op(0x15)
            .push_label("fail")
            .op(0x57);
    }
    parent.op(0x00).label("fail").op(0xfe);
    Ok((parent.finish()?, child.finish()?))
}

/// Standard Solidity `mapping(address => uint256)` storage slot at slot 0:
/// `keccak256(abi.encode(addr, uint256(0)))`.
pub fn erc20_balance_slot(addr: Address) -> H256 {
    let mut preimage = [0u8; 64];
    preimage[12..32].copy_from_slice(addr.as_bytes());
    keccak(preimage)
}

/// Real ERC-20 `transfer(address to, uint256 amount)` runtime bytecode:
/// - verifies `calldatasize >= 68` and selector `0xa9059cbb`,
/// - computes `keccak256(caller, 0)` and `keccak256(to, 0)`,
/// - enforces `balances[caller] >= amount`, updates both slots via `SSTORE`,
/// - emits `LOG3` `Transfer(address indexed from, address indexed to, uint256 value)`,
/// - returns ABI-encoded `bool(true)`.
pub fn erc20_bytecode() -> Result<Bytes> {
    let mut a = EvmAsm::new();
    // Require calldatasize >= 68
    a.push1(68)
        .op(0x36) // CALLDATASIZE
        .op(0x10) // LT: calldatasize < 68
        .push_label("revert")
        .op(0x57); // JUMPI

    // Require selector == 0xa9059cbb
    a.push1(0)
        .op(0x35) // CALLDATALOAD
        .push1(224)
        .op(0x1c) // SHR
        .push4(&ERC20_TRANSFER_SELECTOR)
        .op(0x14) // EQ
        .op(0x15) // ISZERO
        .push_label("revert")
        .op(0x57); // JUMPI

    // from_slot = keccak256(abi.encode(caller, 0))
    a.op(0x33) // CALLER
        .push1(0)
        .op(0x52) // MSTORE
        .push1(0)
        .push1(32)
        .op(0x52) // MSTORE
        .push1(64)
        .push1(0)
        .op(0x20); // KECCAK256 -> [from_slot]

    // Load from_bal and amount
    a.op(0x80) // DUP1 -> [from_slot, from_slot]
        .op(0x54) // SLOAD -> [from_bal, from_slot]
        .push1(36)
        .op(0x35); // CALLDATALOAD -> [amount, from_bal, from_slot]

    // Revert if from_bal < amount
    a.op(0x81) // DUP2 -> [from_bal, amount, from_bal, from_slot]
        .op(0x81) // DUP2 -> [amount, from_bal, amount, from_bal, from_slot]
        .op(0x90) // SWAP1 -> [from_bal, amount, amount, from_bal, from_slot]
        .op(0x10) // LT -> [from_bal < amount, amount, from_bal, from_slot]
        .push_label("revert")
        .op(0x57); // JUMPI -> [amount, from_bal, from_slot]

    // new_from_bal = from_bal - amount; SSTORE(from_slot, new_from_bal)
    a.op(0x80) // DUP1 -> [amount, amount, from_bal, from_slot]
        .op(0x91) // SWAP2 -> [from_bal, amount, amount, from_slot]
        .op(0x03) // SUB -> [from_bal - amount, amount, from_slot]
        .op(0x90) // SWAP1 -> [amount, new_from_bal, from_slot]
        .op(0x91) // SWAP2 -> [from_slot, new_from_bal, amount]
        .op(0x55); // SSTORE -> [amount]

    // to = calldataload(4) & ((1 << 160) - 1)
    a.push1(4)
        .op(0x35) // CALLDATALOAD
        .push20(&[0xff; 20])
        .op(0x16); // AND -> [to, amount]

    // to_slot = keccak256(abi.encode(to, 0)) (mem[32..64] is already 0)
    a.op(0x80) // DUP1 -> [to, to, amount]
        .push1(0)
        .op(0x52) // MSTORE -> [to, amount]
        .push1(64)
        .push1(0)
        .op(0x20); // KECCAK256 -> [to_slot, to, amount]

    // SSTORE(to_slot, SLOAD(to_slot) + amount)
    a.op(0x80) // DUP1 -> [to_slot, to_slot, to, amount]
        .op(0x54) // SLOAD -> [to_bal, to_slot, to, amount]
        .op(0x83) // DUP4 -> [amount, to_bal, to_slot, to, amount]
        .op(0x01) // ADD -> [new_to_bal, to_slot, to, amount]
        .op(0x90) // SWAP1 -> [to_slot, new_to_bal, to, amount]
        .op(0x55); // SSTORE -> [to, amount]

    // LOG3(0, 32, TRANSFER_TOPIC, caller, to) with mem[0..32] = amount
    a.op(0x81) // DUP2 -> [amount, to, amount]
        .push1(0)
        .op(0x52) // MSTORE -> [to, amount]
        .op(0x33) // CALLER -> [caller, to, amount]
        .push32(&ERC20_TRANSFER_TOPIC) // [topic0, caller, to, amount]
        .push1(32)
        .push1(0)
        .op(0xa3); // LOG3 -> [amount]

    // Return bool(true)
    a.push1(1).push1(0).op(0x52).push1(32).push1(0).op(0xf3); // RETURN

    a.label("revert").push1(0).push1(0).op(0xfd); // REVERT
    a.finish()
}

/// Encode ABI calldata for ERC-20 `transfer(address to, uint256 amount)`.
pub fn encode_erc20_transfer(to: Address, amount: u64) -> Vec<u8> {
    let mut data = vec![0u8; 68];
    data[0..4].copy_from_slice(&ERC20_TRANSFER_SELECTOR);
    data[16..36].copy_from_slice(to.as_bytes());
    data[36..68].copy_from_slice(&U256::from(amount).to_big_endian());
    data
}

/// Storage slot for AMM pool `pool_id` reserve (`slot_idx == 0` for reserve0, `1` for reserve1).
pub fn defi_pool_reserve_slot(pool_id: u64, slot_idx: u64) -> H256 {
    let mut preimage = [0u8; 64];
    preimage[0..32].copy_from_slice(&U256::from(pool_id).to_big_endian());
    preimage[32..64].copy_from_slice(&U256::from(slot_idx).to_big_endian());
    keccak(preimage)
}

/// Storage slot for a caller's accumulated synthetic AMM output balance across all pools:
/// `keccak256(abi.encode(caller, uint256(2)))`.
pub fn defi_user_slot(addr: Address) -> H256 {
    let mut preimage = [0u8; 64];
    preimage[12..32].copy_from_slice(addr.as_bytes());
    preimage[32..64].copy_from_slice(&U256::from(2u64).to_big_endian());
    keccak(preimage)
}

/// Synthetic constant-product AMM `swap(uint256 pool_id, uint256 amount_in)` runtime bytecode:
/// - verifies `calldatasize >= 68` and selector `keccak256("swap(uint256,uint256)")[..4]`,
/// - loads shared pool reserves `r0`, `r1`,
/// - computes invariant-preserving fee-free swap:
///   `new_r0 = r0 + amount_in`,
///   `amount_out = floor((r1 * amount_in) / new_r0)` (rounds down so `new_r0 * new_r1 >= r0 * r1`),
///   `new_r1 = r1 - amount_out`,
/// - updates both shared pool reserve slots AND the caller's accumulated output slot via `SSTORE`
///   (synthetic reserve-update workload; does not debit a separate external ERC-20 input balance),
/// - emits `LOG2` `Swap(uint256 indexed pool_id, uint256 amount_in, uint256 amount_out)` and returns `amount_out`.
pub fn defi_pool_bytecode() -> Result<Bytes> {
    let mut a = EvmAsm::new();
    // Require calldatasize >= 68
    a.push1(68)
        .op(0x36) // CALLDATASIZE
        .op(0x10) // LT
        .push_label("revert")
        .op(0x57); // JUMPI

    // Require selector == keccak256("swap(uint256,uint256)")[..4]
    a.push1(0)
        .op(0x35) // CALLDATALOAD
        .push1(224)
        .op(0x1c) // SHR
        .push4(&DEFI_SWAP_SELECTOR)
        .op(0x14) // EQ
        .op(0x15) // ISZERO
        .push_label("revert")
        .op(0x57); // JUMPI

    // r0_slot = keccak256(pool_id, 0); r1_slot = keccak256(pool_id, 1)
    a.push1(4)
        .op(0x35) // CALLDATALOAD (pool_id)
        .push1(0)
        .op(0x52) // mem[0..32] = pool_id
        .push1(0)
        .push1(32)
        .op(0x52) // mem[32..64] = 0
        .push1(64)
        .push1(0)
        .op(0x20) // KECCAK256 -> [r0_slot]
        .push1(1)
        .push1(32)
        .op(0x52) // mem[32..64] = 1
        .push1(64)
        .push1(0)
        .op(0x20); // KECCAK256 -> [r1_slot, r0_slot]

    // Load r0, r1 -> stack: [r1, r0, r1_slot, r0_slot]
    a.op(0x81) // DUP2 -> [r0_slot, r1_slot, r0_slot]
        .op(0x54) // SLOAD -> [r0, r1_slot, r0_slot]
        .op(0x81) // DUP2 -> [r1_slot, r0, r1_slot, r0_slot]
        .op(0x54); // SLOAD -> [r1, r0, r1_slot, r0_slot]

    // new_r0 = r0 + amount_in; revert if new_r0 == 0
    // stack after: [new_r0, amount_in, r1, r0, r1_slot, r0_slot]
    a.push1(36)
        .op(0x35) // CALLDATALOAD(amount_in) -> [amount_in, r1, r0, r1_slot, r0_slot]
        .op(0x82) // DUP3 (r0) -> [r0, amount_in, r1, r0, r1_slot, r0_slot]
        .op(0x81) // DUP2 (amount_in) -> [amount_in, r0, amount_in, r1, r0, r1_slot, r0_slot]
        .op(0x01) // ADD -> [new_r0, amount_in, r1, r0, r1_slot, r0_slot]
        .op(0x80) // DUP1
        .op(0x15) // ISZERO
        .push_label("revert")
        .op(0x57); // JUMPI

    // amount_out = floor((r1 * amount_in) / new_r0); revert if amount_out == 0
    // stack after: [amount_out, new_r0, amount_in, r1, r0, r1_slot, r0_slot]
    a.op(0x82) // DUP3 (r1)
        .op(0x82) // DUP3 (amount_in)
        .op(0x02) // MUL -> [r1 * amount_in, new_r0, amount_in, r1, r0, r1_slot, r0_slot]
        .op(0x81) // DUP2 (new_r0)
        .op(0x90) // SWAP1 -> [r1 * amount_in, new_r0, new_r0, amount_in, r1, r0, r1_slot, r0_slot]
        .op(0x04) // DIV -> [amount_out, new_r0, amount_in, r1, r0, r1_slot, r0_slot]
        .op(0x80) // DUP1
        .op(0x15) // ISZERO
        .push_label("revert")
        .op(0x57); // JUMPI

    // new_r1 = r1 - amount_out
    // stack after: [new_r1, amount_out, new_r0, amount_in, r1, r0, r1_slot, r0_slot]
    a.op(0x80) // DUP1 (amount_out)
        .op(0x84) // DUP5 (r1) -> [r1, amount_out, amount_out, new_r0, amount_in, r1, r0, r1_slot, r0_slot]
        .op(0x03); // SUB -> [new_r1, amount_out, new_r0, amount_in, r1, r0, r1_slot, r0_slot]

    // SSTORE(r0_slot, new_r0); SSTORE(r1_slot, new_r1); POP new_r1
    // stack after: [amount_out, new_r0, amount_in, r1, r0, r1_slot, r0_slot]
    a.op(0x82) // DUP3 (new_r0) -> shifts r0_slot to index 9
        .op(0x88) // DUP9 (r0_slot)
        .op(0x55) // SSTORE
        .op(0x80) // DUP1 (new_r1) -> shifts r1_slot to index 8
        .op(0x87) // DUP8 (r1_slot)
        .op(0x55) // SSTORE
        .op(0x50); // POP new_r1

    // user_slot = keccak256(caller, 2); SSTORE(user_slot, SLOAD(user_slot) + amount_out)
    a.op(0x33) // CALLER
        .push1(0)
        .op(0x52)
        .push1(2)
        .push1(32)
        .op(0x52)
        .push1(64)
        .push1(0)
        .op(0x20) // KECCAK256 -> [user_slot, amount_out, ...]
        .op(0x80) // DUP1
        .op(0x54) // SLOAD -> [user_bal, user_slot, amount_out, ...]
        .op(0x82) // DUP3 (amount_out)
        .op(0x01) // ADD
        .op(0x90) // SWAP1
        .op(0x55); // SSTORE -> [amount_out, ...]

    // LOG2(0, 64, DEFI_SWAP_TOPIC, pool_id) with mem[0..32]=amount_in, mem[32..64]=amount_out
    a.push1(36)
        .op(0x35) // amount_in
        .push1(0)
        .op(0x52)
        .op(0x80) // DUP1 (amount_out)
        .push1(32)
        .op(0x52)
        .push1(4)
        .op(0x35) // topic1 = pool_id
        .push32(&DEFI_SWAP_TOPIC) // topic0
        .push1(64)
        .push1(0)
        .op(0xa2); // LOG2

    // Return amount_out from mem[32..64]
    a.push1(32).push1(32).op(0xf3); // RETURN

    a.label("revert").push1(0).push1(0).op(0xfd); // REVERT
    a.finish()
}

/// Encode ABI calldata for AMM `swap(uint256 pool_id, uint256 amount_in)`.
pub fn encode_defi_swap(pool_id: u64, amount_in: u64) -> Vec<u8> {
    let mut data = vec![0u8; 68];
    data[0..4].copy_from_slice(&DEFI_SWAP_SELECTOR);
    data[4..36].copy_from_slice(&U256::from(pool_id).to_big_endian());
    data[36..68].copy_from_slice(&U256::from(amount_in).to_big_endian());
    data
}

/// Observed per-block workload composition, sender reuse, and hot-target selection counts.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct BlockWorkloadStats {
    pub unique_senders: usize,
    pub sender_reuse_txs: usize,
    pub hot_target_txs: usize,
}

struct TxSpec {
    sender_idx: usize,
    nonce: u64,
    to: Address,
    value: U256,
    data: Vec<u8>,
    gas_limit: u64,
}

/// Deterministically decide whether transaction `tx_idx` is contended under `conflict_ratio`.
fn is_contended_tx(tx_idx: usize, block_index: usize, conflict_ratio: f64) -> bool {
    if conflict_ratio <= 0.0 {
        return false;
    }
    if conflict_ratio >= 1.0 {
        return true;
    }
    // Golden-ratio modular hash gives uniform deterministic mixing across the block without RNG state.
    let mixed = (tx_idx as u64)
        .wrapping_add((block_index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
        .wrapping_mul(0x517c_c1b7_2722_0a95);
    let bucket = (mixed >> 48) as f64 / 65536.0;
    bucket < conflict_ratio
}

/// Build and parallel-sign `txs_per_block` valid EIP-1559 transactions for `workload`.
pub fn build_block_transactions(
    workload: WorkloadKind,
    chain_id: u64,
    block_index: usize,
    txs_per_block: usize,
    conflict_ratio: f64,
    accounts: &[BenchAccount],
    nonces: &mut [u64],
) -> Result<(Vec<Transaction>, BlockWorkloadStats)> {
    ensure!(
        accounts.len() == nonces.len() && accounts.len() >= 2,
        "accounts/nonces length mismatch or < 2 accounts"
    );
    ensure!(
        (0.0..=1.0).contains(&conflict_ratio),
        "conflict_ratio must be in [0.0, 1.0], got {conflict_ratio}"
    );

    let n_accounts = accounts.len();
    if conflict_ratio > 0.0
        && matches!(
            workload,
            WorkloadKind::EthTransfers | WorkloadKind::Erc20Transfers
        )
    {
        ensure!(
            n_accounts >= 3,
            "at least 3 accounts are required when conflict_ratio > 0 for {} (to keep the hot treasury separate)",
            workload.as_str()
        );
    }
    // Reserve the final account as a dedicated hot treasury for contended transfer workloads
    // when at least 3 accounts exist so ordinary disjoint transfers never collide with it.
    let treasury_idx = n_accounts - 1;
    let active_accounts = if n_accounts >= 3 {
        n_accounts - 1
    } else {
        n_accounts
    };
    let half = (active_accounts / 2).max(1);
    let receiver_span = (active_accounts - half).max(1);

    let mut specs = Vec::with_capacity(txs_per_block);
    let mut unique_senders = HashSet::with_capacity(txs_per_block.min(half));
    let mut hot_target_txs = 0usize;

    for tx_idx in 0..txs_per_block {
        let sender_idx = tx_idx % half;
        let receiver_idx = half + (tx_idx % receiver_span);
        let nonce = nonces[sender_idx];
        nonces[sender_idx] = nonce
            .checked_add(1)
            .context("sender nonce overflow while generating benchmark transactions")?;
        unique_senders.insert(sender_idx);

        let contended = is_contended_tx(tx_idx, block_index, conflict_ratio);
        if contended {
            hot_target_txs = hot_target_txs.saturating_add(1);
        }

        let spec = match workload {
            WorkloadKind::Sha256 => {
                ensure!(
                    conflict_ratio == 0.0,
                    "sha256 uses a fixed precompile address"
                );
                let mut data = vec![0x42; 416];
                data[..8].copy_from_slice(&(block_index as u64).to_be_bytes());
                data[8..16].copy_from_slice(&(tx_idx as u64).to_be_bytes());
                TxSpec {
                    sender_idx,
                    nonce,
                    to: Address::from_low_u64_be(2),
                    value: U256::zero(),
                    data,
                    gas_limit: workload.max_gas_per_tx(),
                }
            }
            WorkloadKind::EthTransfers => {
                let to = if contended {
                    accounts[treasury_idx].address
                } else {
                    accounts[receiver_idx].address
                };
                TxSpec {
                    sender_idx,
                    nonce,
                    to,
                    value: U256::from(1_000u64 + (tx_idx as u64 % 97)),
                    data: Vec::new(),
                    gas_limit: ETH_TRANSFER_GAS_LIMIT,
                }
            }
            WorkloadKind::Erc20Transfers => {
                let to = if contended {
                    accounts[treasury_idx].address
                } else {
                    accounts[receiver_idx].address
                };
                let amount = 10u64 + (tx_idx as u64 % 100);
                TxSpec {
                    sender_idx,
                    nonce,
                    to: ERC20_ADDR,
                    value: U256::zero(),
                    data: encode_erc20_transfer(to, amount),
                    gas_limit: ERC20_TRANSFER_GAS_LIMIT,
                }
            }
            WorkloadKind::OsakaCold
            | WorkloadKind::OsakaChurn
            | WorkloadKind::OsakaJumpStatic
            | WorkloadKind::OsakaJumpComputed
            | WorkloadKind::OsakaDirty
            | WorkloadKind::OsakaDelegateOnce
            | WorkloadKind::OsakaDelegated
            | WorkloadKind::OsakaCalls
            | WorkloadKind::OsakaNested => {
                ensure!(
                    conflict_ratio == 0.0,
                    "fixed opcode probe requires zero conflict ratio"
                );
                TxSpec {
                    sender_idx,
                    nonce,
                    to: ERC20_ADDR,
                    value: U256::zero(),
                    data: if workload == WorkloadKind::OsakaDelegateOnce {
                        let mut word = vec![0; 32];
                        word[12..].copy_from_slice(delegate_once_addresses(tx_idx).0.as_bytes());
                        word
                    } else {
                        Vec::new()
                    },
                    gas_limit: workload.max_gas_per_tx(),
                }
            }
            WorkloadKind::MixedDefi | WorkloadKind::OsakaMixed => {
                if contended {
                    let pool_id = (tx_idx as u64) % NUM_HOT_POOLS;
                    let amount_in = 1_000_000u64 + ((tx_idx as u64 % 64) * 1_000);
                    TxSpec {
                        sender_idx,
                        nonce,
                        to: DEFI_POOL_ADDR,
                        value: U256::zero(),
                        data: encode_defi_swap(pool_id, amount_in),
                        gas_limit: DEFI_SWAP_GAS_LIMIT,
                    }
                } else if tx_idx % 2 == 0 {
                    let amount = 10u64 + (tx_idx as u64 % 100);
                    TxSpec {
                        sender_idx,
                        nonce,
                        to: ERC20_ADDR,
                        value: U256::zero(),
                        data: encode_erc20_transfer(accounts[receiver_idx].address, amount),
                        gas_limit: ERC20_TRANSFER_GAS_LIMIT,
                    }
                } else {
                    TxSpec {
                        sender_idx,
                        nonce,
                        to: accounts[receiver_idx].address,
                        value: U256::from(1_000u64 + (tx_idx as u64 % 97)),
                        data: Vec::new(),
                        gas_limit: ETH_TRANSFER_GAS_LIMIT,
                    }
                }
            }
        };
        specs.push(spec);
    }

    let txs = specs
        .into_par_iter()
        .map(|spec| {
            accounts[spec.sender_idx].sign_eip1559(
                chain_id,
                spec.nonce,
                spec.to,
                spec.value,
                spec.data,
                spec.gas_limit,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    let unique_sender_count = unique_senders.len();
    Ok((
        txs,
        BlockWorkloadStats {
            unique_senders: unique_sender_count,
            sender_reuse_txs: txs_per_block.saturating_sub(unique_sender_count),
            hot_target_txs,
        },
    ))
}
