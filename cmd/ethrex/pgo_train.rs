//! Self-contained, deterministic PGO training workload (`ethrex pgo-train`).
//!
//! Designed specifically for reproducible 2-pass Rust PGO (`Dockerfile` `PGO=1`) on both
//! `linux/amd64` and `linux/arm64` without external databases or network access.
//!
//! Two-phase execution keeps cold-genesis / `fkv_complete == false` / `SST == 0` samples out
//! of the merged profile:
//!
//! 1. `--phase seed` (run with a discarded `LLVM_PROFILE_FILE`):
//!    - Augments the base Osaka genesis with 8,192+ deterministic accounts, 24,576+ pre-populated
//!      storage slots spread uniformly across all 16 Merkle trie shards, and deterministic EVM
//!      contracts exercising every LEVM TCO opcode handler (including non-fused `JUMP`/`JUMPI`,
//!      all `PUSH0..32`, `DUP1..16`, `SWAP1..16`, `MLOAD` grow, `MCOPY`, `CLZ`, `TLOAD`/`TSTORE`,
//!      `SELFBALANCE`, `EXTCODE*`, `LOG0..4`, `CREATE`/`CREATE2`, multi-hop `Router -> Proxy
//!      (DELEGATECALL) -> Pool (STATICCALL/CALL/REVERT) -> Token`, all 10 precompiles including
//!      BN254 `ecMul`/`ecPairing`, arbitrary-precision `ModExp`, and Osaka `P256VERIFY`, plus
//!      EIP-7702 delegation targets).
//!    - Builds & commits warmup blocks with `commit_threshold = 0`, generates the complete
//!      `FlatKeyValue` tables (`fkv_complete == true`), flushes and compacts all column families
//!      to L6 with forced bottommost compaction (materializing Ribbon-filtered L6 SSTs, BlobDB
//!      `.blob` files, and LZ4 block SSTs), then commits 2 more blocks and flushes to L0 (so L0
//!      Bloom + L6 Ribbon SSTs coexist).
//!    - Checkpoints the seeded DB to a freshly allocated unique temporary directory to pre-build
//!      48 deterministic steady-state Osaka blocks (`pgo_train_blocks.rlp`), leaving the seeded
//!      DB at block 8 with empty memtables and cold `HyperClockCache`.
//!
//! 2. `--phase train` (run with the real `LLVM_PROFILE_FILE` merged into Pass 2):
//!    - Validates the seeded DB identity (`chain_id == 9`, `fkv_complete == true`, tip block 8
//!      matching the first training block's parent hash) and validates every decoded block body.
//!    - Reopens the seeded DB (`FlatStateCache` active, real L0+L6 SSTs).
//!    - Feeds blocks 1..=20 through a real loopback Auth-RPC server (`engine_newPayloadV4`,
//!      `engine_forkchoiceUpdatedV3`, `engine_getPayloadBodiesByHashV1`, `eth_call`, and
//!      deterministic `PrewarmedTrieHandoff` / `PrewarmedTxMap` consumption on alternating blocks).
//!    - Feeds blocks 21..=48 through `add_block_pipeline_bounded_verified` (`commit_threshold = 4`)
//!      exercising steady-state `FlatStateCache`, `WarmedTxs` wave-1/wave-2/fallback + quicksort,
//!      16-shard `MerkleScheduler`, `commit_to_disk`, `DropQueue`, and `io_uring` SST reads.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use clap::ValueEnum;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::{Blockchain, BlockchainOptions, BlockchainType};
use ethrex_common::types::{
    AuthorizationTuple, Block, ChainConfig, EIP1559Transaction, EIP2930Transaction,
    EIP4844Transaction, EIP7702Transaction, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount,
    LegacyTransaction, Transaction, TxKind, Withdrawal, validate_block_body,
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256};
use ethrex_rlp::encode::RLPEncode;
use ethrex_rlp::structs::Encoder;
use ethrex_rpc::pgo_train::{PgoEthCallTarget, run_engine_api_pgo_training};
use ethrex_storage::{
    DB_COMMIT_THRESHOLD, EngineType, FlatStateCacheBudget, Store, StoreConfig,
    verify_pgo_seed_db_read_only,
};
use secp256k1::{Message, Secp256k1, SecretKey};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::initializers::{init_blockchain, regenerate_head_state};
use crate::utils::read_chain_file;

const PGO_CHAIN_ID: u64 = 9;
const BASE_TIMESTAMP: u64 = 1_750_000_000;
const BLOCK_GAS_LIMIT: u64 = 60_000_000;

const WARMUP_L6_BLOCKS: u64 = 6;
const WARMUP_L0_BLOCKS: u64 = 2;
const SEED_TIP_NUMBER: u64 = WARMUP_L6_BLOCKS + WARMUP_L0_BLOCKS;
const TRAIN_BLOCK_COUNT: u64 = 12;
const ENGINE_API_TRAIN_BLOCKS: usize = 2;

const CHAIN_SEED_L6_BLOCKS: usize = 4;
const CHAIN_SEED_L0_BLOCKS: usize = 2;
const CHAIN_SEED_TIP_COUNT: usize = CHAIN_SEED_L6_BLOCKS + CHAIN_SEED_L0_BLOCKS;
const CHAIN_ENGINE_API_BLOCKS: usize = 4;

const SENDER_COUNT: usize = 128;
const EXTRA_ACCOUNT_COUNT: usize = 8_192;
const SHARD_CONTRACT_COUNT: usize = 64;
const SHARD_SLOTS_PER_CONTRACT: usize = 256;
const TOKEN_INIT_SLOTS: usize = 4_096;
const POOL_INIT_SLOTS: usize = 2_048;
const MATRIX_INIT_SLOTS: usize = 2_048;

const TRAIN_BLOCKS_FILE: &str = "pgo_train_blocks.rlp";
const SEED_META_FILE: &str = "pgo_seed_meta.json";
const SEED_LOCK_FILE: &str = ".pgo_seed_owner";
const SEED_META_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct PgoSeedMeta {
    version: u32,
    chain_id: u64,
    seed_tip_number: u64,
    seed_tip_hash: H256,
    final_block_hash: H256,
    #[serde(default)]
    chain_fixture_digest: Option<H256>,
    chain_config: ChainConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PgoTrainPhase {
    Seed,
    Train,
    All,
}

fn addr(low: u64) -> Address {
    let mut b = [0u8; 20];
    b[0] = 0x20;
    b[12..20].copy_from_slice(&low.to_be_bytes());
    Address::from_slice(&b)
}

fn addr_opcode_matrix() -> Address {
    addr(0x1001)
}
fn addr_token() -> Address {
    addr(0x1002)
}
fn addr_pool() -> Address {
    addr(0x1003)
}
fn addr_proxy() -> Address {
    addr(0x1004)
}
fn addr_router() -> Address {
    addr(0x1005)
}
fn addr_reverter() -> Address {
    addr(0x1006)
}
fn addr_factory() -> Address {
    addr(0x1007)
}
fn addr_precompiles() -> Address {
    addr(0x1008)
}
fn addr_delegate_target() -> Address {
    addr(0x1009)
}
fn addr_storage_shard(idx: usize) -> Address {
    addr(0x2000 + idx as u64)
}

fn sender_key(idx: usize) -> SecretKey {
    let mut preimage = [0u8; 24];
    preimage[..16].copy_from_slice(b"ethrex-pgo-sk-v1");
    preimage[16..24].copy_from_slice(&(idx as u64).to_be_bytes());
    let hash = keccak(preimage);
    SecretKey::from_byte_array(&hash.0).expect("deterministic keccak output is valid secp256k1 key")
}

fn address_from_key(secp: &Secp256k1<secp256k1::All>, key: &SecretKey) -> Address {
    let pubkey = key.public_key(secp).serialize_uncompressed();
    let hash = keccak(&pubkey[1..65]);
    Address::from_slice(&hash.0[12..32])
}

fn recipient_address(idx: usize) -> Address {
    let mut preimage = [0u8; 24];
    preimage[..16].copy_from_slice(b"ethrex-pgo-rc-v1");
    preimage[16..24].copy_from_slice(&(idx as u64).to_be_bytes());
    let hash = keccak(preimage);
    Address::from_slice(&hash.0[12..32])
}

// ---------------------------------------------------------------------------
// Minimal EVM bytecode assembler with automatic 2-byte label patching
// ---------------------------------------------------------------------------

struct EvmBuilder {
    code: Vec<u8>,
    labels: HashMap<&'static str, usize>,
    fixups: Vec<(usize, &'static str)>,
}

impl EvmBuilder {
    fn new() -> Self {
        Self {
            code: Vec::with_capacity(1024),
            labels: HashMap::new(),
            fixups: Vec::new(),
        }
    }

    fn op(&mut self, opcode: u8) -> &mut Self {
        self.code.push(opcode);
        self
    }

    fn ops(&mut self, opcodes: &[u8]) -> &mut Self {
        self.code.extend_from_slice(opcodes);
        self
    }

    fn push0(&mut self) -> &mut Self {
        self.op(0x5f)
    }

    fn push1(&mut self, v: u8) -> &mut Self {
        self.ops(&[0x60, v])
    }

    fn push2(&mut self, v: u16) -> &mut Self {
        let b = v.to_be_bytes();
        self.ops(&[0x61, b[0], b[1]])
    }

    fn push_bytes(&mut self, data: &[u8]) -> &mut Self {
        assert!(!data.is_empty() && data.len() <= 32);
        self.code.push(0x5f + data.len() as u8);
        self.code.extend_from_slice(data);
        self
    }

    fn push_u64(&mut self, v: u64) -> &mut Self {
        if v == 0 {
            return self.push0();
        }
        let be = v.to_be_bytes();
        let first = be.iter().position(|&x| x != 0).unwrap_or(7);
        self.push_bytes(&be[first..])
    }

    fn push_addr(&mut self, a: Address) -> &mut Self {
        self.push_bytes(a.as_bytes())
    }

    fn push_label(&mut self, name: &'static str) -> &mut Self {
        self.code.push(0x61); // PUSH2
        let pos = self.code.len();
        self.code.extend_from_slice(&[0, 0]);
        self.fixups.push((pos, name));
        self
    }

    fn label(&mut self, name: &'static str) -> &mut Self {
        let pos = self.code.len();
        self.labels.insert(name, pos);
        self.op(0x5b) // JUMPDEST
    }

    fn mstore_bytes(&mut self, mut offset: usize, bytes: &[u8]) -> &mut Self {
        for chunk in bytes.chunks(32) {
            let mut word = [0u8; 32];
            word[..chunk.len()].copy_from_slice(chunk);
            self.push_bytes(&word);
            self.push_u64(offset as u64);
            self.op(0x52); // MSTORE
            offset += 32;
        }
        self
    }

    fn finish(mut self) -> Bytes {
        for (pos, name) in self.fixups {
            let target = *self
                .labels
                .get(name)
                .unwrap_or_else(|| panic!("undefined EVM label {name}"));
            let target_u16 = u16::try_from(target).expect("EVM bytecode fits in u16");
            let be = target_u16.to_be_bytes();
            self.code[pos] = be[0];
            self.code[pos + 1] = be[1];
        }
        Bytes::from(self.code)
    }
}

/// Builds the full-opcode matrix contract.
///
/// Exercises:
/// - `MLOAD` before any `MSTORE` (`op_mload_grow`), `MSTORE8_GROW`, `MSTORE_GROW`, `MSTORE`, `MLOAD`, `MCOPY`
/// - Every `PUSH0..PUSH32` (all 33 push sizes)
/// - Every `DUP1..DUP16` and every `SWAP1..SWAP16`
/// - Non-fused computed `JUMP` (`op_jump<0/1/2>`) and non-fused computed `JUMPI` taken & untaken (`op_jumpi<0/1/2>`)
/// - Fused `PUSH2+JUMP`, `PUSH2+JUMPI`, `EQ+PUSH2+JUMPI`, `ISZERO+PUSH2+JUMPI`
/// - Every ALU, bitwise, shift, comparison, and `CLZ` opcode
/// - Env/block/extcode opcodes (`SELFBALANCE`, `EXTCODESIZE`, `EXTCODEHASH`, `EXTCODECOPY`, `BLOCKHASH`, `BLOBHASH`, `BLOBBASEFEE`, `CALLDATALOAD` in-bounds & OOB, `CALLDATACOPY`, `CODECOPY`, `KECCAK256`, `PC`, `GAS`, `MSIZE`, `TLOAD`/`TSTORE`, `LOG0..4`)
/// - 40-slot `SLOAD` + `SSTORE` loop parameterized by `CALLDATALOAD(0)` so `WarmedTx` & `FlatStateCache` hit quicksort + `BTreeMap` internal splits
fn build_opcode_matrix_code() -> Bytes {
    let mut b = EvmBuilder::new();

    // 1. Trigger `op_mload_grow` BEFORE any MSTORE (memory size starts at 0).
    b.push2(0x0200).op(0x51).op(0x50); // MLOAD(0x200); POP
    // Trigger `op_mstore8_grow`, `op_mstore8`, `op_mstore_grow`, `op_mstore`, `op_mload`, `op_mcopy`.
    b.push1(0xab).push2(0x0400).op(0x53); // MSTORE8(0x400, 0xab) -> grow
    b.push1(0xcd).push1(0x10).op(0x53); // MSTORE8(0x10, 0xcd) -> inline
    b.push1(0x42).push2(0x0600).op(0x52); // MSTORE(0x600, 0x42) -> grow
    b.push1(0x77).push1(0x20).op(0x52); // MSTORE(0x20, 0x77) -> inline
    b.push1(0x20).op(0x51).op(0x50); // MLOAD(0x20) -> inline; POP
    b.push1(32).push1(0x20).push1(0x40).op(0x5e); // MCOPY(0x40, 0x20, 32) -> inline
    b.push1(64).push1(0x20).push2(0x1200).op(0x5e); // MCOPY(0x1200, 0x20, 64) -> grow (OpMCopyHandler + Memory::copy_within)

    // 2. Every PUSH0..PUSH32 (all 33 widths -> covers every `op_push<N>`).
    b.push0(); // accumulator
    for width in 1..=32usize {
        let mut imm = vec![0u8; width];
        for (i, byte) in imm.iter_mut().enumerate() {
            *byte = ((width * 7 + i * 13 + 1) & 0xff) as u8;
        }
        b.push_bytes(&imm);
        b.op(0x18); // XOR into accumulator
    }

    // 3. Every DUP1..DUP16 and every SWAP1..SWAP16.
    // Push 16 additional items so stack has 17 items (acc + 16 items).
    for i in 1..=16u8 {
        b.push1(i.wrapping_mul(11).wrapping_add(3));
    }
    for dup in 0..16u8 {
        b.op(0x80 + dup); // DUP1..DUP16
        b.op(0x01); // ADD into top item
    }
    for swp in 0..16u8 {
        b.op(0x90 + swp); // SWAP1..SWAP16
    }
    // Fold all 16 extra items back into accumulator.
    for _ in 0..16 {
        b.op(0x18); // XOR
    }
    // Stack: [acc]

    // 4. Full ALU / bitwise / shift / comparison / CLZ.
    b.push1(0x5a).push1(0x23).op(0x01); // ADD
    b.push1(0x11).op(0x03); // SUB
    b.push1(0x07).op(0x02); // MUL
    b.push1(0x05).op(0x81).op(0x04).op(0x18); // DIV
    b.push1(0x03).op(0x81).op(0x05).op(0x18); // SDIV
    b.push1(0x13).op(0x81).op(0x06).op(0x18); // MOD
    b.push1(0x11).op(0x81).op(0x07).op(0x18); // SMOD
    b.push1(97).push1(19).op(0x82).op(0x08).op(0x18); // ADDMOD
    b.push1(97).push1(23).op(0x82).op(0x09).op(0x18); // MULMOD
    b.push1(5).push1(3).op(0x0a).op(0x18); // EXP (general)
    b.push1(128).push1(2).op(0x0a).op(0x18); // EXP (power-of-2 base -> U256::shl fastpath)
    b.push1(0x80).push0().op(0x0b).op(0x18); // SIGNEXTEND (byte 0)
    b.push2(0x8000).push1(1).op(0x0b).op(0x18); // SIGNEXTEND (byte 1 -> U256::shl)
    b.push1(9).op(0x81).op(0x10).op(0x18); // LT
    b.push1(9).op(0x81).op(0x11).op(0x18); // GT
    b.push1(9).op(0x81).op(0x12).op(0x18); // SLT
    b.push1(9).op(0x81).op(0x13).op(0x18); // SGT
    b.push1(0).op(0x81).op(0x14).op(0x18); // EQ
    b.op(0x80).op(0x15).op(0x18); // ISZERO
    b.push2(0x0fff).op(0x16); // AND
    b.push1(0x55).op(0x17); // OR
    b.op(0x19).op(0x19); // NOT; NOT
    b.op(0x80).push1(31).op(0x1a).op(0x18); // BYTE
    b.op(0x80).push1(4).op(0x1b).op(0x18); // SHL
    b.op(0x80).push1(2).op(0x1c).op(0x18); // SHR
    b.op(0x80).push1(2).op(0x1d).op(0x18); // SAR
    b.op(0x80).op(0x1e).op(0x18); // CLZ (Osaka EIP-7939)

    // 5. Env / Block / EXTCODE* / Copy / Keccak / TLOAD-TSTORE / LOG0..4.
    b.op(0x30).op(0x18); // ADDRESS
    b.op(0x32).op(0x18); // ORIGIN
    b.op(0x33).op(0x18); // CALLER
    b.op(0x34).op(0x18); // CALLVALUE
    b.push0().op(0x35).op(0x18); // CALLDATALOAD(0)
    b.push2(0x0100).op(0x35).op(0x18); // CALLDATALOAD(0x100) OOB
    b.op(0x36).op(0x18); // CALLDATASIZE
    b.push1(32).push0().push1(0x80).op(0x37); // CALLDATACOPY
    b.op(0x38).op(0x18); // CODESIZE
    b.push1(32).push0().push1(0xa0).op(0x39); // CODECOPY
    b.op(0x3a).op(0x18); // GASPRICE
    b.push_addr(addr_token()).op(0x3b).op(0x18); // EXTCODESIZE -> get_code_metadata
    b.push1(32)
        .push0()
        .push1(0xc0)
        .push_addr(addr_token())
        .op(0x3c); // EXTCODECOPY
    b.push_addr(addr_token()).op(0x3f).op(0x18); // EXTCODEHASH
    b.op(0x33).op(0x31).op(0x18); // BALANCE(CALLER)
    b.op(0x47).op(0x18); // SELFBALANCE
    b.push1(1).op(0x43).op(0x03).op(0x40).op(0x18); // BLOCKHASH(NUMBER - 1)
    b.op(0x41).op(0x18); // COINBASE
    b.op(0x42).op(0x18); // TIMESTAMP
    b.op(0x44).op(0x18); // PREVRANDAO
    b.op(0x45).op(0x18); // GASLIMIT
    b.op(0x46).op(0x18); // CHAINID
    b.op(0x48).op(0x18); // BASEFEE
    b.push0().op(0x49).op(0x18); // BLOBHASH(0)
    b.op(0x4a).op(0x18); // BLOBBASEFEE
    b.op(0x58).op(0x18); // PC
    b.op(0x59).op(0x18); // MSIZE
    b.op(0x5a).op(0x18); // GAS
    b.push1(64).push1(0x80).op(0x20).op(0x18); // KECCAK256(0x80, 64)
    b.op(0x80).push1(1).op(0x5d); // TSTORE(1, acc)
    b.push1(1).op(0x5c).op(0x18); // TLOAD(1)
    // LOG0..LOG4
    b.push1(32).push1(0x20).op(0xa0); // LOG0
    b.push1(0x11).push1(32).push1(0x20).op(0xa1); // LOG1
    b.push1(0x22).push1(0x11).push1(32).push1(0x20).op(0xa2); // LOG2
    b.push1(0x33)
        .push1(0x22)
        .push1(0x11)
        .push1(32)
        .push1(0x20)
        .op(0xa3); // LOG3
    b.push1(0x44)
        .push1(0x33)
        .push1(0x22)
        .push1(0x11)
        .push1(32)
        .push1(0x20)
        .op(0xa4); // LOG4

    // 6. Non-fused computed JUMP & JUMPI (taken & untaken) + fused jump variants.
    // Loop 6 iterations:
    b.push1(6); // stack: [acc, counter]
    b.label("jump_loop");
    // Non-fused computed JUMP: PUSH2 target; PUSH0; ADD; JUMP -> breaks PUSH2+JUMP fusion!
    b.push_label("after_dyn_jump").push0().op(0x01).op(0x56);
    b.label("after_dyn_jump");
    // Non-fused computed JUMPI (taken): PUSH1 1; PUSH2 target; PUSH0; ADD; JUMPI
    b.push1(1)
        .push_label("after_dyn_jumpi_taken")
        .push0()
        .op(0x01)
        .op(0x57);
    b.label("after_dyn_jumpi_taken");
    // Non-fused computed JUMPI (untaken): PUSH0; PUSH2 target; PUSH0; ADD; JUMPI
    b.push0().push_label("jump_loop").push0().op(0x01).op(0x57);
    // Fused PUSH2 + JUMP
    b.push_label("after_fused_jump").op(0x56);
    b.label("after_fused_jump");
    // Decrement counter and test with fused ISZERO + PUSH2 + JUMPI & EQ + PUSH2 + JUMPI
    b.push1(1).op(0x90).op(0x03); // counter = counter - 1
    b.op(0x80)
        .push0()
        .op(0x14)
        .push_label("jump_loop_done")
        .op(0x57); // EQ + PUSH2 + JUMPI
    b.op(0x80).op(0x15).push_label("jump_loop_done").op(0x57); // ISZERO + PUSH2 + JUMPI
    b.push_label("jump_loop").op(0x56);
    b.label("jump_loop_done");
    b.op(0x50); // pop counter; stack: [acc]

    // 7. Heavy multi-slot SLOAD + SSTORE loop (up to 144 distinct slots -> triggers median3_rec
    // and quicksort in WarmedTx::compile_reads, WarmedTx::capture_with_cancel,
    // FlatStateCache::apply_slots, apply_storage_slots, and BTreeMap InternalNode splits).
    // Calldata layout:
    //   [0..32]:  slot_base
    //   [32..64]: mode (0 = write non-zero, 1 = read-only for eth_call, 2 = delete every 2nd slot -> Trie remove!)
    //   [64..96]: slot_count (default 48 when 0)
    b.push0().op(0x35); // slot_base
    b.push1(64).op(0x35); // raw count
    b.op(0x80).push_label("have_count").op(0x57);
    b.op(0x50).push1(48); // default 48
    b.label("have_count");
    // stack: [acc, slot_base, rem]
    b.label("slot_loop");
    b.op(0x80).op(0x15).push_label("slot_done").op(0x57);
    // slot = (slot_base + rem) & 0x7ff (2048 pre-populated SST slots)
    b.op(0x81).op(0x81).op(0x01).push2(0x07ff).op(0x16); // stack: [acc, base, rem, slot]
    b.op(0x80).op(0x54); // val = SLOAD(slot); stack: [acc, base, rem, slot, val]
    b.push1(1).op(0x01); // val + 1
    // Check mode at calldata[32]: 1 => read-only (skip SSTORE), 2 => zero out odd `rem` slots
    b.push1(32).op(0x35); // mode; stack: [acc, base, rem, slot, val+1, mode]
    b.op(0x80)
        .push1(1)
        .op(0x14)
        .push_label("skip_sstore")
        .op(0x57);
    b.push1(2).op(0x14).push_label("maybe_zero").op(0x57);
    b.push_label("do_sstore").op(0x56);
    b.label("maybe_zero");
    // If (rem & 1) == 1, replace val+1 with 0 so SSTORE deletes the slot from the storage trie!
    b.op(0x82)
        .push1(1)
        .op(0x16)
        .op(0x15)
        .push_label("do_sstore")
        .op(0x57);
    b.op(0x50).push0();
    b.label("do_sstore");
    b.op(0x81).op(0x55); // SSTORE(slot, val_to_write)
    b.op(0x50); // pop remaining slot
    b.push_label("slot_next").op(0x56);
    b.label("skip_sstore");
    b.op(0x50).op(0x50).op(0x50); // pop mode, val+1, slot
    b.label("slot_next");
    // rem = rem - 1
    b.push1(1).op(0x90).op(0x03);
    b.push_label("slot_loop").op(0x56);
    b.label("slot_done");
    b.op(0x50).op(0x50); // pop rem, base; stack: [acc]

    b.push0().op(0x52); // MSTORE(0, acc)
    b.push1(32).push0().op(0xf3); // RETURN(0, 32)
    b.finish()
}

/// Token contract: reads & updates 4 storage slots (from 4,096 pre-populated SST slots)
/// or read-only when calldata[32] != 0 (for STATICCALL). Emits LOG3 when mutating.
fn build_token_code() -> Bytes {
    let mut b = EvmBuilder::new();
    // base = CALLDATALOAD(0)
    b.push0().op(0x35);
    b.push1(32).op(0x35); // readonly flag
    b.push_label("readonly").op(0x57);

    // Mutate 4 slots: base, base+1, base+2, base+3 (mod 4096)
    for delta in 0..4u8 {
        b.op(0x80).push1(delta).op(0x01).push2(0x0fff).op(0x16); // slot
        b.op(0x80).op(0x54).push1(1).op(0x01); // val + 1
        b.op(0x90).op(0x55); // SWAP1 -> [slot, val+1]; SSTORE(slot, val+1)
    }
    b.push0().op(0x52); // MSTORE(0, base)
    b.op(0x33).op(0x30).push1(0xdd).push1(32).push0().op(0xa3); // LOG3
    b.push1(32).push0().op(0xf3);

    b.label("readonly");
    b.push2(0x0fff).op(0x16).op(0x54); // SLOAD(base & 0xfff)
    b.push0().op(0x52);
    b.push1(32).push0().op(0xf3);
    b.finish()
}

/// Reverter contract: warms 4 cold addresses, emits a LOG1, mutates a storage slot, and
/// immediately REVERTs (exercises Substate journal rollback, `undo_value_transfer`,
/// `Log::drop_glue`, and `RawTable<H160>::remove_entry`).
fn build_reverter_code() -> Bytes {
    let mut b = EvmBuilder::new();
    for i in 0..4u64 {
        b.push_addr(addr(0x9900 + i)).op(0x31).op(0x50); // BALANCE(cold); POP
    }
    b.push1(0x99).push0().op(0x55); // SSTORE(0, 0x99)
    b.push1(0xee).push0().op(0x52); // MSTORE(0, 0xee)
    b.push1(0xaa).push1(32).push0().op(0xa1); // LOG1 (dropped on revert)
    b.push1(32).push0().op(0xfd); // REVERT(0, 32)
    b.finish()
}

/// Pool contract (called via DELEGATECALL from Proxy):
/// - EXTCODESIZE(Token)
/// - TSTORE/TLOAD reentrancy lock
/// - STATICCALL -> Token (read-only)
/// - CALL -> Token (mutating)
/// - CALL -> Reverter (inner revert rollback)
/// - Updates 8 pool storage slots (mod 2048) + LOG3 + RETURNDATACOPY + RETURN
fn build_pool_code() -> Bytes {
    let mut b = EvmBuilder::new();
    b.push0().op(0x35); // seed
    b.push_addr(addr_token()).op(0x3b).op(0x50); // EXTCODESIZE(Token); POP
    b.push1(1).push1(0x7f).op(0x5d); // TSTORE(0x7f, 1)

    // Prepare calldata at 0x00..0x40: [seed, 1] for STATICCALL to Token
    b.op(0x80).push0().op(0x52);
    b.push1(1).push1(32).op(0x52);
    b.push1(32)
        .push1(0x80)
        .push1(64)
        .push0()
        .push_addr(addr_token())
        .op(0x5a)
        .op(0xfa)
        .op(0x50); // STATICCALL; POP
    b.op(0x3d).push0().push1(0xa0).op(0x3e); // RETURNDATACOPY

    // Prepare calldata at 0x00..0x40: [seed, 0] for mutating CALL to Token
    b.push0().push1(32).op(0x52);
    b.push1(32)
        .push1(0x80)
        .push1(64)
        .push0()
        .push0()
        .push_addr(addr_token())
        .op(0x5a)
        .op(0xf1)
        .op(0x50); // CALL; POP

    // Inner REVERT call with non-zero value (1 wei) to Reverter (tests substate journal revert
    // + `undo_value_transfer` + `Log::drop_glue` + `RawTable<H160>::remove_entry`).
    b.push1(32)
        .push1(0x80)
        .push0()
        .push0()
        .push1(1)
        .push_addr(addr_reverter())
        .push_u64(60_000)
        .op(0xf1)
        .op(0x50); // CALL -> reverts; POP

    // Update 8 storage slots on current context (Proxy's storage when DELEGATECALLed)
    for delta in 0..8u8 {
        b.op(0x80).push1(delta).op(0x01).push2(0x07ff).op(0x16); // slot
        b.op(0x80).op(0x54).push1(1).op(0x01); // val + 1
        b.op(0x90).op(0x55); // SSTORE(slot, val+1)
    }

    b.push1(0x7f).op(0x5c).op(0x50); // TLOAD(0x7f); POP
    b.push0().push1(0x7f).op(0x5d); // TSTORE(0x7f, 0)
    b.push0().op(0x52); // MSTORE(0, seed)
    b.op(0x33).op(0x30).push1(0xcc).push1(32).push0().op(0xa3); // LOG3
    b.push1(32).push0().op(0xf3);
    b.finish()
}

/// Proxy contract: forwards calldata via DELEGATECALL to Pool and returns output.
fn build_proxy_code() -> Bytes {
    let mut b = EvmBuilder::new();
    b.op(0x36).push0().push0().op(0x37); // CALLDATACOPY(0, 0, CALLDATASIZE)
    b.push0()
        .push0()
        .op(0x36)
        .push0()
        .push_addr(addr_pool())
        .op(0x5a)
        .op(0xf4); // DELEGATECALL
    b.op(0x3d).push0().push0().op(0x3e); // RETURNDATACOPY(0, 0, RETURNDATASIZE)
    b.push_label("ok").op(0x57);
    b.op(0x3d).push0().op(0xfd); // REVERT
    b.label("ok");
    b.op(0x3d).push0().op(0xf3); // RETURN
    b.finish()
}

/// Router contract: optional depth-5 self-recursion (growing `Vec<CallFrame>` past default
/// capacity), then 2 hops through Proxy -> Pool -> Token plus a Token update.
fn build_router_code() -> Bytes {
    let mut b = EvmBuilder::new();
    // If calldata[32] > 0, recurse with depth - 1 (exercises CallFrame Vec growth & drop).
    b.push1(32).op(0x35); // depth
    b.op(0x80).op(0x15).push_label("no_recurse").op(0x57);
    b.push1(1).op(0x90).op(0x03); // depth - 1
    b.push0().op(0x35).push0().op(0x52); // MSTORE(0, seed)
    b.push1(32).op(0x52); // MSTORE(32, depth - 1)
    b.push1(32)
        .push1(0x40)
        .push1(64)
        .push0()
        .push0()
        .op(0x30) // ADDRESS (self)
        .op(0x5a)
        .op(0xf1)
        .op(0x50);
    b.push1(32).push1(0x40).op(0xf3);

    b.label("no_recurse");
    b.op(0x50); // pop 0 depth
    b.push0().op(0x35); // seed
    b.op(0x80).push0().op(0x52);
    // Hop 1: CALL Proxy(seed)
    b.push1(32)
        .push1(0x40)
        .push1(32)
        .push0()
        .push0()
        .push_addr(addr_proxy())
        .op(0x5a)
        .op(0xf1)
        .op(0x50);
    // Hop 2: CALL Proxy(seed + 17)
    b.op(0x80).push1(17).op(0x01).push0().op(0x52);
    b.push1(32)
        .push1(0x40)
        .push1(32)
        .push0()
        .push0()
        .push_addr(addr_proxy())
        .op(0x5a)
        .op(0xf1)
        .op(0x50);
    // Hop 3: CALL Token(seed + 33)
    b.op(0x80).push1(33).op(0x01).push0().op(0x52);
    b.push0().push1(32).op(0x52);
    b.push1(32)
        .push1(0x40)
        .push1(64)
        .push0()
        .push0()
        .push_addr(addr_token())
        .op(0x5a)
        .op(0xf1)
        .op(0x50);
    b.op(0x50); // pop seed
    b.push1(32).push1(0x40).op(0xf3);
    b.finish()
}

/// StorageShard contract: embeds a unique shard tag (so every shard contract has a distinct
/// `code_hash` in RocksDB BlobDB `ACCOUNT_CODES`, exercising `Store::get_account_codes_batch_inner`),
/// reads & updates 8 slots (mod 256), and clears 2 slots when calldata[32] != 0.
fn build_storage_shard_code(shard_idx: usize) -> Bytes {
    let mut b = EvmBuilder::new();
    // Unique bytecode prefix per shard (also pads >32 bytes so RocksDB BlobDB stores each in `.blob`).
    b.push2(0xa000 + shard_idx as u16).op(0x50);
    b.push0().op(0x35); // seed
    b.push1(32).op(0x35); // delete flag; stack: [seed, del_flag]
    for delta in 0..8u8 {
        b.op(0x81).push1(delta).op(0x01).push1(0xff).op(0x16); // slot & 255; stack: [seed, del, slot]
        b.op(0x80).op(0x54).push1(1).op(0x01); // val + 1; stack: [seed, del, slot, val+1]
        if delta >= 6 {
            // If del_flag != 0, write 0 to exercise storage trie deletion
            b.op(0x82)
                .op(0x15)
                .push_label(if delta == 6 { "keep6" } else { "keep7" })
                .op(0x57);
            b.op(0x50).push0();
            b.label(if delta == 6 { "keep6" } else { "keep7" });
        }
        b.op(0x90).op(0x55); // SSTORE(slot, val) -> [seed, del]
    }
    b.op(0x50); // pop del_flag
    b.push0().op(0x52);
    b.push1(32).push0().op(0xf3);
    b.finish()
}

/// DelegateTarget contract for EIP-7702 delegated EOAs.
fn build_delegate_target_code() -> Bytes {
    let mut b = EvmBuilder::new();
    b.push0().op(0x35); // seed
    for delta in 0..4u8 {
        b.op(0x80).push1(delta).op(0x01).push1(0x3f).op(0x16);
        b.op(0x80).op(0x54).push1(1).op(0x01);
        b.op(0x90).op(0x55);
    }
    b.push0().op(0x52);
    b.op(0x30).push1(32).push0().op(0xa1); // LOG1
    b.push1(32).push0().op(0xf3);
    b.finish()
}

/// Factory contract: deploys child contracts via `CREATE` and `CREATE2` (materializing
/// bytecodes larger than 32 bytes into RocksDB BlobDB `ACCOUNT_CODES` + `ACCOUNT_CODE_METADATA`),
/// then calls and checks `EXTCODESIZE` on the newly deployed contract.
fn build_factory_code() -> Bytes {
    // Child runtime: 36 bytes (>32 bytes so RocksDB BlobDB stores it in a `.blob` file!).
    // Runtime returns 32 bytes: PUSH1 0x42 PUSH0 MSTORE PUSH1 32 PUSH0 RETURN + NOPs.
    let mut child_runtime = vec![0x60, 0x42, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3];
    child_runtime.resize(36, 0x5b); // pad with JUMPDEST to 36 bytes

    // Initcode: CODECOPY(0, init_len, 36); RETURN(0, 36)
    let mut init = Vec::new();
    // PUSH1 36 (size), PUSH1 10 (offset), PUSH0 (dest), CODECOPY, PUSH1 36, PUSH0, RETURN
    init.extend_from_slice(&[0x60, 36, 0x60, 10, 0x5f, 0x39, 0x60, 36, 0x5f, 0xf3]);
    assert_eq!(init.len(), 10);
    init.extend_from_slice(&child_runtime);

    let mut b = EvmBuilder::new();
    b.mstore_bytes(0, &init);
    // CREATE(0, 0, init.len())
    b.push_u64(init.len() as u64).push0().push0().op(0xf0);
    b.op(0x80).op(0x3b).op(0x50); // EXTCODESIZE(child1); POP
    b.op(0x50);
    // CREATE2(0, 0, init.len(), CALLDATALOAD(0))
    b.push0()
        .op(0x35)
        .push_u64(init.len() as u64)
        .push0()
        .push0()
        .op(0xf5);
    b.op(0x80).op(0x3b).op(0x50); // EXTCODESIZE(child2); POP
    // Also CREATE a same-tx SELFDESTRUCT contract (initcode: CALLER SELFDESTRUCT = 0x33 0xff)
    // to exercise `OpSelfDestructHandler` under Cancun/Osaka semantics.
    b.push_bytes(&[0x33, 0xff]).push1(0x80).op(0x52); // MSTORE(0x80, 0x00..33ff)
    b.push1(2).push1(0x9e).push0().op(0xf0).op(0x50); // CREATE(0, 0x9e, 2); POP
    b.push0().op(0x52);
    b.push1(32).push0().op(0xf3);
    b.finish()
}

/// PrecompileSuite contract: invokes all 10 mainnet-hot precompiles with valid inputs:
/// `ecrecover` (0x01), `sha256` (0x02), `ripemd160` (0x03), `identity` (0x04),
/// `modexp` small + large arbitrary-precision (0x05), `ecAdd` (0x06), `ecMul` (0x07),
/// `ecPairing` (0x08), `blake2f` (0x09), and Osaka `p256verify` (0x100).
fn build_precompile_suite_code(secp: &Secp256k1<secp256k1::All>) -> Bytes {
    let mut b = EvmBuilder::new();

    // Helper: emit STATICCALL(gas, precompile_addr, 0, input_len, 0x200, ret_len)
    let call_precompile = |b: &mut EvmBuilder, addr_u64: u64, input: &[u8], ret_len: u64| {
        b.mstore_bytes(0, input);
        b.push_u64(ret_len)
            .push2(0x0200)
            .push_u64(input.len() as u64)
            .push0()
            .push_u64(addr_u64)
            .op(0x5a)
            .op(0xfa)
            .op(0x50);
    };

    // 0x01: ecrecover with a valid deterministic secp256k1 signature
    let msg_hash = keccak(b"ethrex-pgo-ecrecover-msg");
    let sk = sender_key(0);
    let sig = secp.sign_ecdsa_recoverable(&Message::from_digest(msg_hash.0), &sk);
    let (rec_id, compact) = sig.serialize_compact();
    let mut ecrecover_in = [0u8; 128];
    ecrecover_in[0..32].copy_from_slice(&msg_hash.0);
    ecrecover_in[63] = 27 + i32::from(rec_id) as u8;
    ecrecover_in[64..96].copy_from_slice(&compact[0..32]);
    ecrecover_in[96..128].copy_from_slice(&compact[32..64]);
    call_precompile(&mut b, 0x01, &ecrecover_in, 32);

    // 0x02: sha256, 0x03: ripemd160, 0x04: identity
    let data64 = [0x5au8; 64];
    call_precompile(&mut b, 0x02, &data64, 32);
    call_precompile(&mut b, 0x03, &data64, 32);
    call_precompile(&mut b, 0x04, &data64, 64);

    // 0x05: modexp (small 32-byte)
    let mut modexp_small = vec![0u8; 96 + 96];
    modexp_small[31] = 32; // base_len
    modexp_small[63] = 32; // exp_len
    modexp_small[95] = 32; // mod_len
    modexp_small[96 + 31] = 5; // base = 5
    modexp_small[128 + 29..128 + 32].copy_from_slice(&[0x01, 0x00, 0x01]); // exp = 65537
    modexp_small[160..192].fill(0xff);
    modexp_small[160] = 0x7f;
    modexp_small[191] = 0xed; // mod = 2^255 - 19
    call_precompile(&mut b, 0x05, &modexp_small, 32);

    // 0x05: modexp (40-byte modulus with small exponent -> exercises `modexp_arbitrary_precision`
    // without distorting PGO hotness thresholds with millions of synthetic bigint loop iterations)
    let mut modexp_big = vec![0u8; 96 + 40 + 1 + 40];
    modexp_big[31] = 40; // base_len (> 32 -> arbitrary-precision path)
    modexp_big[63] = 1; // exp_len
    modexp_big[95] = 40; // mod_len
    for (i, byte) in modexp_big[96..96 + 40].iter_mut().enumerate() {
        *byte = (i as u8).wrapping_mul(17).wrapping_add(3);
    }
    modexp_big[96 + 40] = 5; // exp = 5
    modexp_big[96 + 41..96 + 81].fill(0xab);
    modexp_big[96 + 41] = 0x7f;
    modexp_big[96 + 80] |= 1; // odd modulus
    call_precompile(&mut b, 0x05, &modexp_big, 40);

    // 0x06: BN254 ecAdd: (1, 2) + (1, 2)
    let mut ecadd = [0u8; 128];
    ecadd[31] = 1;
    ecadd[63] = 2;
    ecadd[95] = 1;
    ecadd[127] = 2;
    call_precompile(&mut b, 0x06, &ecadd, 64);

    // 0x07: BN254 ecMul: (1, 2) * scalar -> exercises `bn254::mul_double_and_add`
    let mut ecmul = [0u8; 96];
    ecmul[31] = 1;
    ecmul[63] = 2;
    ecmul[64..96].copy_from_slice(&[
        0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
        0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd,
        0xef, 0x01,
    ]);
    call_precompile(&mut b, 0x07, &ecmul, 64);

    // 0x08: BN254 ecPairing: e(G1, G2) * e(-G1, G2) == 1
    let g1_neg_y: [u8; 32] = [
        0x30, 0x64, 0x4e, 0x72, 0xe1, 0x31, 0xa0, 0x29, 0xb8, 0x50, 0x45, 0xb6, 0x81, 0x81, 0x58,
        0x5d, 0x97, 0x81, 0x6a, 0x91, 0x68, 0x71, 0xca, 0x8d, 0x3c, 0x20, 0x8c, 0x16, 0xd8, 0x7c,
        0xfd, 0x45,
    ];
    let g2: [u8; 128] = [
        // x_im
        0x19, 0x8e, 0x93, 0x93, 0x92, 0x0d, 0x48, 0x3a, 0x72, 0x60, 0xbf, 0xb7, 0x31, 0xfb, 0x5d,
        0x25, 0xf1, 0xaa, 0x49, 0x33, 0x35, 0xa9, 0xe7, 0x12, 0x97, 0xe4, 0x85, 0xb7, 0xae, 0xf3,
        0x12, 0xc2, // x_re
        0x18, 0x00, 0xde, 0xef, 0x12, 0x1f, 0x1e, 0x76, 0x42, 0x6a, 0x00, 0x66, 0x5e, 0x5c, 0x44,
        0x79, 0x67, 0x43, 0x22, 0xd4, 0xf7, 0x5e, 0xda, 0xdd, 0x46, 0xde, 0xbd, 0x5c, 0xd9, 0x92,
        0xf6, 0xed, // y_im
        0x09, 0x06, 0x89, 0xd0, 0x58, 0x5f, 0xf0, 0x75, 0xec, 0x9e, 0x99, 0xad, 0x69, 0x0c, 0x33,
        0x95, 0xbc, 0x4b, 0x31, 0x33, 0x70, 0xb3, 0x8e, 0xf3, 0x55, 0xac, 0xda, 0xdc, 0xd1, 0x22,
        0x97, 0x5b, // y_re
        0x12, 0xc8, 0x5e, 0xa5, 0xdb, 0x8c, 0x6d, 0xeb, 0x4a, 0xab, 0x71, 0x80, 0x8d, 0xcb, 0x40,
        0x8f, 0xe3, 0xd1, 0xe7, 0x69, 0x0c, 0x43, 0xd3, 0x7b, 0x4c, 0xe6, 0xcc, 0x01, 0x66, 0xfa,
        0x7d, 0xaa,
    ];
    let mut pairing = [0u8; 384];
    pairing[31] = 1;
    pairing[63] = 2;
    pairing[64..192].copy_from_slice(&g2);
    pairing[192 + 31] = 1;
    pairing[192 + 32..192 + 64].copy_from_slice(&g1_neg_y);
    pairing[256..384].copy_from_slice(&g2);
    call_precompile(&mut b, 0x08, &pairing, 32);

    // 0x09: blake2f (12 rounds, final block)
    let mut blake2f = [0u8; 213];
    blake2f[3] = 12;
    blake2f[212] = 1;
    call_precompile(&mut b, 0x09, &blake2f, 64);

    // 0x100: Osaka EIP-7951 p256verify (valid NIST P-256 vector -> exercises `secp256r1_verify`)
    let mut p256 = [0u8; 160];
    // msg hash
    p256[0..32].copy_from_slice(&[
        0x44, 0xac, 0xf6, 0xb7, 0xe3, 0x6c, 0x13, 0x42, 0xc2, 0xc5, 0x89, 0x72, 0x04, 0xfe, 0x09,
        0x50, 0x4e, 0x1e, 0x2e, 0xfb, 0x1a, 0x90, 0x03, 0x77, 0xdb, 0xc4, 0xe7, 0xa6, 0xa1, 0x33,
        0xec, 0x56,
    ]);
    // r
    p256[32..64].copy_from_slice(&[
        0xf3, 0xac, 0x80, 0x61, 0xb5, 0x14, 0x79, 0x5b, 0x88, 0x43, 0xe3, 0xd6, 0x62, 0x95, 0x27,
        0xed, 0x2a, 0xfd, 0x6b, 0x1f, 0x6a, 0x55, 0x5a, 0x7a, 0xca, 0xbb, 0x5e, 0x6f, 0x79, 0xc8,
        0xc2, 0xac,
    ]);
    // s
    p256[64..96].copy_from_slice(&[
        0x8b, 0xf7, 0x78, 0x19, 0xca, 0x05, 0xa6, 0xb2, 0x78, 0x6c, 0x76, 0x26, 0x2b, 0xf7, 0x37,
        0x1c, 0xef, 0x97, 0xb2, 0x18, 0xe9, 0x6f, 0x17, 0x5a, 0x3c, 0xcd, 0xda, 0x2a, 0xcc, 0x05,
        0x89, 0x03,
    ]);
    // qx
    p256[96..128].copy_from_slice(&[
        0x1c, 0xcb, 0xe9, 0x1c, 0x07, 0x5f, 0xc7, 0xf4, 0xf0, 0x33, 0xbf, 0xa2, 0x48, 0xdb, 0x8f,
        0xcc, 0xd3, 0x56, 0x5d, 0xe9, 0x4b, 0xbf, 0xb1, 0x2f, 0x3c, 0x59, 0xff, 0x46, 0xc2, 0x71,
        0xbf, 0x83,
    ]);
    // qy
    p256[128..160].copy_from_slice(&[
        0xce, 0x40, 0x14, 0xc6, 0x88, 0x11, 0xf9, 0xa2, 0x1a, 0x1f, 0xdb, 0x2c, 0x0e, 0x61, 0x13,
        0xe0, 0x6d, 0xb7, 0xca, 0x93, 0xb7, 0x40, 0x4e, 0x78, 0xdc, 0x7c, 0xcd, 0x5c, 0xa8, 0x9a,
        0x4c, 0xa9,
    ]);
    call_precompile(&mut b, 0x100, &p256, 32);

    b.push1(32).push2(0x0200).op(0xf3);
    b.finish()
}

// ---------------------------------------------------------------------------
// Deterministic Osaka genesis construction
// ---------------------------------------------------------------------------

fn build_pgo_genesis(base_genesis: Genesis, secp: &Secp256k1<secp256k1::All>) -> Genesis {
    let mut genesis = base_genesis;
    genesis.config.chain_id = PGO_CHAIN_ID;
    genesis.timestamp = BASE_TIMESTAMP;
    genesis.gas_limit = BLOCK_GAS_LIMIT;
    genesis.base_fee_per_gas = Some(1_000_000_000);

    let rich_balance = U256::from(1_000_000_u64) * U256::exp10(18);
    let small_balance = U256::from(10_u64) * U256::exp10(18);

    // 128 funded senders
    for i in 0..SENDER_COUNT {
        let sk = sender_key(i);
        let address = address_from_key(secp, &sk);
        genesis.alloc.insert(
            address,
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: rich_balance,
                nonce: 0,
            },
        );
    }

    // 3,968 additional funded recipients spread across all 16 keccak trie shards
    for i in 0..EXTRA_ACCOUNT_COUNT {
        genesis.alloc.insert(
            recipient_address(i),
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: small_balance,
                nonce: 1,
            },
        );
    }

    let make_storage = |count: usize, salt: u64| -> BTreeMap<U256, U256> {
        let mut map = BTreeMap::new();
        for i in 0..count {
            map.insert(
                U256::from(i as u64),
                U256::from(salt.wrapping_mul(1_000_003).wrapping_add(i as u64 + 1)),
            );
        }
        map
    };

    let insert_contract = |alloc: &mut BTreeMap<Address, GenesisAccount>,
                           address: Address,
                           code: Bytes,
                           storage: BTreeMap<U256, U256>| {
        alloc.insert(
            address,
            GenesisAccount {
                code,
                storage,
                balance: small_balance,
                nonce: 1,
            },
        );
    };

    insert_contract(
        &mut genesis.alloc,
        addr_opcode_matrix(),
        build_opcode_matrix_code(),
        make_storage(MATRIX_INIT_SLOTS, 1),
    );
    insert_contract(
        &mut genesis.alloc,
        addr_token(),
        build_token_code(),
        make_storage(TOKEN_INIT_SLOTS, 2),
    );
    insert_contract(
        &mut genesis.alloc,
        addr_pool(),
        build_pool_code(),
        BTreeMap::new(),
    );
    insert_contract(
        &mut genesis.alloc,
        addr_proxy(),
        build_proxy_code(),
        make_storage(POOL_INIT_SLOTS, 3),
    );
    insert_contract(
        &mut genesis.alloc,
        addr_router(),
        build_router_code(),
        BTreeMap::new(),
    );
    insert_contract(
        &mut genesis.alloc,
        addr_reverter(),
        build_reverter_code(),
        make_storage(16, 4),
    );
    insert_contract(
        &mut genesis.alloc,
        addr_factory(),
        build_factory_code(),
        BTreeMap::new(),
    );
    insert_contract(
        &mut genesis.alloc,
        addr_precompiles(),
        build_precompile_suite_code(secp),
        BTreeMap::new(),
    );
    insert_contract(
        &mut genesis.alloc,
        addr_delegate_target(),
        build_delegate_target_code(),
        BTreeMap::new(),
    );

    for s in 0..SHARD_CONTRACT_COUNT {
        insert_contract(
            &mut genesis.alloc,
            addr_storage_shard(s),
            build_storage_shard_code(s),
            make_storage(SHARD_SLOTS_PER_CONTRACT, 100 + s as u64),
        );
    }

    genesis
}

// ---------------------------------------------------------------------------
// Deterministic Transaction Signing Helpers
// ---------------------------------------------------------------------------

fn sign_hash(
    secp: &Secp256k1<secp256k1::All>,
    key: &SecretKey,
    digest: H256,
) -> (bool, U256, U256) {
    let sig = secp.sign_ecdsa_recoverable(&Message::from_digest(digest.0), key);
    let (rec_id, compact) = sig.serialize_compact();
    let y_parity = i32::from(rec_id) != 0;
    let r = U256::from_big_endian(&compact[0..32]);
    let s = U256::from_big_endian(&compact[32..64]);
    (y_parity, r, s)
}

#[allow(clippy::too_many_arguments)]
fn sign_eip1559(
    secp: &Secp256k1<secp256k1::All>,
    key: &SecretKey,
    nonce: u64,
    to: Address,
    value: U256,
    gas_limit: u64,
    priority_fee: u64,
    data: Bytes,
) -> Transaction {
    let max_fee = 50_000_000_000_u64;
    let mut tx = EIP1559Transaction {
        chain_id: PGO_CHAIN_ID,
        nonce,
        max_priority_fee_per_gas: U256::from(priority_fee),
        max_fee_per_gas: U256::from(max_fee),
        gas_limit,
        to: TxKind::Call(to),
        value,
        data,
        access_list: Vec::new(),
        signature_y_parity: U256::zero(),
        signature_r: U256::zero(),
        signature_s: U256::zero(),
        ..Default::default()
    };
    let mut buf = vec![0x02u8];
    Encoder::new(&mut buf)
        .encode_field(&tx.chain_id)
        .encode_field(&tx.nonce)
        .encode_field(&tx.max_priority_fee_per_gas)
        .encode_field(&tx.max_fee_per_gas)
        .encode_field(&tx.gas_limit)
        .encode_field(&tx.to)
        .encode_field(&tx.value)
        .encode_field(&tx.data)
        .encode_field(&tx.access_list)
        .finish();
    let (y, r, s) = sign_hash(secp, key, keccak(&buf));
    tx.signature_y_parity = U256::from(u8::from(y));
    tx.signature_r = r;
    tx.signature_s = s;
    Transaction::EIP1559Transaction(tx)
}

#[allow(clippy::too_many_arguments)]
fn sign_legacy(
    secp: &Secp256k1<secp256k1::All>,
    key: &SecretKey,
    nonce: u64,
    to: Address,
    value: U256,
    gas_limit: u64,
    gas_price: u64,
    data: Bytes,
) -> Transaction {
    let mut tx = LegacyTransaction {
        nonce,
        gas_price: U256::from(gas_price),
        gas: gas_limit,
        to: TxKind::Call(to),
        value,
        data,
        v: U256::zero(),
        r: U256::zero(),
        s: U256::zero(),
        ..Default::default()
    };
    let mut buf = Vec::new();
    Encoder::new(&mut buf)
        .encode_field(&tx.nonce)
        .encode_field(&tx.gas_price)
        .encode_field(&tx.gas)
        .encode_field(&tx.to)
        .encode_field(&tx.value)
        .encode_field(&tx.data)
        .encode_field(&PGO_CHAIN_ID)
        .encode_field(&0u8)
        .encode_field(&0u8)
        .finish();
    let (y, r, s) = sign_hash(secp, key, keccak(&buf));
    tx.v = U256::from(35 + PGO_CHAIN_ID * 2 + u64::from(y));
    tx.r = r;
    tx.s = s;
    Transaction::LegacyTransaction(tx)
}

#[allow(clippy::too_many_arguments)]
fn sign_eip2930(
    secp: &Secp256k1<secp256k1::All>,
    key: &SecretKey,
    nonce: u64,
    to: Address,
    gas_limit: u64,
    gas_price: u64,
    data: Bytes,
    access_list: Vec<(Address, Vec<H256>)>,
) -> Transaction {
    let mut tx = EIP2930Transaction {
        chain_id: PGO_CHAIN_ID,
        nonce,
        gas_price: U256::from(gas_price),
        gas_limit,
        to: TxKind::Call(to),
        value: U256::zero(),
        data,
        access_list,
        signature_y_parity: U256::zero(),
        signature_r: U256::zero(),
        signature_s: U256::zero(),
        ..Default::default()
    };
    let mut buf = vec![0x01u8];
    Encoder::new(&mut buf)
        .encode_field(&tx.chain_id)
        .encode_field(&tx.nonce)
        .encode_field(&tx.gas_price)
        .encode_field(&tx.gas_limit)
        .encode_field(&tx.to)
        .encode_field(&tx.value)
        .encode_field(&tx.data)
        .encode_field(&tx.access_list)
        .finish();
    let (y, r, s) = sign_hash(secp, key, keccak(&buf));
    tx.signature_y_parity = U256::from(u8::from(y));
    tx.signature_r = r;
    tx.signature_s = s;
    Transaction::EIP2930Transaction(tx)
}

#[allow(clippy::too_many_arguments)]
fn sign_eip4844(
    secp: &Secp256k1<secp256k1::All>,
    key: &SecretKey,
    nonce: u64,
    to: Address,
    gas_limit: u64,
    priority_fee: u64,
    data: Bytes,
    blob_seed: u64,
) -> Transaction {
    let mut versioned = keccak(blob_seed.to_be_bytes());
    versioned.0[0] = 0x01; // EIP-4844 KZG version byte
    let mut tx = EIP4844Transaction {
        chain_id: PGO_CHAIN_ID,
        nonce,
        max_priority_fee_per_gas: U256::from(priority_fee),
        max_fee_per_gas: U256::from(50_000_000_000_u64),
        gas: gas_limit,
        to,
        value: U256::zero(),
        data,
        access_list: Vec::new(),
        max_fee_per_blob_gas: U256::from(10_000_000_000_u64),
        blob_versioned_hashes: vec![versioned],
        signature_y_parity: U256::zero(),
        signature_r: U256::zero(),
        signature_s: U256::zero(),
        ..Default::default()
    };
    let mut buf = vec![0x03u8];
    Encoder::new(&mut buf)
        .encode_field(&tx.chain_id)
        .encode_field(&tx.nonce)
        .encode_field(&tx.max_priority_fee_per_gas)
        .encode_field(&tx.max_fee_per_gas)
        .encode_field(&tx.gas)
        .encode_field(&tx.to)
        .encode_field(&tx.value)
        .encode_field(&tx.data)
        .encode_field(&tx.access_list)
        .encode_field(&tx.max_fee_per_blob_gas)
        .encode_field(&tx.blob_versioned_hashes)
        .finish();
    let (y, r, s) = sign_hash(secp, key, keccak(&buf));
    tx.signature_y_parity = U256::from(u8::from(y));
    tx.signature_r = r;
    tx.signature_s = s;
    Transaction::EIP4844Transaction(tx)
}

fn sign_eip7702_auth(
    secp: &Secp256k1<secp256k1::All>,
    auth_key: &SecretKey,
    target: Address,
    auth_nonce: u64,
) -> AuthorizationTuple {
    let chain_id = U256::from(PGO_CHAIN_ID);
    let mut buf = vec![0x05u8]; // EIP-7702 MAGIC
    Encoder::new(&mut buf)
        .encode_field(&chain_id)
        .encode_field(&target)
        .encode_field(&auth_nonce)
        .finish();
    let (y, r, s) = sign_hash(secp, auth_key, keccak(&buf));
    AuthorizationTuple {
        chain_id,
        address: target,
        nonce: auth_nonce,
        y_parity: U256::from(u8::from(y)),
        r_signature: r,
        s_signature: s,
    }
}

#[allow(clippy::too_many_arguments)]
fn sign_eip7702(
    secp: &Secp256k1<secp256k1::All>,
    sender: &SecretKey,
    nonce: u64,
    to: Address,
    gas_limit: u64,
    priority_fee: u64,
    data: Bytes,
    authorization_list: Vec<AuthorizationTuple>,
) -> Transaction {
    let mut tx = EIP7702Transaction {
        chain_id: PGO_CHAIN_ID,
        nonce,
        max_priority_fee_per_gas: U256::from(priority_fee),
        max_fee_per_gas: U256::from(50_000_000_000_u64),
        gas_limit,
        to,
        value: U256::zero(),
        data,
        access_list: Vec::new(),
        authorization_list,
        signature_y_parity: U256::zero(),
        signature_r: U256::zero(),
        signature_s: U256::zero(),
        ..Default::default()
    };
    let mut buf = vec![0x04u8];
    Encoder::new(&mut buf)
        .encode_field(&tx.chain_id)
        .encode_field(&tx.nonce)
        .encode_field(&tx.max_priority_fee_per_gas)
        .encode_field(&tx.max_fee_per_gas)
        .encode_field(&tx.gas_limit)
        .encode_field(&tx.to)
        .encode_field(&tx.value)
        .encode_field(&tx.data)
        .encode_field(&tx.access_list)
        .encode_field(&tx.authorization_list)
        .finish();
    let (y, r, s) = sign_hash(secp, sender, keccak(&buf));
    tx.signature_y_parity = U256::from(u8::from(y));
    tx.signature_r = r;
    tx.signature_s = s;
    Transaction::EIP7702Transaction(tx)
}

fn calldata_u256(val: u64) -> Bytes {
    let mut b = [0u8; 32];
    b[24..32].copy_from_slice(&val.to_be_bytes());
    Bytes::copy_from_slice(&b)
}

fn calldata_u256_2(a: u64, b_val: u64) -> Bytes {
    let mut b = [0u8; 64];
    b[24..32].copy_from_slice(&a.to_be_bytes());
    b[56..64].copy_from_slice(&b_val.to_be_bytes());
    Bytes::copy_from_slice(&b)
}

fn calldata_u256_3(a: u64, b_val: u64, c: u64) -> Bytes {
    let mut b = [0u8; 96];
    b[24..32].copy_from_slice(&a.to_be_bytes());
    b[56..64].copy_from_slice(&b_val.to_be_bytes());
    b[88..96].copy_from_slice(&c.to_be_bytes());
    Bytes::copy_from_slice(&b)
}

// ---------------------------------------------------------------------------
// Deterministic Mainnet-Mix Block Workload Generator
// ---------------------------------------------------------------------------

struct BlockGenerator {
    secp: Secp256k1<secp256k1::All>,
    keys: Vec<SecretKey>,
    addrs: Vec<Address>,
    nonces: Vec<u64>,
    withdrawal_idx: u64,
}

impl BlockGenerator {
    fn new() -> Self {
        let secp = Secp256k1::new();
        let keys: Vec<SecretKey> = (0..SENDER_COUNT).map(sender_key).collect();
        let addrs: Vec<Address> = keys.iter().map(|k| address_from_key(&secp, k)).collect();
        Self {
            secp,
            keys,
            addrs,
            nonces: vec![0; SENDER_COUNT],
            withdrawal_idx: 0,
        }
    }

    fn next_nonce(&mut self, sender_idx: usize) -> u64 {
        let n = self.nonces[sender_idx];
        self.nonces[sender_idx] = n + 1;
        n
    }

    fn build_block(
        &mut self,
        blockchain: &Blockchain,
        store: &Store,
        parent_hash: H256,
        block_num: u64,
    ) -> eyre::Result<Block> {
        let mut txs = Vec::with_capacity(72);
        let mut prio = 20_000_000_000_u64;
        let mut next_prio = || {
            prio = prio.saturating_sub(1_000_000);
            prio
        };

        // 1. 4 OpcodeMatrix txs:
        //    - 2 disjoint-slot (64 slots each -> triggers median3_rec + quicksort in WarmedTx
        //      and FlatStateCache + storage trie deletions on even blocks)
        //    - 2 deliberately overlapping hot-slot (forces wave-2 ReadAhead::discovery_round,
        //      PrelaunchContState, and WarmedTx conflict fallback -> canonical CANCEL_NONE)
        for i in 0..4usize {
            let s = i;
            let n = self.next_nonce(s);
            let mode = if block_num.is_multiple_of(2) {
                2u64
            } else {
                0u64
            };
            let (slot_seed, count, gas) = if i < 2 {
                ((block_num * 97 + i as u64 * 256) & 0x7ff, 64u64, 2_000_000)
            } else {
                // Overlapping hot slot window -> triggers ReadAhead & conflict fallback
                ((block_num * 13) & 0x7ff, 24u64, 1_000_000)
            };
            txs.push(sign_eip1559(
                &self.secp,
                &self.keys[s],
                n,
                addr_opcode_matrix(),
                U256::zero(),
                gas,
                next_prio(),
                calldata_u256_3(slot_seed, mode, count),
            ));
        }

        // 2. 12 DeFi multi-hop Router -> Proxy (DELEGATECALL) -> Pool (STATICCALL/CALL/REVERT) -> Token
        for i in 0..12usize {
            let s = 8 + i;
            let n = self.next_nonce(s);
            let seed = if i < 8 {
                block_num * 61 + i as u64 * 43
            } else {
                // Contended AMM pool slots
                block_num * 7
            };
            let router_data = if i == 0 {
                calldata_u256_2(seed, 5) // depth-5 self-recursion -> CallFrame Vec growth/drop
            } else {
                calldata_u256(seed)
            };
            txs.push(sign_eip1559(
                &self.secp,
                &self.keys[s],
                n,
                addr_router(),
                U256::zero(),
                900_000,
                next_prio(),
                router_data,
            ));
        }

        // 3. 32 unique-bytecode StorageShard txs per block (rotating across all 64 contracts ->
        //    exercises Store::get_account_codes_batch_inner + BlobDB multi-get + all 16 Merkle shards)
        let shard_offset = ((block_num as usize) * 32) % SHARD_CONTRACT_COUNT;
        let del_flag = u64::from(block_num.is_multiple_of(2));
        for i in 0..32usize {
            let shard = (shard_offset + i) % SHARD_CONTRACT_COUNT;
            let s = 20 + (i % 20);
            let n = self.next_nonce(s);
            let seed = block_num * 37 + shard as u64 * 11;
            txs.push(sign_eip1559(
                &self.secp,
                &self.keys[s],
                n,
                addr_storage_shard(shard),
                U256::zero(),
                400_000,
                next_prio(),
                calldata_u256_2(seed, del_flag),
            ));
        }

        // 3b. 2 same-sender 4-tx chains (exercises PrelaunchContState + OverlayDb residency paths)
        for chain in 0..2usize {
            let s = 82 + chain;
            for step in 0..4u64 {
                let n = self.next_nonce(s);
                txs.push(sign_eip1559(
                    &self.secp,
                    &self.keys[s],
                    n,
                    addr_router(),
                    U256::zero(),
                    900_000,
                    next_prio(),
                    calldata_u256(block_num * 23 + chain as u64 * 100 + step),
                ));
            }
        }

        // 4. 1 PrecompileSuite tx per block (ecrecover, sha256, ripemd160, identity, modexp
        //    small+arbitrary-precision, ecAdd, ecMul, ecPairing, blake2f, Osaka p256verify)
        {
            let s = 40;
            let n = self.next_nonce(s);
            txs.push(sign_eip1559(
                &self.secp,
                &self.keys[s],
                n,
                addr_precompiles(),
                U256::zero(),
                600_000,
                next_prio(),
                Bytes::new(),
            ));
        }

        // 5. 2 Factory (CREATE + CREATE2 -> BlobDB ACCOUNT_CODES + ACCOUNT_CODE_METADATA)
        for i in 0..2usize {
            let s = 44 + i;
            let n = self.next_nonce(s);
            let salt = block_num * 100 + i as u64 + 1;
            txs.push(sign_eip1559(
                &self.secp,
                &self.keys[s],
                n,
                addr_factory(),
                U256::zero(),
                400_000,
                next_prio(),
                calldata_u256(salt),
            ));
        }

        // 6. 4 EIP-7702 txs (AuthorizationTuple delegation + calling delegated EOAs)
        //    Senders 46..50 send EIP-7702 txs delegating EOAs 100..104 (never used as tx senders)
        for i in 0..4usize {
            let s = 46 + i;
            let auth_idx = 100 + i;
            let n = self.next_nonce(s);
            let auth_n = self.next_nonce(auth_idx);
            let auth = sign_eip7702_auth(
                &self.secp,
                &self.keys[auth_idx],
                addr_delegate_target(),
                auth_n,
            );
            let delegated_eoa = self.addrs[auth_idx];
            txs.push(sign_eip7702(
                &self.secp,
                &self.keys[s],
                n,
                delegated_eoa,
                300_000,
                next_prio(),
                calldata_u256(block_num * 19 + i as u64),
                vec![auth],
            ));
        }

        // 7. 2 EIP-4844 blob txs (blob versioned hashes + OpcodeMatrix BLOBHASH/BLOBBASEFEE)
        for i in 0..2usize {
            let s = 50 + i;
            let n = self.next_nonce(s);
            txs.push(sign_eip4844(
                &self.secp,
                &self.keys[s],
                n,
                addr_opcode_matrix(),
                1_200_000,
                next_prio(),
                calldata_u256((block_num * 53 + i as u64 * 17) & 0x7ff),
                block_num * 10 + i as u64 + 1,
            ));
        }

        // 8. 4 EIP-2930 txs with populated access lists
        for i in 0..4usize {
            let s = 52 + i;
            let n = self.next_nonce(s);
            let slot_base = (block_num * 29 + i as u64 * 7) & 0xfff;
            let slot_key = H256::from_low_u64_be(slot_base);
            txs.push(sign_eip2930(
                &self.secp,
                &self.keys[s],
                n,
                addr_token(),
                300_000,
                25_000_000_000,
                calldata_u256(slot_base),
                vec![(addr_token(), vec![slot_key])],
            ));
        }

        // 9. 4 Legacy EIP-155 txs (2 transfers + 2 contract calls)
        for i in 0..4usize {
            let s = 56 + i;
            let n = self.next_nonce(s);
            let (to, data, gas) = if i < 2 {
                let rc = recipient_address((block_num as usize * 31 + i) % EXTRA_ACCOUNT_COUNT);
                (rc, Bytes::new(), 21_000)
            } else {
                (
                    addr_token(),
                    calldata_u256(block_num * 41 + i as u64),
                    250_000,
                )
            };
            txs.push(sign_legacy(
                &self.secp,
                &self.keys[s],
                n,
                to,
                U256::from(1_000_000_u64),
                gas,
                25_000_000_000,
                data,
            ));
        }

        // 10. 20 EIP-1559 ETH transfers across distinct senders & SST recipients
        for i in 0..20usize {
            let s = 60 + i;
            let n = self.next_nonce(s);
            let rc = recipient_address((block_num as usize * 73 + i * 19) % EXTRA_ACCOUNT_COUNT);
            txs.push(sign_eip1559(
                &self.secp,
                &self.keys[s],
                n,
                rc,
                U256::from(10_000_000_u64),
                21_000,
                next_prio(),
                Bytes::new(),
            ));
        }

        // 16 Withdrawals per block (exercises OrderedTrie + Withdrawal RLP encode/decode)
        let mut withdrawals = Vec::with_capacity(16);
        for i in 0..16usize {
            let idx = self.withdrawal_idx;
            self.withdrawal_idx += 1;
            withdrawals.push(Withdrawal {
                index: idx,
                validator_index: idx % 1024,
                address: recipient_address((block_num as usize * 17 + i) % EXTRA_ACCOUNT_COUNT),
                amount: 1_000_000 + (i as u64) * 1000,
            });
        }

        let beacon_root = keccak(format!("ethrex-pgo-beacon-{block_num}").as_bytes());
        let args = BuildPayloadArgs {
            parent: parent_hash,
            timestamp: BASE_TIMESTAMP + block_num * 12,
            fee_recipient: self.addrs[127],
            random: keccak(format!("ethrex-pgo-rand-{block_num}").as_bytes()),
            withdrawals: Some(withdrawals),
            beacon_root: Some(beacon_root),
            slot_number: None,
            version: 3,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: BLOCK_GAS_LIMIT,
        };
        let template = create_payload(&args, store, Bytes::new())?;
        let built = blockchain.build_payload_with_transactions(template, txs)?;
        Ok(built.payload)
    }
}

fn train_blocks_path(datadir: &Path) -> PathBuf {
    datadir.join(TRAIN_BLOCKS_FILE)
}

fn seed_meta_path(datadir: &Path) -> PathBuf {
    datadir.join(SEED_META_FILE)
}

fn seed_lock_path(datadir: &Path) -> PathBuf {
    datadir.join(SEED_LOCK_FILE)
}

fn count_files_with_ext(datadir: &Path, ext_name: &str) -> usize {
    std::fs::read_dir(datadir)
        .ok()
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|ext| ext == ext_name))
                .count()
        })
        .unwrap_or(0)
}

fn count_sst_files(datadir: &Path) -> usize {
    count_files_with_ext(datadir, "sst")
}

fn count_blob_files(datadir: &Path) -> usize {
    count_files_with_ext(datadir, "blob")
}

/// Owns an atomically created temporary directory and removes only that directory on drop.
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create_unique(prefix: &str) -> eyre::Result<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for attempt in 0..1024u32 {
            let candidate = base.join(format!("{prefix}-{pid}-{nanos}-{attempt}"));
            match std::fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(eyre::eyre!(
                        "failed to create temporary PGO checkpoint parent dir {}: {err}",
                        candidate.display()
                    ));
                }
            }
        }
        Err(eyre::eyre!(
            "failed to allocate a unique temporary directory under {}",
            base.display()
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Atomically claims ownership of `datadir` for a fresh `--phase seed` run.
///
/// Refuses any pre-existing non-empty directory and claims ownership via `create_new` on
/// `.pgo_seed_owner` before touching RocksDB, eliminating the check-then-use race against
/// another process populating `datadir`.
fn claim_fresh_seed_dir(datadir: &Path) -> eyre::Result<()> {
    match std::fs::create_dir(datadir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            if !datadir.is_dir() {
                return Err(eyre::eyre!(
                    "PGO seed target {} exists and is not a directory",
                    datadir.display()
                ));
            }
            if std::fs::read_dir(datadir)?.next().is_some() {
                return Err(eyre::eyre!(
                    "refusing to seed PGO database into non-empty directory {}; pass a fresh or empty --dir",
                    datadir.display()
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = datadir.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::create_dir(datadir)?;
        }
        Err(err) => {
            return Err(eyre::eyre!(
                "failed to create PGO seed directory {}: {err}",
                datadir.display()
            ));
        }
    }

    // Atomically create the owner sentinel inside `datadir`; if another process raced us
    // between `create_dir`/emptiness check and here, either `create_new` fails or extra
    // entries are detected immediately.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(seed_lock_path(datadir))
        .map_err(|e| {
            eyre::eyre!(
                "failed to claim exclusive ownership of PGO seed directory {}: {e}",
                datadir.display()
            )
        })?;
    let extra_entries = std::fs::read_dir(datadir)?
        .filter_map(|e| e.ok())
        .any(|e| e.file_name() != SEED_LOCK_FILE);
    if extra_entries {
        let _ = std::fs::remove_file(seed_lock_path(datadir));
        return Err(eyre::eyre!(
            "directory {} was concurrently populated before PGO seeding started",
            datadir.display()
        ));
    }
    Ok(())
}

fn chain_sub_dir(datadir: &Path) -> PathBuf {
    datadir.join("chain-db")
}

fn sst_sub_dir(datadir: &Path) -> PathBuf {
    datadir.join("sst-db")
}

async fn wait_for_fkv_complete(store: &Store, label: &str) -> eyre::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !store.flat_key_values_complete() {
        if Instant::now() >= deadline {
            return Err(eyre::eyre!(
                "timed out waiting for {label} FlatKeyValue completion"
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// Seeds `<dir>/chain-db` from `base_genesis` + the first `CHAIN_SEED_TIP_COUNT` blocks of
/// `chain_path`, materializing complete `FlatKeyValue` tables plus L6 Ribbon and L0 Bloom SSTs
/// so `--phase train` replays the remaining mainnet-mix Solidity blocks with `FlatStateCache`
/// active and real SST reads.
async fn seed_chain_fixture_db(
    chain_dir: &Path,
    chain_path: &Path,
    base_genesis: &Genesis,
) -> eyre::Result<(usize, u64, H256)> {
    std::fs::create_dir(chain_dir)?;
    let raw_fixture = std::fs::read(chain_path).map_err(|e| {
        eyre::eyre!(
            "failed to read PGO chain fixture {}: {e}",
            chain_path.display()
        )
    })?;
    let chain_fixture_digest = keccak(&raw_fixture);
    let all_blocks = read_chain_file(chain_path).map_err(|e| {
        eyre::eyre!(
            "failed to parse PGO chain fixture {}: {e:#}",
            chain_path.display()
        )
    })?;
    if all_blocks.len() <= CHAIN_SEED_TIP_COUNT + CHAIN_ENGINE_API_BLOCKS {
        return Err(eyre::eyre!(
            "PGO chain fixture {} has only {} blocks (need > {})",
            chain_path.display(),
            all_blocks.len(),
            CHAIN_SEED_TIP_COUNT + CHAIN_ENGINE_API_BLOCKS
        ));
    }

    let (seed_blocks, train_blocks) = all_blocks.split_at(CHAIN_SEED_TIP_COUNT);
    let mut store = Store::new_with_config(
        chain_dir,
        EngineType::EthrexDbPureRust,
        StoreConfig::default(),
    )?;
    store.add_initial_state(base_genesis.clone()).await?;
    // Start and complete FlatKeyValue generation right at genesis before any block commit
    // so `commit_to_disk` never races an unstarted FKV generator with a duplicate Continue.
    store.generate_flatkeyvalue()?;
    wait_for_fkv_complete(&store, "chain-db").await?;

    let blockchain = init_blockchain(
        store.clone(),
        BlockchainOptions {
            r#type: BlockchainType::L1,
            perf_logs_enabled: false,
            mempool_prewarm_enabled: false,
            ..Default::default()
        },
    );

    let mut seed_pairs = Vec::with_capacity(seed_blocks.len());
    let mut parent_hash = store
        .get_block_header(0)?
        .ok_or_else(|| eyre::eyre!("missing chain-db genesis header"))?
        .hash();

    // 1. Blocks 1..=4 committed directly to RocksDB, then forced L6 Ribbon compaction.
    for block in &seed_blocks[..CHAIN_SEED_L6_BLOCKS] {
        validate_block_body(&block.header, &block.body, &ethrex_crypto::NativeCrypto).map_err(
            |e| {
                eyre::eyre!(
                    "chain fixture block {} failed body validation: {e:?}",
                    block.header.number
                )
            },
        )?;
        let num = block.header.number;
        let hash = block.hash();
        blockchain.add_block_pipeline_bounded_verified(block.clone(), None, 0)?;
        store.wait_for_persistence_idle().await?;
        seed_pairs.push((num, hash));
        parent_hash = hash;
    }
    let l6_tip = seed_blocks[CHAIN_SEED_L6_BLOCKS - 1].header.number;
    store
        .forkchoice_update(
            seed_pairs.clone(),
            l6_tip,
            parent_hash,
            Some(l6_tip),
            Some(l6_tip),
        )
        .await?;
    store.compact_all_cfs()?;

    // 2. Blocks 5..=6 committed and flushed to L0 Bloom SSTs so L0 + L6 coexist.
    for block in &seed_blocks[CHAIN_SEED_L6_BLOCKS..] {
        validate_block_body(&block.header, &block.body, &ethrex_crypto::NativeCrypto).map_err(
            |e| {
                eyre::eyre!(
                    "chain fixture block {} failed body validation: {e:?}",
                    block.header.number
                )
            },
        )?;
        let num = block.header.number;
        let hash = block.hash();
        blockchain.add_block_pipeline_bounded_verified(block.clone(), None, 0)?;
        store.wait_for_persistence_idle().await?;
        seed_pairs.push((num, hash));
        parent_hash = hash;
    }
    let seed_tip_header = seed_blocks
        .last()
        .ok_or_else(|| eyre::eyre!("empty seed blocks"))?
        .header
        .clone();
    let seed_tip_num = seed_tip_header.number;
    store
        .forkchoice_update(
            seed_pairs,
            seed_tip_num,
            parent_hash,
            Some(seed_tip_num),
            Some(seed_tip_num),
        )
        .await?;
    store.wait_for_persistence_idle().await?;
    // Commit the seed tip state root itself to disk so reopening in `--phase train`
    // requires zero block replay and starts with a cold HyperClockCache.
    store
        .commit_state_root_to_disk(seed_tip_header.state_root)
        .await?;
    store.flush_all_cfs()?;

    drop(blockchain);
    store.shutdown().await?;

    let sst_count = count_sst_files(chain_dir);
    if sst_count == 0 {
        return Err(eyre::eyre!(
            "chain-db at {} has 0 SST files after seed",
            chain_dir.display()
        ));
    }
    let final_block = train_blocks
        .last()
        .ok_or_else(|| eyre::eyre!("no remaining train blocks in chain fixture"))?;
    let final_block_hash = final_block.hash();

    let mut rlp_buf = Vec::with_capacity(512 * 1024);
    for block in train_blocks {
        block.encode(&mut rlp_buf);
    }
    std::fs::write(train_blocks_path(chain_dir), &rlp_buf)?;

    let seed_meta = PgoSeedMeta {
        version: SEED_META_VERSION,
        chain_id: base_genesis.config.chain_id,
        seed_tip_number: seed_tip_num,
        seed_tip_hash: parent_hash,
        final_block_hash,
        chain_fixture_digest: Some(chain_fixture_digest),
        chain_config: base_genesis.config,
    };
    std::fs::write(
        seed_meta_path(chain_dir),
        serde_json::to_vec_pretty(&seed_meta)?,
    )?;
    Ok((sst_count, final_block.header.number, final_block_hash))
}

/// Phase 1 (`--phase seed`): builds two SST-backed DBs (`fkv_complete == true`, L0 Bloom + L6
/// Ribbon SSTs + BlobDB + LZ4 SSTs) under `datadir`:
/// 1. `<dir>/chain-db`: SST-backed `fixtures/pgo/chain.rlp` (blocks 1..=6 seeded, 7..=24 queued)
/// 2. `<dir>/sst-db`: deep 8,192-account / 24,576-slot multi-shard SST + full TCO corpus
///    (blocks 1..=8 seeded, 9..=20 queued).
///
/// Run with a discarded `LLVM_PROFILE_FILE`.
async fn run_seed(datadir: &Path, chain_path: &Path, base_genesis: Genesis) -> eyre::Result<()> {
    let t0 = Instant::now();
    claim_fresh_seed_dir(datadir)?;

    let chain_dir = chain_sub_dir(datadir);
    let (chain_sst_count, chain_final_num, chain_final_hash) =
        seed_chain_fixture_db(&chain_dir, chain_path, &base_genesis).await?;

    let sst_dir = sst_sub_dir(datadir);
    std::fs::create_dir(&sst_dir)?;

    let secp = Secp256k1::new();
    let genesis = build_pgo_genesis(base_genesis, &secp);

    // Always open RocksDB explicitly (never dispatching through `is_memory_datadir`).
    let mut store = Store::new_with_config(
        &sst_dir,
        EngineType::EthrexDbPureRust,
        StoreConfig::default(),
    )?;
    store.add_initial_state(genesis.clone()).await?;
    // Complete genesis FlatKeyValue before any warmup block commits to disk.
    store.generate_flatkeyvalue()?;
    wait_for_fkv_complete(&store, "sst-db").await?;

    let blockchain = init_blockchain(
        store.clone(),
        BlockchainOptions {
            r#type: BlockchainType::L1,
            perf_logs_enabled: false,
            mempool_prewarm_enabled: false,
            ..Default::default()
        },
    );

    let mut generator = BlockGenerator::new();
    let mut parent_hash = store
        .get_block_header(0)?
        .ok_or_else(|| eyre::eyre!("missing genesis header"))?
        .hash();

    // 1. Warmup blocks 1..=6 committed directly to RocksDB (commit_threshold = 0).
    let mut seed_pairs = Vec::new();
    for num in 1..=WARMUP_L6_BLOCKS {
        let block = generator.build_block(&blockchain, &store, parent_hash, num)?;
        let hash = block.hash();
        blockchain.add_block_pipeline_bounded_verified(block, None, 0)?;
        store.wait_for_persistence_idle().await?;
        seed_pairs.push((num, hash));
        parent_hash = hash;
    }
    store
        .forkchoice_update(
            seed_pairs.clone(),
            WARMUP_L6_BLOCKS,
            parent_hash,
            Some(WARMUP_L6_BLOCKS),
            Some(WARMUP_L6_BLOCKS),
        )
        .await?;

    // 2. Flush & compact all CFs to bottommost L6 (creates Ribbon SSTs + BlobDB + LZ4 SSTs).
    store.compact_all_cfs()?;

    // 4. Warmup blocks 7..=8 committed and flushed to L0 (without compacting) so both L0
    //    Bloom-filtered SSTs and L6 Ribbon-filtered SSTs coexist on disk.
    let mut seed_tip_state_root = H256::zero();
    for num in (WARMUP_L6_BLOCKS + 1)..=SEED_TIP_NUMBER {
        let block = generator.build_block(&blockchain, &store, parent_hash, num)?;
        let hash = block.hash();
        seed_tip_state_root = block.header.state_root;
        blockchain.add_block_pipeline_bounded_verified(block, None, 0)?;
        store.wait_for_persistence_idle().await?;
        seed_pairs.push((num, hash));
        parent_hash = hash;
    }
    store
        .forkchoice_update(
            seed_pairs,
            SEED_TIP_NUMBER,
            parent_hash,
            Some(SEED_TIP_NUMBER),
            Some(SEED_TIP_NUMBER),
        )
        .await?;
    store.wait_for_persistence_idle().await?;
    // Commit the seed tip state root itself to disk so reopening in `--phase train`
    // requires zero block replay and starts with a cold HyperClockCache.
    store.commit_state_root_to_disk(seed_tip_state_root).await?;
    store.flush_all_cfs()?;

    // 5. Checkpoint the seeded DB at block 8 into a uniquely owned temporary directory so we
    //    can pre-build blocks 9..=20 without advancing the seeded DB or touching existing paths.
    let builder_tmp = TempDirGuard::create_unique("ethrex-pgo-builder")?;
    let builder_dir = builder_tmp.path().join("db");
    store.create_checkpoint(&builder_dir)?;

    drop(blockchain);
    store.shutdown().await?;

    // 6. Open checkpointed scratch DB, build blocks 9..=20, serialize to RLP, and clean up.
    let mut train_blocks = Vec::with_capacity(TRAIN_BLOCK_COUNT as usize);
    {
        let mut scratch_store = Store::new_with_config(
            &builder_dir,
            EngineType::EthrexDbPureRust,
            StoreConfig::default(),
        )?;
        scratch_store.set_chain_config(&genesis.config).await?;
        scratch_store.load_initial_state().await?;
        let scratch_bc = init_blockchain(
            scratch_store.clone(),
            BlockchainOptions {
                r#type: BlockchainType::L1,
                perf_logs_enabled: false,
                mempool_prewarm_enabled: false,
                ..Default::default()
            },
        );
        regenerate_head_state(&scratch_store, &scratch_bc).await?;

        let mut tip_hash = parent_hash;
        for num in (SEED_TIP_NUMBER + 1)..=(SEED_TIP_NUMBER + TRAIN_BLOCK_COUNT) {
            let block = generator.build_block(&scratch_bc, &scratch_store, tip_hash, num)?;
            tip_hash = block.hash();
            train_blocks.push(block.clone());
            scratch_bc.add_block_pipeline_bounded_verified(block, None, DB_COMMIT_THRESHOLD)?;
            scratch_store.wait_for_persistence_idle().await?;
        }
        drop(scratch_bc);
        scratch_store.shutdown().await?;
    }
    drop(builder_tmp);

    let sst_count = count_sst_files(&sst_dir);
    let blob_count = count_blob_files(&sst_dir);
    if sst_count == 0 || blob_count == 0 {
        return Err(eyre::eyre!(
            "PGO seed at {} did not materialize expected SST + BlobDB layout (sst_count={sst_count}, blob_count={blob_count})",
            sst_dir.display()
        ));
    }
    let final_block = train_blocks
        .last()
        .ok_or_else(|| eyre::eyre!("no training blocks built"))?;
    let final_block_hash = final_block.hash();

    let mut rlp_buf = Vec::with_capacity(1024 * 1024);
    for block in &train_blocks {
        block.encode(&mut rlp_buf);
    }
    std::fs::write(train_blocks_path(&sst_dir), &rlp_buf)?;

    let seed_meta = PgoSeedMeta {
        version: SEED_META_VERSION,
        chain_id: PGO_CHAIN_ID,
        seed_tip_number: SEED_TIP_NUMBER,
        seed_tip_hash: parent_hash,
        final_block_hash,
        chain_fixture_digest: None,
        chain_config: genesis.config,
    };
    let meta_json = serde_json::to_vec_pretty(&seed_meta)?;
    std::fs::write(seed_meta_path(&sst_dir), &meta_json)?;

    info!(
        chain_sst_count,
        chain_final_block = chain_final_num,
        chain_final_hash = %chain_final_hash,
        seed_tip = SEED_TIP_NUMBER,
        train_blocks = train_blocks.len(),
        final_block = final_block.header.number,
        final_hash = %final_block_hash,
        sst_count,
        blob_count,
        seconds = t0.elapsed().as_secs_f64(),
        "PGO seed completed"
    );
    Ok(())
}

/// Preflight state validated strictly read-only before opening either DB read-write.
struct VerifiedSeedPreflight {
    db_dir: PathBuf,
    seed_meta: PgoSeedMeta,
    blocks: Vec<Block>,
    sst_before: usize,
    blob_before: usize,
}

/// Validates seed metadata, corpus blocks, and the RocksDB state strictly read-only
/// (zero writes, zero WAL flush, zero migrations) without opening the DB read-write.
fn preflight_seed_db_read_only(
    db_dir: &Path,
    expected_config: &ChainConfig,
    require_blob: bool,
) -> eyre::Result<VerifiedSeedPreflight> {
    let meta_bytes = std::fs::read(seed_meta_path(db_dir)).map_err(|e| {
        eyre::eyre!(
            "missing PGO seed metadata at {} ({e}); refusing to open database (run --phase seed first)",
            seed_meta_path(db_dir).display()
        )
    })?;
    let seed_meta: PgoSeedMeta = serde_json::from_slice(&meta_bytes)
        .map_err(|e| eyre::eyre!("invalid PGO seed metadata: {e}"))?;
    if seed_meta.version != SEED_META_VERSION
        || seed_meta.chain_id != expected_config.chain_id
        || seed_meta.chain_config != *expected_config
    {
        return Err(eyre::eyre!(
            "PGO seed metadata mismatch at {} (version={}, chain_id={}); refusing to open DB",
            db_dir.display(),
            seed_meta.version,
            seed_meta.chain_id
        ));
    }

    let sst_before = count_sst_files(db_dir);
    let blob_before = count_blob_files(db_dir);
    if sst_before == 0 || (require_blob && blob_before == 0) {
        return Err(eyre::eyre!(
            "PGO train DB at {} lacks expected SST/BlobDB layout (sst_before={sst_before}, blob_before={blob_before}); run --phase seed first",
            db_dir.display()
        ));
    }

    let blocks = read_chain_file(&train_blocks_path(db_dir))
        .map_err(|e| eyre::eyre!("failed to read PGO training blocks: {e:#}"))?;
    if blocks.is_empty() {
        return Err(eyre::eyre!("empty PGO training block corpus"));
    }
    let mut expected_parent = seed_meta.seed_tip_hash;
    for (idx, block) in blocks.iter().enumerate() {
        let expected_num = seed_meta.seed_tip_number + 1 + idx as u64;
        if block.header.number != expected_num {
            return Err(eyre::eyre!(
                "PGO training corpus block at index {idx} has number {} (expected {expected_num})",
                block.header.number
            ));
        }
        if block.header.parent_hash != expected_parent {
            return Err(eyre::eyre!(
                "PGO training corpus block {} parent_hash {:#x} does not chain onto {expected_parent:#x}",
                block.header.number,
                block.header.parent_hash
            ));
        }
        validate_block_body(&block.header, &block.body, &ethrex_crypto::NativeCrypto).map_err(
            |e| {
                eyre::eyre!(
                    "PGO training corpus block {} failed body validation: {e:?}",
                    block.header.number
                )
            },
        )?;
        expected_parent = block.hash();
    }
    if expected_parent != seed_meta.final_block_hash {
        return Err(eyre::eyre!(
            "PGO training corpus final block hash {expected_parent:#x} does not match seed metadata {:#x}",
            seed_meta.final_block_hash
        ));
    }

    verify_pgo_seed_db_read_only(
        db_dir,
        seed_meta.chain_id,
        seed_meta.seed_tip_number,
        seed_meta.seed_tip_hash,
    )
    .map_err(|e| eyre::eyre!("read-only PGO seed DB verification failed: {e}"))?;

    Ok(VerifiedSeedPreflight {
        db_dir: db_dir.to_path_buf(),
        seed_meta,
        blocks,
        sst_before,
        blob_before,
    })
}

/// Opens a preflight-verified seed DB read-write, confirms the exclusive lock still sees
/// the exact seed tip with its state root already durable on disk (zero replay needed),
/// and constructs `Blockchain` with `FlatStateCache` guaranteed active.
async fn open_verified_seed_db(
    preflight: &VerifiedSeedPreflight,
) -> eyre::Result<(Store, Arc<Blockchain>)> {
    let mut store = Store::new_with_config(
        &preflight.db_dir,
        EngineType::EthrexDbPureRust,
        StoreConfig::default(),
    )?;
    store.load_initial_state().await?;
    if !store.flat_key_values_complete() {
        return Err(eyre::eyre!(
            "PGO train DB at {} must have flat_key_values_complete() == true",
            preflight.db_dir.display()
        ));
    }
    let latest_num = store.get_latest_block_number()?;
    if latest_num != preflight.seed_meta.seed_tip_number {
        return Err(eyre::eyre!(
            "PGO train DB tip changed to block {latest_num} after preflight (expected {})",
            preflight.seed_meta.seed_tip_number
        ));
    }
    let locked_tip_header = store
        .get_block_header(preflight.seed_meta.seed_tip_number)?
        .ok_or_else(|| {
            eyre::eyre!(
                "missing seed tip header {} after open",
                preflight.seed_meta.seed_tip_number
            )
        })?;
    let locked_tip_hash = locked_tip_header.hash();
    if locked_tip_hash != preflight.seed_meta.seed_tip_hash {
        return Err(eyre::eyre!(
            "PGO train DB tip hash {locked_tip_hash:#x} changed after preflight (expected {:#x})",
            preflight.seed_meta.seed_tip_hash
        ));
    }
    if !store.has_state_root(locked_tip_header.state_root)? {
        return Err(eyre::eyre!(
            "PGO seed tip block {} state root {:#x} is not persisted on disk; refusing to replay seed block during --phase train",
            preflight.seed_meta.seed_tip_number,
            locked_tip_header.state_root
        ));
    }
    store
        .set_chain_config(&preflight.seed_meta.chain_config)
        .await?;

    // Guarantee FlatStateCache is enabled even on constrained (<8 GiB) CI builders so the
    // profiled steady-state FlatStateCache path stays identical across build hosts.
    let mut bc = Blockchain::new(
        store.clone(),
        BlockchainOptions {
            r#type: BlockchainType::L1,
            perf_logs_enabled: true,
            mempool_prewarm_enabled: false,
            ..Default::default()
        },
    );
    if !store.flat_state_cache_budget().is_enabled() {
        bc = bc.with_flat_state_cache(FlatStateCacheBudget {
            slot_bytes: 64 * 1024 * 1024,
            account_bytes: 16 * 1024 * 1024,
        });
    }
    bc.preinitialize_merkle_pool();
    let blockchain = Arc::new(bc);
    Ok((store, blockchain))
}

/// Phase 2 (`--phase train`): preflights BOTH seeded SST-backed databases strictly read-only
/// (plus the supplied `--chain` fixture), then replays both with `fkv_complete == true`,
/// cold `HyperClockCache`, zero seed-tip replay, and `FlatStateCache` active:
/// 1. `<dir>/chain-db`: mainnet-mix Solidity fixture blocks `7..=24` (4 via Auth-RPC +
///    `PrewarmedTrieHandoff`, 14 via `add_block_pipeline_bounded_verified` at mainnet
///    `DB_COMMIT_THRESHOLD = 128`).
/// 2. `<dir>/sst-db`: 12 lean deep-SST + full-TCO + BlobDB + Engine API + `eth_call` blocks
///    (2 via Auth-RPC, 9 via `DB_COMMIT_THRESHOLD`, and 1 final block committed to disk).
async fn run_train(datadir: &Path, chain_path: &Path, base_genesis: Genesis) -> eyre::Result<()> {
    let t0 = Instant::now();

    // Preflight BOTH seeded databases AND the supplied `--chain` fixture strictly read-only
    // before opening or mutating either database.
    let chain_dir = chain_sub_dir(datadir);
    let sst_dir = sst_sub_dir(datadir);
    let mut sst_config = base_genesis.config;
    sst_config.chain_id = PGO_CHAIN_ID;

    let chain_pre = preflight_seed_db_read_only(&chain_dir, &base_genesis.config, false)?;
    let sst_pre = preflight_seed_db_read_only(&sst_dir, &sst_config, true)?;
    if sst_pre.blocks.len() != TRAIN_BLOCK_COUNT as usize {
        return Err(eyre::eyre!(
            "expected {TRAIN_BLOCK_COUNT} sst-db training blocks, found {}",
            sst_pre.blocks.len()
        ));
    }

    // Verify the full keccak digest of `--chain` matches the fixture recorded during `--phase seed`
    // so any modified, swapped, or missing `--chain` file fails closed before opening either DB.
    let expected_digest = chain_pre.seed_meta.chain_fixture_digest.ok_or_else(|| {
        eyre::eyre!("chain-db seed metadata is missing chain_fixture_digest; re-run --phase seed")
    })?;
    let raw_fixture = std::fs::read(chain_path).map_err(|e| {
        eyre::eyre!(
            "failed to read supplied --chain fixture {}: {e}",
            chain_path.display()
        )
    })?;
    let actual_digest = keccak(&raw_fixture);
    if actual_digest != expected_digest {
        return Err(eyre::eyre!(
            "supplied --chain fixture {} digest {actual_digest:#x} != seeded digest {expected_digest:#x}",
            chain_path.display()
        ));
    }

    // --- Part 1: SST-backed mainnet-mix Solidity fixture (`chain-db`) ---
    let (chain_store, chain_bc) = open_verified_seed_db(&chain_pre).await?;
    let (chain_engine, chain_pipeline) = chain_pre.blocks.split_at(CHAIN_ENGINE_API_BLOCKS);
    run_engine_api_pgo_training(chain_store.clone(), chain_bc.clone(), chain_engine, &[])
        .await
        .map_err(|e| eyre::eyre!("Engine API PGO training on chain-db failed: {e}"))?;
    let mut chain_pairs = Vec::with_capacity(chain_pipeline.len());
    for block in chain_pipeline {
        let num = block.header.number;
        let hash = block.hash();
        chain_bc.add_block_pipeline_bounded_verified(block.clone(), None, DB_COMMIT_THRESHOLD)?;
        chain_store.wait_for_persistence_idle().await?;
        chain_pairs.push((num, hash));
    }
    if let Some((head_num, head_hash)) = chain_pairs.last().copied() {
        chain_store
            .forkchoice_update(
                chain_pairs,
                head_num,
                head_hash,
                Some(head_num),
                Some(head_num),
            )
            .await?;
    }
    let chain_head_num = chain_store.get_latest_block_number()?;
    let chain_canonical_hash = chain_store
        .get_canonical_block_hash(chain_head_num)
        .await?
        .ok_or_else(|| eyre::eyre!("missing canonical hash for chain-db head {chain_head_num}"))?;
    if chain_canonical_hash != chain_pre.seed_meta.final_block_hash {
        return Err(eyre::eyre!(
            "chain-db canonical head hash {chain_canonical_hash:#x} != expected {:#x}",
            chain_pre.seed_meta.final_block_hash
        ));
    }
    let chain_fkv = chain_store.flat_key_values_complete();
    drop(chain_bc);
    chain_store.shutdown().await?;

    // --- Part 2: Deep multi-shard SST + BlobDB + full TCO + Engine API (`sst-db`) ---
    let (store, blockchain) = open_verified_seed_db(&sst_pre).await?;
    let (engine_blocks, pipeline_blocks) = sst_pre.blocks.split_at(ENGINE_API_TRAIN_BLOCKS);
    let secp = Secp256k1::new();
    let caller = address_from_key(&secp, &sender_key(0));
    let mut matrix_ro_calldata = vec![0u8; 64];
    matrix_ro_calldata[63] = 1; // read-only flag so eth_call executes full OpcodeMatrix under CANCEL_CALLBACK=2
    let eth_calls = vec![
        PgoEthCallTarget {
            from: caller,
            to: addr_opcode_matrix(),
            data: matrix_ro_calldata,
        },
        PgoEthCallTarget {
            from: caller,
            to: addr_router(),
            data: calldata_u256(7).to_vec(),
        },
        PgoEthCallTarget {
            from: caller,
            to: addr_precompiles(),
            data: Vec::new(),
        },
    ];
    run_engine_api_pgo_training(store.clone(), blockchain.clone(), engine_blocks, &eth_calls)
        .await
        .map_err(|e| eyre::eyre!("Engine API PGO training on sst-db failed: {e}"))?;

    let mut numbers_and_hashes = Vec::with_capacity(pipeline_blocks.len());
    let last_pipe_idx = pipeline_blocks.len().saturating_sub(1);
    for (idx, block) in pipeline_blocks.iter().enumerate() {
        let num = block.header.number;
        let hash = block.hash();
        if idx == 1
            && let Ok(Some(parent_hdr)) = store.get_block_header_by_hash(block.header.parent_hash)
        {
            ethrex_blockchain::prewarm::prewarm_block_for_pgo_training(
                &blockchain,
                &parent_hdr,
                &block.header,
                &block.body.transactions,
            );
        }
        // Use mainnet's DB_COMMIT_THRESHOLD for steady blocks and trigger a single disk
        // commit on the final block so commit_to_disk is covered without over-weighting it.
        let threshold = if idx == last_pipe_idx {
            0
        } else {
            DB_COMMIT_THRESHOLD
        };
        blockchain.add_block_pipeline_bounded_verified(block.clone(), None, threshold)?;
        store.wait_for_persistence_idle().await?;
        numbers_and_hashes.push((num, hash));
    }
    if let Some((head_num, head_hash)) = numbers_and_hashes.last().copied() {
        store
            .forkchoice_update(
                numbers_and_hashes,
                head_num,
                head_hash,
                Some(head_num),
                Some(head_num),
            )
            .await?;
    }

    let sst_head_num = store.get_latest_block_number()?;
    let sst_canonical_hash = store
        .get_canonical_block_hash(sst_head_num)
        .await?
        .ok_or_else(|| eyre::eyre!("missing canonical hash for sst-db head {sst_head_num}"))?;
    if sst_canonical_hash != sst_pre.seed_meta.final_block_hash {
        return Err(eyre::eyre!(
            "sst-db canonical head hash {sst_canonical_hash:#x} != expected {:#x}",
            sst_pre.seed_meta.final_block_hash
        ));
    }
    let sst_after = count_sst_files(&sst_dir);
    let blob_after = count_blob_files(&sst_dir);
    let fkv_complete = chain_fkv && store.flat_key_values_complete();
    drop(blockchain);
    store.shutdown().await?;

    info!(
        chain_blocks = chain_pre.blocks.len(),
        chain_final_block = chain_head_num,
        chain_final_hash = %format!("{chain_canonical_hash:#x}"),
        chain_sst_before = chain_pre.sst_before,
        blocks = sst_pre.blocks.len(),
        final_block = sst_head_num,
        final_hash = %format!("{sst_canonical_hash:#x}"),
        sst_before = sst_pre.sst_before,
        sst_after,
        blob_before = sst_pre.blob_before,
        blob_after,
        fkv_complete,
        seconds = t0.elapsed().as_secs_f64(),
        "PGO train completed"
    );
    Ok(())
}

pub async fn run_pgo_train(
    datadir: &Path,
    chain_path: &Path,
    base_genesis: Genesis,
    phase: PgoTrainPhase,
) -> eyre::Result<()> {
    match phase {
        PgoTrainPhase::Seed => run_seed(datadir, chain_path, base_genesis).await,
        PgoTrainPhase::Train => run_train(datadir, chain_path, base_genesis).await,
        PgoTrainPhase::All => {
            run_seed(datadir, chain_path, base_genesis.clone()).await?;
            run_train(datadir, chain_path, base_genesis).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pgo_contracts_assemble_cleanly() {
        let secp = Secp256k1::new();
        assert!(!build_opcode_matrix_code().is_empty());
        assert!(!build_token_code().is_empty());
        assert!(!build_reverter_code().is_empty());
        assert!(!build_pool_code().is_empty());
        assert!(!build_proxy_code().is_empty());
        assert!(!build_router_code().is_empty());
        assert!(!build_storage_shard_code(0).is_empty());
        assert!(!build_delegate_target_code().is_empty());
        assert!(!build_factory_code().is_empty());
        assert!(!build_precompile_suite_code(&secp).is_empty());
    }

    #[test]
    fn claim_fresh_seed_dir_rejects_non_empty_and_duplicate_claims() {
        let guard = TempDirGuard::create_unique("ethrex-pgo-seed-test").expect("temp dir");
        // Fresh child is accepted and claimed atomically.
        let fresh = guard.path().join("fresh");
        claim_fresh_seed_dir(&fresh).expect("fresh dir should pass");
        assert!(seed_lock_path(&fresh).exists());
        // Second claim on the same directory must fail closed.
        assert!(claim_fresh_seed_dir(&fresh).is_err());

        // Pre-existing non-empty directory must be rejected.
        let populated = guard.path().join("populated");
        std::fs::create_dir(&populated).expect("create populated dir");
        std::fs::write(populated.join("sentinel"), b"keep").expect("write sentinel");
        assert!(claim_fresh_seed_dir(&populated).is_err());
    }
}
