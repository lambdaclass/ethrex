//! Where two executors' instruction traces first part on gas: LEVM's opcode tracer
//! (`oracle::levm::trace`, the node's `debug_traceBlock` path) against the spec's EIP-3155 trace
//! (`oracle::spec::Spec::steps`). It names the instruction a gas difference starts at, so a
//! failing run says which opcode charges what, and the planted-bug job can require the bug it
//! planted rather than any failure.

/// One executed instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub pc: u64,
    pub op: u8,
    pub depth: u64,
    pub gas_cost: u64,
}

/// The instructions whose `gasCost` clients report each their own way (what a call forwards,
/// what a create's initcode spends): their costs are not compared, only their place.
const OWN_WAY: [u8; 6] = [0xf0, 0xf1, 0xf2, 0xf4, 0xf5, 0xfa];

fn name(op: u8) -> String {
    ethrex_common::tracing::opcode_name(op)
        .map(str::to_string)
        .unwrap_or_else(|| format!("opcode {op:#04x}"))
}

/// The first step where `levm` and `spec` charge differently, or run different instructions.
/// `None` when the traces agree step for step.
pub fn first_gas_divergence(levm: &[Step], spec: &[Step]) -> Option<String> {
    for (index, (a, b)) in levm.iter().zip(spec).enumerate() {
        if (a.pc, a.op, a.depth) != (b.pc, b.op, b.depth) {
            return Some(format!(
                "traces part at step {index}: levm {} at pc {} depth {}, spec {} at pc {} depth {}",
                name(a.op),
                a.pc,
                a.depth,
                name(b.op),
                b.pc,
                b.depth
            ));
        }
        if a.gas_cost != b.gas_cost && !OWN_WAY.contains(&a.op) {
            return Some(format!(
                "first gas divergence: {} ({:#04x}) at pc {} depth {}: levm charges {}, spec {}",
                name(a.op),
                a.op,
                a.pc,
                a.depth,
                a.gas_cost,
                b.gas_cost
            ));
        }
    }
    (levm.len() != spec.len()).then(|| {
        format!(
            "traces agree on {} steps, then levm runs {} and spec {}",
            levm.len().min(spec.len()),
            levm.len(),
            spec.len()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(pc: u64, op: u8, gas_cost: u64) -> Step {
        Step {
            pc,
            op,
            depth: 1,
            gas_cost,
        }
    }

    #[test]
    fn names_the_first_instruction_that_charges_differently() {
        let spec = [step(0, 0x60, 3), step(2, 0x09, 8), step(3, 0x01, 3)];
        let mut levm = spec.to_vec();
        levm[1].gas_cost = 9;
        levm[2].gas_cost = 4;
        assert_eq!(
            first_gas_divergence(&levm, &spec).unwrap(),
            "first gas divergence: MULMOD (0x09) at pc 2 depth 1: levm charges 9, spec 8"
        );
        assert_eq!(first_gas_divergence(&spec, &spec), None);
    }

    #[test]
    fn a_call_s_cost_is_not_compared() {
        let spec = [step(0, 0xf1, 100), step(1, 0x00, 0)];
        let mut levm = spec.to_vec();
        levm[0].gas_cost = 2_600;
        assert_eq!(first_gas_divergence(&levm, &spec), None);
    }
}
