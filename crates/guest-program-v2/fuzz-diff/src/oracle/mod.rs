//! The executors behind one trait: the guest's EVM (`Ours`), the three oracles that run
//! beside it on every case (the node's LEVM, revm and geth), and the spec, which only
//! adjudicates.

use crate::case::Case;
use crate::outcome::Outcome;

pub mod geth;
pub mod levm;
pub mod ours;
pub mod revm;
pub mod spec;
mod system_contracts;
mod t8n;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The guest's EVM reached what it does not run; the generator should not have emitted it.
    Blocked(String),
    /// The executor cannot express this case: the case is not compared with it.
    Unsupported(String),
    /// The executor failed: a crash, a timeout, output it could not read.
    Failed(String),
}

pub trait Oracle: Sync {
    fn name(&self) -> &'static str;
    fn run(&self, case: &Case) -> Result<Outcome, Error>;
}

#[cfg(test)]
mod tests {
    use super::Oracle;
    use super::levm::Levm;
    use super::ours::Ours;
    use super::revm::Revm;
    use crate::case::call_case;
    use crate::outcome::{HaltKind, Status};
    use primitives::Address;

    /// A transaction straight to the precompile at `number` with `data` and 1,000,000 gas.
    fn direct(number: u16, data: &[u8]) -> crate::case::Case {
        let mut case = call_case(&[], 0);
        let mut address = [0u8; 20];
        address[18..].copy_from_slice(&number.to_be_bytes());
        case.tx.to = Some(Address(address));
        case.tx.data = data.to_vec();
        case.tx.gas_limit = 1_000_000;
        case
    }

    /// Each oracle names a failing precompile its own way; the adapters translate that into the
    /// class the spec raises, which the guest's EVM reports too, while out of gas stays out of gas.
    #[test]
    fn a_precompile_failure_at_the_top_is_named_as_the_spec_names_it() {
        let mut modexp_too_long = vec![0u8; 96];
        modexp_too_long[30] = 4;
        modexp_too_long[31] = 1;
        let mut blake2f_flag = vec![0u8; 213];
        blake2f_flag[212] = 2;
        let mut off_curve = vec![0u8; 128];
        off_curve[31] = 1;
        off_curve[63] = 3;
        let mut blake2f_rounds = vec![0u8; 213];
        blake2f_rounds[..4].copy_from_slice(&u32::MAX.to_be_bytes());
        for (number, data, kind) in [
            (0x05, modexp_too_long, HaltKind::ExceptionalHalt),
            (0x06, off_curve, HaltKind::OutOfGas),
            (0x08, vec![0u8; 191], HaltKind::OutOfGas),
            (0x09, blake2f_flag, HaltKind::InvalidParameter),
            (0x09, blake2f_rounds, HaltKind::OutOfGas),
            (0x0a, vec![0u8; 192], HaltKind::KzgProofError),
            (0x0b, vec![0u8; 255], HaltKind::InvalidParameter),
            (0x11, vec![0xff; 128], HaltKind::InvalidParameter),
        ] {
            let case = direct(number, &data);
            for oracle in [&Ours as &dyn Oracle, &Levm, &Revm] {
                let outcome = oracle.run(&case).unwrap();
                assert_eq!(
                    outcome.status,
                    Status::Halt(kind.clone()),
                    "{} at {number:#x}",
                    oracle.name()
                );
            }
        }
    }
}
