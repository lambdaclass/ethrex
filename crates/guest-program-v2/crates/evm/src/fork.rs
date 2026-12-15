//! Fork rules as compile-time constants: each fork is a zero-sized type implementing [`Fork`],
//! and the interpreter is generic over it, so a hot path sees its fork's constants inlined and
//! never checks the fork at run time.

use primitives::Address;

use crate::precompiles::Precompile;

/// A set of opcode bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpcodeSet([u64; 4]);

impl OpcodeSet {
    /// Every byte in `ranges`, each an inclusive `(first, last)` pair.
    pub const fn from_ranges(ranges: &[(u8, u8)]) -> Self {
        let mut words = [0u64; 4];
        let mut index = 0;
        while index < ranges.len() {
            let (first, last) = ranges[index];
            let mut op = first as usize;
            while op <= last as usize {
                words[op / 64] |= 1 << (op % 64);
                op += 1;
            }
            index += 1;
        }
        Self(words)
    }

    pub const fn contains(&self, op: u8) -> bool {
        (self.0[op as usize / 64] >> (op % 64)) & 1 == 1
    }

    pub const fn len(&self) -> u32 {
        self.0[0].count_ones()
            + self.0[1].count_ones()
            + self.0[2].count_ones()
            + self.0[3].count_ones()
    }

    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What the interpreter and the transaction layer need to know about a fork. Gas names follow
/// `vm/gas.py:GasCosts` and `StateGasCosts`, limits `transactions.py` and `vm/interpreter.py`.
pub trait Fork: 'static {
    /// The opcodes of `vm/instructions/__init__.py:Ops`. Any other byte is `InvalidOpcode`.
    const OPCODES: OpcodeSet;

    const GAS_BASE: u64;
    const GAS_VERY_LOW: u64;
    const GAS_LOW: u64;
    const GAS_MID: u64;
    const GAS_HIGH: u64;
    const GAS_JUMPDEST: u64;
    const GAS_EXP_BASE: u64;
    const GAS_EXP_PER_BYTE: u64;
    const GAS_COPY_PER_WORD: u64;
    const GAS_MEMORY_PER_WORD: u64;
    const GAS_BLOCKHASH: u64;
    const GAS_KECCAK256: u64;
    const GAS_KECCAK256_PER_WORD: u64;
    const GAS_LOG: u64;
    const GAS_LOG_TOPIC: u64;
    const GAS_LOG_DATA_PER_BYTE: u64;

    const GAS_WARM_ACCESS: u64;
    const GAS_COLD_ACCOUNT_ACCESS: u64;
    const GAS_COLD_STORAGE_ACCESS: u64;
    /// What EXTCODESIZE and EXTCODECOPY add for reading the code (EIP-8038).
    const GAS_CODE_READ: u64;
    const GAS_STORAGE_WRITE: u64;
    /// What an SSTORE pays to set a slot from zero, and to change a nonzero one, beyond its
    /// access (EIP-2200's `STORAGE_SET`, EIP-2929's `COLD_STORAGE_WRITE` less a cold access).
    /// Amsterdam has neither: EIP-8038 charges `GAS_STORAGE_WRITE` and EIP-8037 state gas.
    const GAS_STORAGE_SET: u64;
    const GAS_COLD_STORAGE_WRITE: u64;
    const GAS_CALL_STIPEND: u64;
    const GAS_ACCOUNT_WRITE: u64;
    /// What a CALL or CALLCODE that moves value adds; the stipend comes back if unused.
    const GAS_CALL_VALUE: u64;
    const GAS_SELFDESTRUCT: u64;
    /// What a value sent to an account that is not alive, or a self-destruct's balance moved to
    /// one, pays to create it (`NEW_ACCOUNT`). Amsterdam: 0, EIP-8037 charges state gas instead.
    const GAS_NEW_ACCOUNT: u64;
    const GAS_TLOAD: u64;
    const GAS_TSTORE: u64;
    const REFUND_STORAGE_CLEAR: i64;
    /// What an authorization refunds when its authority exists (`PER_EMPTY_ACCOUNT_COST -
    /// PER_AUTH_BASE_COST`, EIP-7702). Amsterdam: 0, it charges what the authority needs instead.
    const REFUND_AUTH_EXISTING_ACCOUNT: i64;

    /// EIP-8037 state gas: a new account, a slot set from zero, a new delegation indicator.
    const STATE_GAS_NEW_ACCOUNT: u64;
    const STATE_GAS_STORAGE_SET: u64;
    const STATE_GAS_AUTH_BASE: u64;
    /// State gas per byte of deployed code.
    const STATE_GAS_PER_CODE_BYTE: u64;

    const TX_BASE: u64;
    const TX_VALUE_COST: u64;
    const TX_DATA_TOKEN_STANDARD: u64;
    const TX_DATA_TOKEN_FLOOR: u64;
    const TX_ACCESS_LIST_ADDRESS: u64;
    const TX_ACCESS_LIST_STORAGE_KEY: u64;
    const ACCESS_LIST_ADDRESS_FLOOR_TOKENS: u64;
    const ACCESS_LIST_STORAGE_KEY_FLOOR_TOKENS: u64;
    const GAS_CREATE_ACCESS: u64;
    const GAS_CODE_INIT_PER_WORD: u64;
    /// What a deployment pays per byte of the code it leaves (`CODE_DEPOSIT_PER_BYTE`), and per
    /// word for hashing it (EIP-8038). Amsterdam's per-byte cost is state gas.
    const GAS_CODE_DEPOSIT_PER_BYTE: u64;
    const GAS_CODE_HASH_PER_WORD: u64;
    const EXECUTION_PER_AUTH_BASE_COST: u64;
    /// The execution gas a transaction may spend (EIP-7825).
    const TX_MAX_GAS_LIMIT: u64;
    /// The largest gas limit a transaction may carry.
    const TX_MAX_TOTAL_GAS_LIMIT: u64;
    const MAX_INIT_CODE_SIZE: usize;
    /// The longest code a deployment may leave.
    const MAX_CODE_SIZE: usize;
    const BLOB_COUNT_LIMIT: usize;
    const GAS_PER_BLOB: u64;
    const MAX_BLOB_GAS_PER_BLOCK: u64;
    /// The blob schedule (`vm/gas.py`): blobs a block targets and allows, and the denominator
    /// of the blob base fee.
    const BLOB_SCHEDULE_TARGET: u64;
    const BLOB_SCHEDULE_MAX: u64;
    const BLOB_BASE_FEE_UPDATE_FRACTION: u64;

    /// EIP-2780: the intrinsic cost leaves out what depends on state, which the top frame
    /// charges (a value to a new account, a delegated target's access, each authorization's
    /// account write), and a system call runs through the same top frame, warm sets included
    /// (`create_evm`). Without it, BPO2's rules: EIP-7623's intrinsic cost with 25,000 per
    /// authorization, refunded in part for an authority that exists, a delegated target
    /// resolved for free (`prepare_message`, `process_message_call`), and a system call that
    /// starts with no address warm (`process_unchecked_system_transaction`).
    const TOP_FRAME_CHARGES: bool;
    /// EIP-7778: the block counts each transaction's gas before refunds. Without it, after
    /// refunds and the calldata floor, as the receipts count it.
    const BLOCK_GAS_BEFORE_REFUNDS: bool;
    /// EIP-7708: value moved inside the EVM between two accounts logs a transfer.
    const TRANSFER_LOGS: bool;
    /// EIP-7928: the block records its access list (`block_access_lists.py`).
    const BLOCK_ACCESS_LIST: bool;
    /// EIP-8282: after the withdrawal and consolidation requests, the block makes two more
    /// checked system calls, for builder deposits and exits (request types 0x03 and 0x04).
    const BUILDER_REQUESTS: bool;
    /// Before EIP-8246: a SELFDESTRUCT of a contract created in the same transaction burns its
    /// balance, and the transaction then destroys the account. With it, the account keeps its
    /// balance.
    const SELFDESTRUCT_BURNS: bool;
    /// BPO2's order (`bpo2/vm/instructions/storage.py`, `system.py`): SSTORE reads its slot
    /// after the stipend sentry and before its charge and the static check; the CALL family and
    /// SELFDESTRUCT read their targets before their gas and static checks. Without it,
    /// Amsterdam's (`vm/instructions/storage.py:sstore`, `system.py`): the static check and the
    /// state-independent `check_gas` come first.
    const READS_BEFORE_CHECKS: bool;

    /// The precompile at `address`, if `PRE_COMPILED_CONTRACTS` holds one.
    fn precompile(address: &Address) -> Option<Precompile>;

    /// Whether `address` is in `PRE_COMPILED_CONTRACTS`.
    fn is_precompile(address: &Address) -> bool {
        Self::precompile(address).is_some()
    }
}

/// Amsterdam (schema 0x1501), `src/ethereum/forks/amsterdam/` at `tests-zkevm@v21.0.7`.
pub struct Amsterdam;

impl Fork for Amsterdam {
    const OPCODES: OpcodeSet = OpcodeSet::from_ranges(&[
        (0x00, 0x0b), // STOP, ADD .. SIGNEXTEND
        (0x10, 0x1e), // LT .. CLZ
        (0x20, 0x20), // KECCAK
        (0x30, 0x4b), // ADDRESS .. SLOTNUM
        (0x50, 0x5f), // POP .. PUSH0
        (0x60, 0x7f), // PUSH1 .. PUSH32
        (0x80, 0x9f), // DUP1 .. SWAP16
        (0xa0, 0xa4), // LOG0 .. LOG4
        (0xe6, 0xe8), // DUPN, SWAPN, EXCHANGE
        (0xf0, 0xf5), // CREATE .. CREATE2
        (0xfa, 0xfa), // STATICCALL
        (0xfd, 0xfd), // REVERT
        (0xff, 0xff), // SELFDESTRUCT
    ]);

    const GAS_BASE: u64 = 2;
    const GAS_VERY_LOW: u64 = 3;
    const GAS_LOW: u64 = 5;
    const GAS_MID: u64 = 8;
    const GAS_HIGH: u64 = 10;
    const GAS_JUMPDEST: u64 = 1;
    const GAS_EXP_BASE: u64 = 10;
    const GAS_EXP_PER_BYTE: u64 = 50;
    const GAS_COPY_PER_WORD: u64 = 3;
    const GAS_MEMORY_PER_WORD: u64 = 3;
    const GAS_BLOCKHASH: u64 = 20;
    const GAS_KECCAK256: u64 = 30;
    const GAS_KECCAK256_PER_WORD: u64 = 6;
    const GAS_LOG: u64 = 375;
    const GAS_LOG_TOPIC: u64 = 375;
    const GAS_LOG_DATA_PER_BYTE: u64 = 8;

    const GAS_WARM_ACCESS: u64 = 100;
    const GAS_COLD_ACCOUNT_ACCESS: u64 = 3_000;
    const GAS_COLD_STORAGE_ACCESS: u64 = 2_100;
    /// `WARM_ACCESS`.
    const GAS_CODE_READ: u64 = 100;
    const GAS_STORAGE_WRITE: u64 = 10_000;
    const GAS_STORAGE_SET: u64 = 0;
    const GAS_COLD_STORAGE_WRITE: u64 = 0;
    const GAS_CALL_STIPEND: u64 = 2_300;
    const GAS_ACCOUNT_WRITE: u64 = 9_000;
    /// `ACCOUNT_WRITE + CALL_STIPEND`.
    const GAS_CALL_VALUE: u64 = 9_000 + 2_300;
    const GAS_SELFDESTRUCT: u64 = 5_000;
    const GAS_NEW_ACCOUNT: u64 = 0;
    const GAS_TLOAD: u64 = 100;
    const GAS_TSTORE: u64 = 100;
    /// `(STORAGE_WRITE + COLD_STORAGE_ACCESS) * 4800 // 5000`.
    const REFUND_STORAGE_CLEAR: i64 = 11_616;
    const REFUND_AUTH_EXISTING_ACCOUNT: i64 = 0;

    /// 120, 64 and 23 state bytes at `COST_PER_STATE_BYTE = 1530`.
    const STATE_GAS_NEW_ACCOUNT: u64 = 120 * 1_530;
    const STATE_GAS_STORAGE_SET: u64 = 64 * 1_530;
    const STATE_GAS_AUTH_BASE: u64 = 23 * 1_530;
    /// `COST_PER_STATE_BYTE`.
    const STATE_GAS_PER_CODE_BYTE: u64 = 1_530;

    const TX_BASE: u64 = 12_000;
    const TX_VALUE_COST: u64 = 6_000;
    const TX_DATA_TOKEN_STANDARD: u64 = 4;
    const TX_DATA_TOKEN_FLOOR: u64 = 16;
    const TX_ACCESS_LIST_ADDRESS: u64 = 3_000 - 100;
    const TX_ACCESS_LIST_STORAGE_KEY: u64 = 2_100 - 100;
    const ACCESS_LIST_ADDRESS_FLOOR_TOKENS: u64 = 80;
    const ACCESS_LIST_STORAGE_KEY_FLOOR_TOKENS: u64 = 128;
    /// `ACCOUNT_WRITE + COLD_ACCOUNT_ACCESS`.
    const GAS_CREATE_ACCESS: u64 = 9_000 + 3_000;
    const GAS_CODE_INIT_PER_WORD: u64 = 2;
    const GAS_CODE_DEPOSIT_PER_BYTE: u64 = 0;
    /// `OPCODE_KECCAK256_PER_WORD`.
    const GAS_CODE_HASH_PER_WORD: u64 = 6;
    /// `AUTH_TUPLE_BYTES * TX_DATA_TOKEN_FLOOR + PRECOMPILE_ECRECOVER + COLD_ACCOUNT_ACCESS + 2 *
    /// WARM_ACCESS`.
    const EXECUTION_PER_AUTH_BASE_COST: u64 = 101 * 16 + 3_000 + 3_000 + 2 * 100;
    const TX_MAX_GAS_LIMIT: u64 = 16_777_216;
    const TX_MAX_TOTAL_GAS_LIMIT: u64 = 4_294_967_295;
    /// `2 * MAX_CODE_SIZE`.
    const MAX_INIT_CODE_SIZE: usize = 2 * 0x10000;
    /// `0x10000` (EIP-7954).
    const MAX_CODE_SIZE: usize = 0x10000;
    const BLOB_COUNT_LIMIT: usize = 6;
    const GAS_PER_BLOB: u64 = 1 << 17;
    /// `BLOB_SCHEDULE_MAX * GAS_PER_BLOB`.
    const MAX_BLOB_GAS_PER_BLOCK: u64 = 21 << 17;
    const BLOB_SCHEDULE_TARGET: u64 = 14;
    const BLOB_SCHEDULE_MAX: u64 = 21;
    const BLOB_BASE_FEE_UPDATE_FRACTION: u64 = 11_684_671;

    const TOP_FRAME_CHARGES: bool = true;
    const BLOCK_GAS_BEFORE_REFUNDS: bool = true;
    const TRANSFER_LOGS: bool = true;
    const BLOCK_ACCESS_LIST: bool = true;
    const BUILDER_REQUESTS: bool = true;
    const SELFDESTRUCT_BURNS: bool = false;
    const READS_BEFORE_CHECKS: bool = false;

    /// The precompile at `address`: 0x01..=0x11 and P256VERIFY at 0x100
    /// (`vm/precompiled_contracts/mapping.py`).
    fn precompile(address: &Address) -> Option<Precompile> {
        Precompile::at(address)
    }
}

/// Osaka's rules (`src/ethereum/forks/osaka/` and `bpo2/` at `tests-zkevm@v21.0.7`, which
/// differ only in the blob schedule) with the blob schedule `TARGET`, `MAX` and
/// `UPDATE_FRACTION`: Amsterdam's opcodes without SLOTNUM, DUPN, SWAPN and EXCHANGE, one gas
/// dimension, the gas costs before EIP-8038, and none of EIP-2780, 7708, 7778, 7928, 8246 and
/// 8282.
pub struct OsakaRules<const TARGET: u64, const MAX: u64, const UPDATE_FRACTION: u64>;

/// BPO2 (schema 0x1401, mainnet), `src/ethereum/forks/bpo2/`.
pub type Bpo2 = OsakaRules<14, 21, 11_684_671>;

/// Osaka, `src/ethereum/forks/osaka/`: BPO2's rules with Osaka's blob schedule. Test-only, it
/// runs Osaka's state and blockchain tests as BPO2's oracle; no schema id selects it.
pub type Osaka = OsakaRules<6, 9, 5_007_716>;

impl<const TARGET: u64, const MAX: u64, const UPDATE_FRACTION: u64> Fork
    for OsakaRules<TARGET, MAX, UPDATE_FRACTION>
{
    const OPCODES: OpcodeSet = OpcodeSet::from_ranges(&[
        (0x00, 0x0b), // STOP, ADD .. SIGNEXTEND
        (0x10, 0x1e), // LT .. CLZ
        (0x20, 0x20), // KECCAK
        (0x30, 0x4a), // ADDRESS .. BLOBBASEFEE
        (0x50, 0x5f), // POP .. PUSH0
        (0x60, 0x7f), // PUSH1 .. PUSH32
        (0x80, 0x9f), // DUP1 .. SWAP16
        (0xa0, 0xa4), // LOG0 .. LOG4
        (0xf0, 0xf5), // CREATE .. CREATE2
        (0xfa, 0xfa), // STATICCALL
        (0xfd, 0xfd), // REVERT
        (0xff, 0xff), // SELFDESTRUCT
    ]);

    const GAS_BASE: u64 = 2;
    const GAS_VERY_LOW: u64 = 3;
    const GAS_LOW: u64 = 5;
    const GAS_MID: u64 = 8;
    const GAS_HIGH: u64 = 10;
    const GAS_JUMPDEST: u64 = 1;
    const GAS_EXP_BASE: u64 = 10;
    const GAS_EXP_PER_BYTE: u64 = 50;
    const GAS_COPY_PER_WORD: u64 = 3;
    const GAS_MEMORY_PER_WORD: u64 = 3;
    const GAS_BLOCKHASH: u64 = 20;
    const GAS_KECCAK256: u64 = 30;
    const GAS_KECCAK256_PER_WORD: u64 = 6;
    const GAS_LOG: u64 = 375;
    const GAS_LOG_TOPIC: u64 = 375;
    const GAS_LOG_DATA_PER_BYTE: u64 = 8;

    const GAS_WARM_ACCESS: u64 = 100;
    const GAS_COLD_ACCOUNT_ACCESS: u64 = 2_600;
    const GAS_COLD_STORAGE_ACCESS: u64 = 2_100;
    const GAS_CODE_READ: u64 = 0;
    const GAS_STORAGE_WRITE: u64 = 0;
    const GAS_STORAGE_SET: u64 = 20_000;
    const GAS_COLD_STORAGE_WRITE: u64 = 5_000;
    const GAS_CALL_STIPEND: u64 = 2_300;
    const GAS_ACCOUNT_WRITE: u64 = 0;
    const GAS_CALL_VALUE: u64 = 9_000;
    const GAS_SELFDESTRUCT: u64 = 5_000;
    const GAS_NEW_ACCOUNT: u64 = 25_000;
    const GAS_TLOAD: u64 = 100;
    const GAS_TSTORE: u64 = 100;
    const REFUND_STORAGE_CLEAR: i64 = 4_800;
    /// `AUTH_PER_EMPTY_ACCOUNT - REFUND_AUTH_PER_EXISTING_ACCOUNT`, as `set_delegation` adds it.
    const REFUND_AUTH_EXISTING_ACCOUNT: i64 = 25_000 - 12_500;

    const STATE_GAS_NEW_ACCOUNT: u64 = 0;
    const STATE_GAS_STORAGE_SET: u64 = 0;
    const STATE_GAS_AUTH_BASE: u64 = 0;
    const STATE_GAS_PER_CODE_BYTE: u64 = 0;

    const TX_BASE: u64 = 21_000;
    const TX_VALUE_COST: u64 = 0;
    const TX_DATA_TOKEN_STANDARD: u64 = 4;
    const TX_DATA_TOKEN_FLOOR: u64 = 10;
    const TX_ACCESS_LIST_ADDRESS: u64 = 2_400;
    const TX_ACCESS_LIST_STORAGE_KEY: u64 = 1_900;
    const ACCESS_LIST_ADDRESS_FLOOR_TOKENS: u64 = 0;
    const ACCESS_LIST_STORAGE_KEY_FLOOR_TOKENS: u64 = 0;
    /// `TX_CREATE` and `OPCODE_CREATE_BASE`.
    const GAS_CREATE_ACCESS: u64 = 32_000;
    const GAS_CODE_INIT_PER_WORD: u64 = 2;
    const GAS_CODE_DEPOSIT_PER_BYTE: u64 = 200;
    const GAS_CODE_HASH_PER_WORD: u64 = 0;
    /// `AUTH_PER_EMPTY_ACCOUNT`.
    const EXECUTION_PER_AUTH_BASE_COST: u64 = 25_000;
    const TX_MAX_GAS_LIMIT: u64 = 16_777_216;
    /// `validate_transaction` refuses a gas limit past `TX_MAX_GAS_LIMIT` itself.
    const TX_MAX_TOTAL_GAS_LIMIT: u64 = 16_777_216;
    /// `2 * MAX_CODE_SIZE`.
    const MAX_INIT_CODE_SIZE: usize = 2 * 0x6000;
    const MAX_CODE_SIZE: usize = 0x6000;
    const BLOB_COUNT_LIMIT: usize = 6;
    const GAS_PER_BLOB: u64 = 1 << 17;
    const MAX_BLOB_GAS_PER_BLOCK: u64 = MAX << 17;
    const BLOB_SCHEDULE_TARGET: u64 = TARGET;
    const BLOB_SCHEDULE_MAX: u64 = MAX;
    const BLOB_BASE_FEE_UPDATE_FRACTION: u64 = UPDATE_FRACTION;

    const TOP_FRAME_CHARGES: bool = false;
    const BLOCK_GAS_BEFORE_REFUNDS: bool = false;
    const TRANSFER_LOGS: bool = false;
    const BLOCK_ACCESS_LIST: bool = false;
    const BUILDER_REQUESTS: bool = false;
    const SELFDESTRUCT_BURNS: bool = true;
    const READS_BEFORE_CHECKS: bool = true;

    /// The same 18 as Amsterdam's, at the same costs.
    fn precompile(address: &Address) -> Option<Precompile> {
        Precompile::at(address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amsterdam_has_the_153_opcodes_of_the_spec() {
        let opcodes = Amsterdam::OPCODES;
        // `vm/instructions/__init__.py:Ops`: 153 opcodes in Amsterdam; 0xFE (INVALID) and every
        // unassigned byte are not in `Ops`.
        assert_eq!(opcodes.len(), 153);
        for op in [
            0x00, 0x0b, 0x1e, 0x20, 0x4b, 0x5b, 0x5f, 0x7f, 0x9f, 0xa4, 0xe6, 0xe8, 0xf5, 0xfa,
            0xfd, 0xff,
        ] {
            assert!(opcodes.contains(op), "{op:#04x}");
        }
        for op in [
            0x0c, 0x0f, 0x1f, 0x21, 0x2f, 0x4c, 0x4f, 0xa5, 0xe5, 0xe9, 0xef, 0xf6, 0xf9, 0xfb,
            0xfc, 0xfe,
        ] {
            assert!(!opcodes.contains(op), "{op:#04x}");
        }
    }

    #[test]
    fn amsterdam_derived_constants_match_the_spec() {
        // `vm/gas.py` at tests-zkevm@v21.0.7: 1530 per state byte, the EIP-7702 base cost, the
        // EIP-3529 clear refund and the EIP-7825 cap.
        assert_eq!(Amsterdam::STATE_GAS_NEW_ACCOUNT, 183_600);
        assert_eq!(Amsterdam::STATE_GAS_STORAGE_SET, 97_920);
        assert_eq!(Amsterdam::STATE_GAS_AUTH_BASE, 35_190);
        assert_eq!(Amsterdam::EXECUTION_PER_AUTH_BASE_COST, 7_816);
        assert_eq!(
            Amsterdam::REFUND_STORAGE_CLEAR,
            (10_000 + 2_100) * 4_800 / 5_000
        );
        assert_eq!(Amsterdam::TX_MAX_GAS_LIMIT, 1 << 24);
        assert_eq!(Amsterdam::TX_MAX_TOTAL_GAS_LIMIT, u64::from(u32::MAX));
        assert_eq!(Amsterdam::MAX_BLOB_GAS_PER_BLOCK, 2_752_512);
    }

    #[test]
    fn amsterdam_call_and_create_constants_match_the_spec() {
        // `vm/interpreter.py` and `vm/gas.py:GasCosts`: EIP-7954's code and initcode limits,
        // `CALL_VALUE` and the code deposit's 1,530 per state byte.
        assert_eq!(Amsterdam::MAX_CODE_SIZE, 65_536);
        assert_eq!(Amsterdam::MAX_INIT_CODE_SIZE, 131_072);
        assert_eq!(Amsterdam::GAS_CALL_VALUE, 11_300);
        assert_eq!(Amsterdam::GAS_SELFDESTRUCT, 5_000);
        assert_eq!(
            Amsterdam::STATE_GAS_PER_CODE_BYTE * 120,
            Amsterdam::STATE_GAS_NEW_ACCOUNT
        );
    }

    #[test]
    fn the_precompiles_are_0x01_to_0x11_and_0x100() {
        let at = |value: u16| {
            let mut address = [0u8; 20];
            address[18..].copy_from_slice(&value.to_be_bytes());
            Address(address)
        };
        let precompiles: Vec<u16> = (0..=0x200)
            .filter(|value| Amsterdam::is_precompile(&at(*value)))
            .collect();
        let mut expected: Vec<u16> = (0x01..=0x11).collect();
        expected.push(0x100);
        assert_eq!(precompiles, expected);
        let mut high = at(0x01);
        high.0[0] = 1;
        assert!(!Amsterdam::is_precompile(&high));
    }

    #[test]
    fn bpo2_has_amsterdams_opcodes_but_four() {
        // SLOTNUM (EIP-7843) and DUPN, SWAPN, EXCHANGE (EIP-8024) are Amsterdam's: 149 opcodes in
        // `bpo2/vm/instructions/__init__.py:Ops`.
        assert_eq!(Bpo2::OPCODES.len(), 149);
        for op in 0..=255u8 {
            let amsterdam_only = matches!(op, 0x4b | 0xe6..=0xe8);
            assert_eq!(
                Bpo2::OPCODES.contains(op),
                Amsterdam::OPCODES.contains(op) && !amsterdam_only,
                "{op:#04x}"
            );
        }
        assert_eq!(Osaka::OPCODES, Bpo2::OPCODES);
    }

    #[test]
    fn bpo2_constants_match_the_spec() {
        // `bpo2/vm/gas.py:GasCosts`, `bpo2/vm/interpreter.py` and `bpo2/fork.py` at
        // tests-zkevm@v21.0.7.
        assert_eq!(Bpo2::GAS_COLD_ACCOUNT_ACCESS, 2_600);
        assert_eq!(
            (Bpo2::GAS_STORAGE_SET, Bpo2::GAS_COLD_STORAGE_WRITE),
            (20_000, 5_000)
        );
        assert_eq!(
            (Bpo2::GAS_CALL_VALUE, Bpo2::GAS_NEW_ACCOUNT),
            (9_000, 25_000)
        );
        assert_eq!(Bpo2::REFUND_STORAGE_CLEAR, 4_800);
        assert_eq!(Bpo2::REFUND_AUTH_EXISTING_ACCOUNT, 12_500);
        assert_eq!(
            (Bpo2::MAX_CODE_SIZE, Bpo2::MAX_INIT_CODE_SIZE),
            (24_576, 49_152)
        );
        assert_eq!(Bpo2::GAS_CODE_DEPOSIT_PER_BYTE, 200);
        assert_eq!(Bpo2::TX_MAX_TOTAL_GAS_LIMIT, 1 << 24);
        assert_eq!(Bpo2::MAX_BLOB_GAS_PER_BLOCK, 21 * (1 << 17));
        for state_gas in [
            Bpo2::STATE_GAS_NEW_ACCOUNT,
            Bpo2::STATE_GAS_STORAGE_SET,
            Bpo2::STATE_GAS_AUTH_BASE,
            Bpo2::STATE_GAS_PER_CODE_BYTE,
        ] {
            assert_eq!(state_gas, 0);
        }
    }

    #[test]
    fn osaka_is_bpo2_with_osakas_blob_schedule() {
        // `osaka/vm/gas.py` against `bpo2/vm/gas.py`: target 6 vs 14, max 9 vs 21, update
        // fraction 5,007,716 vs 11,684,671.
        assert_eq!(
            (
                Osaka::BLOB_SCHEDULE_TARGET,
                Osaka::BLOB_SCHEDULE_MAX,
                Osaka::BLOB_BASE_FEE_UPDATE_FRACTION,
                Osaka::MAX_BLOB_GAS_PER_BLOCK
            ),
            (6, 9, 5_007_716, 9 << 17)
        );
        assert_eq!(
            (
                Bpo2::BLOB_SCHEDULE_TARGET,
                Bpo2::BLOB_SCHEDULE_MAX,
                Bpo2::BLOB_BASE_FEE_UPDATE_FRACTION
            ),
            (14, 21, 11_684_671)
        );
        assert_eq!(
            (
                Amsterdam::BLOB_SCHEDULE_TARGET,
                Amsterdam::BLOB_SCHEDULE_MAX,
                Amsterdam::BLOB_BASE_FEE_UPDATE_FRACTION
            ),
            (14, 21, 11_684_671)
        );
    }

    #[test]
    fn opcode_sets_cover_whole_ranges() {
        let set = OpcodeSet::from_ranges(&[(0x3f, 0x41), (0xff, 0xff)]);
        assert_eq!(set.len(), 4);
        assert!(set.contains(0x3f) && set.contains(0x40) && set.contains(0x41));
        assert!(set.contains(0xff) && !set.contains(0x42) && !set.contains(0xfe));
        assert!(OpcodeSet::from_ranges(&[]).is_empty());
    }
}
