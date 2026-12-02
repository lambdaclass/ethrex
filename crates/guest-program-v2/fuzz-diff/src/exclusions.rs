//! Case shapes where an oracle is wrong per the spec, each with the spec's evidence. An exclusion
//! drops one oracle's disagreement with the guest's EVM on that shape and nothing else, and
//! `run::evaluate` lets it stand only where another oracle that reports the excluded fields agrees
//! with the guest's EVM outright, or else the spec does on that very case, so it cannot hide a
//! mistake of the guest's EVM. Every exclusion is counted in the run's summary. An oracle with two
//! known mistakes on one case differs from the guest's EVM in two fields; each field is judged on
//! its own, and the disagreement is excluded only when every field has an exclusion of that oracle.
//!
//! Most cover which exceptional halt an oracle names, where gas, state and output agree. An
//! exclusion may also cover a specific oracle bug proven against the spec, when it takes the
//! narrowest shape that bug has, is counted, is unit-tested against the real oracle, and is
//! vouched for by another oracle or the spec as above.

use primitives::Address;

use crate::bal::AccountBal;
use crate::case::{Case, CaseFork, hex};
use crate::outcome::{Difference, HaltKind, Outcome, Status};

pub struct Exclusion {
    pub oracle: &'static str,
    pub name: &'static str,
    /// Where the spec says what the guest's EVM does.
    pub evidence: &'static str,
    pub applies: fn(&Case, &Outcome, &Outcome, &[Difference]) -> bool,
}

/// Only the status differs, the guest's EVM halting with `ours` and the oracle with `theirs`.
fn only_halt_kind(
    ours: &Outcome,
    theirs: &Outcome,
    differences: &[Difference],
    ours_kind: HaltKind,
    theirs_kind: HaltKind,
) -> bool {
    differences.len() == 1
        && differences[0].field == "status"
        && ours.status == Status::Halt(ours_kind)
        && theirs.status == Status::Halt(theirs_kind)
}

fn invalid_immediate(
    _: &Case,
    ours: &Outcome,
    theirs: &Outcome,
    differences: &[Difference],
) -> bool {
    only_halt_kind(
        ours,
        theirs,
        differences,
        HaltKind::InvalidParameter,
        HaltKind::InvalidOpcode,
    )
}

const INVALID_IMMEDIATE_EVIDENCE: &str = "vm/stack.py decode_single and decode_pair raise \
    InvalidParameter for an immediate in 91..=127 (DUPN, SWAPN) or 82..=127 (EXCHANGE); \
    vm/instructions/stack.py dupn, swapn and exchange call them. The oracle names the same \
    exceptional halt InvalidOpcode; gas, state and output agree.";

fn huge_memory(_: &Case, ours: &Outcome, theirs: &Outcome, differences: &[Difference]) -> bool {
    ["VeryLargeNumber", "OutOfBounds"].into_iter().any(|name| {
        only_halt_kind(
            ours,
            theirs,
            differences,
            HaltKind::OutOfGas,
            HaltKind::Other(name.into()),
        )
    })
}

fn dup_underflow(_: &Case, ours: &Outcome, theirs: &Outcome, differences: &[Difference]) -> bool {
    only_halt_kind(
        ours,
        theirs,
        differences,
        HaltKind::StackUnderflow,
        HaltKind::StackOverflow,
    )
}

fn underflow_before_gas(
    _: &Case,
    ours: &Outcome,
    theirs: &Outcome,
    differences: &[Difference],
) -> bool {
    only_halt_kind(
        ours,
        theirs,
        differences,
        HaltKind::StackUnderflow,
        HaltKind::OutOfGas,
    )
}

const UNDERFLOW_BEFORE_GAS_EVIDENCE: &str = "Most instructions pop their operands before they \
    charge gas: vm/instructions/arithmetic.py (add .. signextend, exp), bitwise.py, \
    comparison.py, memory.py (mstore, mstore8, mload, mcopy), storage.py (sload, sstore, tload, \
    tstore), control_flow.py (jump, jumpi) and stack.py pop each take '# STACK' before \
    '# GAS', so too few items with too little gas raises StackUnderflowError. The oracle \
    charges first and reports OutOfGas: revm charges every opcode's static gas in its dispatch \
    loop before the instruction pops; LEVM's ADD .. SAR, POP, TLOAD, TSTORE, JUMP and JUMPI \
    handlers call increase_consumed_gas before popping. dup_n, swap_n, dupn, swapn, exchange \
    and the pushes charge first in the spec too, and there the spec, not this exclusion, \
    decides. Gas, state and output agree.";

/// LEVM leaves the coinbase out of the block access list of a transaction priced at zero, and
/// nothing else: the coinbase's entry is in the guest's list alone and records no change.
fn zero_price_coinbase(
    case: &Case,
    ours: &Outcome,
    _: &Outcome,
    differences: &[Difference],
) -> bool {
    let coinbase = case.env.coinbase;
    let empty_entry = ours.bal.as_ref().is_some_and(|bal| {
        bal.accounts
            .iter()
            .any(|(address, entry)| *address == coinbase && *entry == AccountBal::default())
    });
    case.tx.effective_gas_price(case.env.base_fee) == Some(0)
        && empty_entry
        && differences.len() == 1
        && differences[0].field == format!("bal:{}", hex(&coinbase.0))
        && differences[0].left == "present"
        && differences[0].right == "absent"
}

fn returndatacopy_out_of_bounds(
    _: &Case,
    ours: &Outcome,
    theirs: &Outcome,
    differences: &[Difference],
) -> bool {
    only_halt_kind(
        ours,
        theirs,
        differences,
        HaltKind::OutOfBoundsRead,
        HaltKind::Other("OutOfBounds".into()),
    )
}

/// The code the transaction's top frame runs, whose halt is the case's status: the creation's
/// init code, or the code of its target through a delegation designator.
fn top_frame_code(case: &Case) -> &[u8] {
    let Some(to) = case.tx.to else {
        return &case.tx.data;
    };
    let code = case
        .pre
        .get(&to)
        .map_or(&[][..], |account| &account.code[..]);
    match code {
        [0xef, 0x01, 0x00, delegate @ ..] => <[u8; 20]>::try_from(delegate)
            .ok()
            .and_then(|delegate| case.pre.get(&Address(delegate)))
            .map_or(&[][..], |account| &account.code[..]),
        _ => code,
    }
}

/// RETURNDATACOPY past the end of the return data with less gas than its charge: the guest's EVM
/// runs out of gas, revm halts on the bound. revm halts with OutOfOffset in returndatacopy alone,
/// so the top frame's code must hold that opcode.
fn returndatacopy_bound_before_gas(
    case: &Case,
    ours: &Outcome,
    theirs: &Outcome,
    differences: &[Difference],
) -> bool {
    top_frame_code(case).contains(&0x3e)
        && only_halt_kind(
            ours,
            theirs,
            differences,
            HaltKind::OutOfGas,
            HaltKind::OutOfBoundsRead,
        )
}

/// Under BPO2's rules, a case whose code holds an opcode BPO2 lacks (SLOTNUM, DUPN, SWAPN,
/// EXCHANGE): the guest's EVM halts with InvalidOpcode, revm, which runs BPO2 as Osaka, with
/// NotActivated for an opcode of its later Amsterdam, or OutOfGas when the frame cannot pay that
/// opcode's static gas, which revm charges before it checks the fork.
fn not_activated(
    case: &Case,
    ours: &Outcome,
    theirs: &Outcome,
    differences: &[Difference],
) -> bool {
    let amsterdam_only = |code: &[u8]| code.iter().any(|op| matches!(op, 0x4b | 0xe6..=0xe8));
    let has_amsterdam_opcode = case
        .pre
        .values()
        .any(|account| amsterdam_only(&account.code))
        || (case.tx.to.is_none() && amsterdam_only(&case.tx.data));
    case.fork == CaseFork::Bpo2
        && has_amsterdam_opcode
        && [HaltKind::Other("NotActivated".into()), HaltKind::OutOfGas]
            .into_iter()
            .any(|kind| only_halt_kind(ours, theirs, differences, HaltKind::InvalidOpcode, kind))
}

/// A transaction straight to a precompile that checks its input's length before its charge, with
/// less gas than the charge: the guest's EVM raises the length check's class, revm runs out of gas.
fn precompile_length_before_gas(
    case: &Case,
    ours: &Outcome,
    theirs: &Outcome,
    differences: &[Difference],
) -> bool {
    let checks_length_first = case.tx.to.is_some_and(|to| {
        let [prefix @ .., high, low] = to.0;
        prefix == [0; 18] && matches!(u16::from_be_bytes([high, low]), 0x05 | 0x09..=0x11)
    });
    checks_length_first
        && [
            HaltKind::InvalidParameter,
            HaltKind::ExceptionalHalt,
            HaltKind::KzgProofError,
        ]
        .into_iter()
        .any(|kind| only_halt_kind(ours, theirs, differences, kind, HaltKind::OutOfGas))
}

pub const EXCLUSIONS: &[Exclusion] = &[
    Exclusion {
        oracle: "levm",
        name: "underflow-before-gas-kind",
        evidence: UNDERFLOW_BEFORE_GAS_EVIDENCE,
        applies: underflow_before_gas,
    },
    Exclusion {
        oracle: "revm",
        name: "underflow-before-gas-kind",
        evidence: UNDERFLOW_BEFORE_GAS_EVIDENCE,
        applies: underflow_before_gas,
    },
    Exclusion {
        oracle: "levm",
        name: "memory-offset-past-64-bits-kind",
        evidence: "vm/gas.py calculate_memory_gas_cost raises OutOfGasError when the expansion \
            cost of an offset or size past any real memory does not fit, and charge_gas raises \
            OutOfGasError for any cost above the gas left (vm/memory.py, \
            calculate_gas_extend_memory). LEVM names the same halt VeryLargeNumber (gas_cost.rs) or \
            OutOfBounds (memory.rs) when an offset plus a size overflows its integers; gas, \
            state and output agree.",
        applies: huge_memory,
    },
    Exclusion {
        oracle: "revm",
        name: "dup-underflow-kind",
        evidence: "vm/instructions/stack.py dup_n (and dupn) raise StackUnderflowError through \
            ensure(item_number < len(evm.stack)) when the stack holds fewer items than the \
            duplicate needs. revm's Stack::dup returns false for too few items and for a full \
            stack alike, and its dup and dupn instructions report both as StackOverflow; gas, \
            state and output agree.",
        applies: dup_underflow,
    },
    Exclusion {
        oracle: "levm",
        name: "dupn-swapn-exchange-invalid-immediate-kind",
        evidence: INVALID_IMMEDIATE_EVIDENCE,
        applies: invalid_immediate,
    },
    Exclusion {
        oracle: "revm",
        name: "dupn-swapn-exchange-invalid-immediate-kind",
        evidence: INVALID_IMMEDIATE_EVIDENCE,
        applies: invalid_immediate,
    },
    Exclusion {
        oracle: "levm",
        name: "returndatacopy-out-of-bounds-kind",
        evidence: "vm/instructions/environment.py returndatacopy raises OutOfBoundsRead when \
            start + size passes the end of the return data, after its gas charge. LEVM names \
            the same halt OutOfBounds (the name it gives memory offsets past its integers too); \
            gas, state and output agree.",
        applies: returndatacopy_out_of_bounds,
    },
    Exclusion {
        oracle: "revm",
        name: "returndatacopy-bound-before-gas-kind",
        evidence: "vm/instructions/environment.py returndatacopy charges its base, per-word copy \
            and memory-expansion gas before it compares start + size with the return data's \
            length, so a copy past the end with less gas than that charge raises \
            OutOfGasError. revm's returndatacopy (revm-interpreter 43.0.1, \
            instructions/system.rs:207-211) checks the bound first, after only the static gas \
            its dispatch loop charges, and halts with OutOfOffset. Both halts consume the \
            frame's gas; gas, state and output agree.",
        applies: returndatacopy_bound_before_gas,
    },
    Exclusion {
        oracle: "revm",
        name: "precompile-length-before-gas-kind",
        evidence: "The spec checks these precompiles' input lengths before their charge: \
            modexp.py raises ExceptionalHalt for a base, exponent or modulus length past 1,024 \
            (EIP-7823), blake2f.py InvalidParameter unless the input is 213 bytes, \
            point_evaluation.py KZGProofError unless it is 192, and bls12_381_g1.py, \
            bls12_381_g2.py and bls12_381_pairing.py InvalidParameter for a length off theirs, \
            each before charge_gas, so a wrong length with too little gas is that error. revm's \
            precompiles compare the gas limit with their cost (MODEXP with its 500-gas floor) \
            before the length and return PrecompileOOG. Both halts consume the gas; gas, state \
            and output agree.",
        applies: precompile_length_before_gas,
    },
    Exclusion {
        oracle: "revm",
        name: "not-activated-opcode-kind",
        evidence: "bpo2/vm/instructions/__init__.py Ops has no SLOTNUM (0x4b), DUPN, SWAPN or \
            EXCHANGE (0xe6..0xe8), so bpo2/vm/interpreter.py process_message raises InvalidOpcode \
            when Ops(op) fails on one, as on any byte outside Ops. revm, running BPO2 as Osaka, \
            halts on an opcode of its later Amsterdam with NotActivated instead, or with \
            OutOfGas when the frame cannot pay the static gas revm charges for it before it \
            checks the fork (interpreter.rs step, the check! macro); each is an exceptional \
            halt that consumes the gas, and gas, state and output agree.",
        applies: not_activated,
    },
    Exclusion {
        oracle: "levm",
        name: "zero-price-coinbase-bal",
        evidence: "fork.py disburse_gas_fees credits the coinbase its fee through create_ether, \
            which reads it with get_account (state_tracker.py modify_state) whatever the fee, so \
            the coinbase of every transaction is an account of the block access list. \
            LEVM's pay_coinbase (crates/vm/levm/src/hooks/default_hook.rs:527 at c292ba9b) \
            records it only for a nonzero gas price, the way it tells a system call from a \
            transaction, so a transaction priced at zero lists no coinbase; every other entry \
            agrees.",
        applies: zero_price_coinbase,
    },
];

/// The exclusions that cover `oracle`'s disagreement with the guest's EVM on `case`, an exclusion
/// of that oracle for each difference; `None` when a difference has none.
pub fn find(
    oracle: &str,
    case: &Case,
    ours: &Outcome,
    theirs: &Outcome,
    differences: &[Difference],
) -> Option<Vec<&'static Exclusion>> {
    let mut found: Vec<&'static Exclusion> = Vec::new();
    for difference in differences {
        let exclusion = EXCLUSIONS.iter().find(|exclusion| {
            exclusion.oracle == oracle
                && (exclusion.applies)(case, ours, theirs, std::slice::from_ref(difference))
        })?;
        if !found.iter().any(|known| known.name == exclusion.name) {
            found.push(exclusion);
        }
    }
    (!found.is_empty()).then_some(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::call_case;
    use crate::oracle::Oracle;
    use crate::oracle::levm::Levm;
    use crate::oracle::ours::Ours;
    use crate::oracle::revm::Revm;
    use crate::outcome::compare;

    fn names(found: Option<Vec<&'static Exclusion>>) -> Option<Vec<&'static str>> {
        found.map(|exclusions| exclusions.iter().map(|exclusion| exclusion.name).collect())
    }

    /// Runs `code` on the guest's EVM and `oracle`, checks both halt kinds, and that only the
    /// exclusion named covers the difference: the oracle still deviates exactly this way.
    fn pins(
        oracle: &dyn Oracle,
        code: &[u8],
        extra: u64,
        ours_kind: HaltKind,
        theirs_kind: HaltKind,
        exclusion: &str,
    ) {
        let case = call_case(code, extra);
        let ours = Ours.run(&case).unwrap();
        let theirs = oracle.run(&case).unwrap();
        assert_eq!(ours.status, Status::Halt(ours_kind), "{code:02x?}");
        assert_eq!(theirs.status, Status::Halt(theirs_kind), "{code:02x?}");
        let differences = compare(&ours, &theirs);
        let found = find(oracle.name(), &case, &ours, &theirs, &differences);
        assert_eq!(names(found), Some(vec![exclusion]));
    }

    #[test]
    fn each_exclusion_matches_what_its_oracle_still_does() {
        // PUSH8 2^64 - 1, MLOAD: the expansion's cost cannot be paid.
        let huge_mload = [0x67, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x51];
        pins(
            &Levm,
            &huge_mload,
            100_000,
            HaltKind::OutOfGas,
            HaltKind::Other("VeryLargeNumber".into()),
            "memory-offset-past-64-bits-kind",
        );
        // DUP1 on an empty stack.
        pins(
            &Revm,
            &[0x80],
            100,
            HaltKind::StackUnderflow,
            HaltKind::StackOverflow,
            "dup-underflow-kind",
        );
        // DUPN with the forbidden immediate 0x5b.
        for oracle in [&Levm as &dyn Oracle, &Revm] {
            pins(
                oracle,
                &[0xe6, 0x5b],
                100,
                HaltKind::InvalidParameter,
                HaltKind::InvalidOpcode,
                "dupn-swapn-exchange-invalid-immediate-kind",
            );
        }
        // SLOTNUM and DUPN under BPO2's rules, where neither exists: with gas to pay their
        // static cost revm names them NotActivated, with 1 gas left OutOfGas.
        for (code, extra, revm_kind) in [
            (&[0x4b][..], 100, HaltKind::Other("NotActivated".into())),
            (&[0xe6, 0x00], 100, HaltKind::Other("NotActivated".into())),
            (&[0x4b], 1, HaltKind::OutOfGas),
        ] {
            let mut case = call_case(code, 0);
            case.fork = CaseFork::Bpo2;
            let raw = case.tx.encode();
            let decoded = evm::transaction::decode_transaction(&raw).unwrap();
            case.tx.gas_limit = CaseFork::Bpo2.intrinsic(&decoded, &case.tx.sender()).1 + extra;
            let ours = Ours.run(&case).unwrap();
            let revm = Revm.run(&case).unwrap();
            assert_eq!(
                ours.status,
                Status::Halt(HaltKind::InvalidOpcode),
                "{code:02x?}"
            );
            assert_eq!(revm.status, Status::Halt(revm_kind), "{code:02x?}");
            assert!(
                compare(&ours, &Levm.run(&case).unwrap()).is_empty(),
                "{code:02x?}"
            );
            let differences = compare(&ours, &revm);
            let found = find("revm", &case, &ours, &revm, &differences);
            assert_eq!(names(found), Some(vec!["not-activated-opcode-kind"]));
            // Under Amsterdam's rules the same bytes run, so nothing is excluded.
            case.fork = CaseFork::Amsterdam;
            assert!(find("revm", &case, &ours, &revm, &differences).is_none());
        }
        // TSTORE on an empty stack with 50 gas: the pops come first in the spec.
        for oracle in [&Levm as &dyn Oracle, &Revm] {
            pins(
                oracle,
                &[0x5d],
                50,
                HaltKind::StackUnderflow,
                HaltKind::OutOfGas,
                "underflow-before-gas-kind",
            );
        }
    }

    /// A call priced at zero (no base fee, no tip): LEVM leaves the coinbase out of its block
    /// access list, the guest's EVM and revm keep it, and the exclusion covers that entry and no
    /// other difference. At a nonzero price LEVM lists it.
    #[test]
    fn levm_leaves_the_coinbase_of_a_zero_price_transaction_out_of_its_list() {
        let mut case = call_case(&[0x00], 0);
        case.env.base_fee = 0;
        case.tx.gas_price = 0;
        case.tx.priority_fee = 0;
        assert_eq!(case.tx.effective_gas_price(case.env.base_fee), Some(0));
        let coinbase = case.env.coinbase;
        let listed = |outcome: &Outcome| {
            outcome
                .bal
                .as_ref()
                .unwrap()
                .accounts
                .iter()
                .any(|(address, _)| *address == coinbase)
        };
        let ours = Ours.run(&case).unwrap();
        let levm = Levm.run(&case).unwrap();
        assert!(listed(&ours) && !listed(&levm));
        assert!(compare(&ours, &Revm.run(&case).unwrap()).is_empty());
        let differences = compare(&ours, &levm);
        let found = find("levm", &case, &ours, &levm, &differences);
        assert_eq!(names(found), Some(vec!["zero-price-coinbase-bal"]));
        assert!(find("revm", &case, &ours, &levm, &differences).is_none());

        // A transaction that also differs elsewhere is not covered.
        let mut other = levm.clone();
        other.bal.as_mut().unwrap().accounts.clear();
        let differences = compare(&ours, &other);
        assert!(find("levm", &case, &ours, &other, &differences).is_none());

        // With LEVM's other known mistake on the same case, each difference has its exclusion:
        // PUSH8 2^64 - 1, MLOAD halts on gas, which LEVM names VeryLargeNumber.
        let huge_mload = [0x67, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x51];
        let mut both = call_case(&huge_mload, 100_000);
        both.env.base_fee = 0;
        both.tx.gas_price = 0;
        both.tx.priority_fee = 0;
        let ours = Ours.run(&both).unwrap();
        let levm = Levm.run(&both).unwrap();
        let differences = compare(&ours, &levm);
        assert_eq!(differences.len(), 2);
        assert_eq!(
            names(find("levm", &both, &ours, &levm, &differences)),
            Some(vec![
                "memory-offset-past-64-bits-kind",
                "zero-price-coinbase-bal"
            ])
        );

        case.env.base_fee = 7;
        case.tx.gas_price = 10;
        assert!(listed(&Levm.run(&case).unwrap()));
    }

    /// Transactions straight to BLS12 G1ADD and MAP_FP_TO_G1 with no input and to MODEXP with
    /// an exponent length of 1,025, each left 100 gas, less than the charge (for MODEXP, whose
    /// call data's floor leaves more, a wei sent to its absent account spends the rest as the new
    /// account's state gas): the spec's length error, which LEVM reports too, and revm's out of
    /// gas. With enough gas revm agrees.
    #[test]
    fn revm_charges_a_precompile_before_it_checks_the_length() {
        let mut modexp = vec![0u8; 96];
        modexp[62] = 4;
        modexp[63] = 1;
        for (number, data, value, ours_kind) in [
            (0x0b, Vec::new(), 0, HaltKind::InvalidParameter),
            (0x10, Vec::new(), 0, HaltKind::InvalidParameter),
            (0x05, modexp, 1, HaltKind::ExceptionalHalt),
        ] {
            let mut case = call_case(&[], 0);
            let mut to = [0u8; 20];
            to[18..].copy_from_slice(&u16::to_be_bytes(number));
            case.tx.to = Some(primitives::Address(to));
            case.tx.data = data;
            case.tx.value = primitives::U256::from_u64(value);
            let raw = case.tx.encode();
            let decoded = evm::transaction::decode_transaction(&raw).unwrap();
            let intrinsic =
                evm::gas::intrinsic_cost::<evm::fork::Amsterdam>(&decoded, &case.tx.sender());
            let new_account = if value > 0 { 183_600 } else { 0 };
            case.tx.gas_limit = intrinsic.execution + new_account + 100;
            assert!(case.tx.gas_limit >= intrinsic.calldata_floor, "{number:#x}");
            let ours = Ours.run(&case).unwrap();
            let revm = Revm.run(&case).unwrap();
            let levm = Levm.run(&case).unwrap();
            assert_eq!(ours.status, Status::Halt(ours_kind.clone()), "{number:#x}");
            assert_eq!(revm.status, Status::Halt(HaltKind::OutOfGas), "{number:#x}");
            assert!(compare(&ours, &levm).is_empty(), "{number:#x}");
            let differences = compare(&ours, &revm);
            assert_eq!(
                names(find("revm", &case, &ours, &revm, &differences)),
                Some(vec!["precompile-length-before-gas-kind"]),
                "{number:#x}"
            );
            assert!(find("levm", &case, &ours, &revm, &differences).is_none());
            case.tx.gas_limit = 1_000_000;
            let ours = Ours.run(&case).unwrap();
            assert!(compare(&ours, &Revm.run(&case).unwrap()).is_empty());
        }
    }

    /// RETURNDATACOPY of one byte with no return data: OutOfBoundsRead after the charge, which
    /// LEVM calls OutOfBounds.
    #[test]
    fn levm_names_the_return_data_bound_out_of_bounds() {
        // PUSH1 1, PUSH0, PUSH0, RETURNDATACOPY.
        pins(
            &Levm,
            &[0x60, 0x01, 0x5f, 0x5f, 0x3e],
            100,
            HaltKind::OutOfBoundsRead,
            HaltKind::Other("OutOfBounds".into()),
            "returndatacopy-out-of-bounds-kind",
        );
    }

    /// RETURNDATACOPY of 0x2000 bytes with no return data and 100 gas: the spec charges the copy
    /// and the memory first and runs out of gas, as the guest's EVM and LEVM do; revm checks the
    /// bound first and halts with OutOfOffset. The exclusion is revm's, needs the opcode in the
    /// code the top frame runs (through a delegation too), and with the gas to pay revm agrees.
    #[test]
    fn revm_checks_the_return_data_bound_before_the_charge() {
        const NAME: &str = "returndatacopy-bound-before-gas-kind";
        // PUSH2 0x2000, PUSH0, PUSH0, RETURNDATACOPY.
        let code = [0x61, 0x20, 0x00, 0x5f, 0x5f, 0x3e];
        pins(
            &Revm,
            &code,
            100,
            HaltKind::OutOfGas,
            HaltKind::OutOfBoundsRead,
            NAME,
        );
        let case = call_case(&code, 100);
        let ours = Ours.run(&case).unwrap();
        let revm = Revm.run(&case).unwrap();
        assert!(compare(&ours, &Levm.run(&case).unwrap()).is_empty());
        let differences = compare(&ours, &revm);
        assert!(find("levm", &case, &ours, &revm, &differences).is_none());

        let to = case.tx.to.unwrap();
        let holder = Address([0xd0; 20]);
        let mut delegated = case.clone();
        delegated.pre.insert(holder, case.pre[&to].clone());
        let mut designator = vec![0xef, 0x01, 0x00];
        designator.extend_from_slice(&holder.0);
        delegated.pre.get_mut(&to).unwrap().code = designator;
        assert_eq!(
            names(find("revm", &delegated, &ours, &revm, &differences)),
            Some(vec![NAME])
        );
        delegated.pre.get_mut(&holder).unwrap().code = vec![0x00];
        assert!(find("revm", &delegated, &ours, &revm, &differences).is_none());
        let mut other = case.clone();
        other.pre.get_mut(&to).unwrap().code = vec![0x00];
        assert!(find("revm", &other, &ours, &revm, &differences).is_none());

        let case = call_case(&code, 100_000);
        let ours = Ours.run(&case).unwrap();
        assert_eq!(ours.status, Status::Halt(HaltKind::OutOfBoundsRead));
        assert!(compare(&ours, &Revm.run(&case).unwrap()).is_empty());
    }

    fn halted(kind: HaltKind) -> Outcome {
        Outcome {
            status: Status::Halt(kind),
            gas_used: 100,
            block_regular_gas: Some(100),
            block_state_gas: Some(0),
            block_gas: 100,
            output: Some(Vec::new()),
            logs: Vec::new(),
            post: Default::default(),
            bal: None,
        }
    }

    #[test]
    fn an_exclusion_covers_its_shape_and_oracle_only() {
        let case = crate::generate::generate(crate::generate::Target::Evm, 1, 0);
        let ours = halted(HaltKind::InvalidParameter);
        let theirs = halted(HaltKind::InvalidOpcode);
        let differences = compare(&ours, &theirs);
        assert!(find("levm", &case, &ours, &theirs, &differences).is_some());
        assert!(find("geth", &case, &ours, &theirs, &differences).is_none());
        // Any other difference beside the kind is not covered.
        let mut gas = theirs.clone();
        gas.gas_used += 1;
        let differences = compare(&ours, &gas);
        assert!(find("levm", &case, &ours, &gas, &differences).is_none());
        // Nor the reverse: the guest's EVM reports an invalid opcode where the oracle saw a
        // parameter.
        let differences = compare(&theirs, &ours);
        assert!(find("levm", &case, &theirs, &ours, &differences).is_none());
    }
}
