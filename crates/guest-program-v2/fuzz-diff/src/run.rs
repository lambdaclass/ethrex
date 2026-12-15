//! One case through the guest's EVM and the oracles, and the verdict on each oracle's report.

use crate::case::Case;
use crate::exclusions;
use crate::oracle::{Error, Oracle};
use crate::outcome::{Difference, Outcome, Status, compare};

#[derive(Clone, Debug)]
pub enum Verdict {
    Agrees,
    /// The oracle differs only on shapes exclusions cover: their names.
    Excluded(Vec<&'static str>),
    Disagrees(Vec<Difference>),
    Unsupported(String),
    Failed(String),
}

pub struct Evaluation {
    pub ours: Result<Outcome, Error>,
    pub oracles: Vec<(&'static str, Result<Outcome, Error>)>,
    pub verdicts: Vec<(&'static str, Verdict)>,
}

impl Evaluation {
    pub fn blocked(&self) -> Option<&str> {
        match &self.ours {
            Err(Error::Blocked(feature)) => Some(feature),
            _ => None,
        }
    }

    /// A disagreement no exclusion covers, the guest's EVM failing, or an oracle failing.
    pub fn is_open(&self) -> bool {
        matches!(
            self.ours,
            Err(Error::Failed(_)) | Err(Error::Unsupported(_))
        ) || self
            .verdicts
            .iter()
            .any(|(_, verdict)| matches!(verdict, Verdict::Disagrees(_) | Verdict::Failed(_)))
    }

    /// What a crasher is grouped by: who disagrees, on which kinds of field.
    pub fn signature(&self) -> String {
        if let Err(error) = &self.ours {
            return format!("ours: {error:?}").chars().take(80).collect();
        }
        let mut oracles = Vec::new();
        let mut kinds = Vec::new();
        for (name, verdict) in &self.verdicts {
            match verdict {
                Verdict::Disagrees(differences) => {
                    oracles.push(name.to_string());
                    for difference in differences {
                        let kind = difference.kind();
                        if !kinds.contains(&kind) {
                            kinds.push(kind);
                        }
                    }
                }
                Verdict::Failed(_) => oracles.push(format!("{name}(failed)")),
                _ => {}
            }
        }
        kinds.sort();
        format!("{}: {}", oracles.join(","), kinds.join(","))
    }
}

/// Whether `outcome` reports the field `difference` is about: t8n reports no halt kind, no
/// return data and no split of the block gas, and an oracle may report no block access list.
fn reports(outcome: &Outcome, difference: &Difference) -> bool {
    match difference.field.as_str() {
        "status" => outcome.status != Status::Failed,
        "output" => outcome.output.is_some(),
        "block_regular_gas" => outcome.block_regular_gas.is_some(),
        "block_state_gas" => outcome.block_state_gas.is_some(),
        field if field.starts_with("bal:") => outcome.bal.is_some(),
        _ => true,
    }
}

/// Runs `case` on the guest's EVM (`ours`) and on `oracles`, and judges each oracle's report.
/// An exclusion stands only where another oracle that reports the excluded fields agrees with
/// the guest's EVM outright, or, failing one, where `confirm` (the spec) does on this case;
/// otherwise the oracle disagrees.
pub fn evaluate(
    case: &Case,
    ours: &dyn Oracle,
    oracles: &[&dyn Oracle],
    confirm: Option<&dyn Oracle>,
) -> Evaluation {
    let ours = ours.run(case);
    let results: Vec<(&'static str, Result<Outcome, Error>)> =
        if matches!(ours, Err(Error::Blocked(_))) {
            Vec::new()
        } else {
            oracles
                .iter()
                .map(|oracle| (oracle.name(), oracle.run(case)))
                .collect()
        };
    let mut verdicts: Vec<(&'static str, Verdict)> = results
        .iter()
        .map(|(name, result)| {
            let verdict = match (&ours, result) {
                (_, Err(Error::Unsupported(reason))) => Verdict::Unsupported(reason.clone()),
                (_, Err(error)) => Verdict::Failed(format!("{error:?}")),
                (Err(_), Ok(_)) => Verdict::Disagrees(Vec::new()),
                (Ok(mine), Ok(theirs)) => {
                    let differences = compare(mine, theirs);
                    if differences.is_empty() {
                        Verdict::Agrees
                    } else if let Some(found) =
                        exclusions::find(name, case, mine, theirs, &differences)
                    {
                        Verdict::Excluded(found.iter().map(|exclusion| exclusion.name).collect())
                    } else {
                        Verdict::Disagrees(differences)
                    }
                }
            };
            (*name, verdict)
        })
        .collect();
    let mut confirmation: Option<bool> = None;
    for (name, verdict) in verdicts.iter_mut() {
        if !matches!(verdict, Verdict::Excluded(_)) {
            continue;
        }
        let (Ok(mine), Some((_, Ok(theirs)))) =
            (&ours, results.iter().find(|(other, _)| other == name))
        else {
            continue;
        };
        let differences = compare(mine, theirs);
        let vouched = results.iter().any(|(other, result)| {
            other != name
                && result.as_ref().is_ok_and(|outcome| {
                    compare(mine, outcome).is_empty()
                        && differences
                            .iter()
                            .all(|difference| reports(outcome, difference))
                })
        });
        let confirmed = vouched
            || *confirmation.get_or_insert_with(|| {
                confirm.is_some_and(|spec| {
                    spec.run(case)
                        .is_ok_and(|outcome| compare(mine, &outcome).is_empty())
                })
            });
        if !confirmed {
            *verdict = Verdict::Disagrees(differences);
        }
    }
    Evaluation {
        ours,
        oracles: results,
        verdicts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcome::{HaltKind, Status};

    struct Fixed(&'static str, Outcome);

    impl Oracle for Fixed {
        fn name(&self) -> &'static str {
            self.0
        }

        fn run(&self, _: &Case) -> Result<Outcome, Error> {
            Ok(self.1.clone())
        }
    }

    fn outcome(status: Status, gas_used: u64) -> Outcome {
        Outcome {
            status,
            gas_used,
            block_regular_gas: Some(gas_used),
            block_state_gas: Some(0),
            block_gas: gas_used,
            output: Some(Vec::new()),
            logs: Vec::new(),
            post: Default::default(),
            bal: None,
        }
    }

    #[test]
    fn an_exclusion_needs_an_oracle_or_the_spec_that_reports_the_field_and_agrees() {
        let case = crate::generate::generate(crate::generate::Target::Evm, 1, 1);
        let ours = Fixed("ours", outcome(Status::Halt(HaltKind::InvalidParameter), 5));
        let levm = Fixed("levm", outcome(Status::Halt(HaltKind::InvalidOpcode), 5));
        let revm = Fixed("revm", outcome(Status::Halt(HaltKind::InvalidParameter), 5));
        let geth = Fixed("geth", outcome(Status::Failed, 5));
        let wrong_geth = Fixed("geth", outcome(Status::Failed, 6));
        let spec_agrees = Fixed("spec", outcome(Status::Halt(HaltKind::InvalidParameter), 5));
        let spec_differs = Fixed("spec", outcome(Status::Halt(HaltKind::InvalidOpcode), 5));

        // revm reports the halt kind and agrees: the exclusion stands.
        let evaluation = evaluate(&case, &ours, &[&levm, &revm, &geth], None);
        assert!(matches!(evaluation.verdicts[0].1, Verdict::Excluded(_)));
        assert!(!evaluation.is_open());

        // geth agrees but reports no halt kind: only the spec can confirm.
        let evaluation = evaluate(&case, &ours, &[&levm, &geth], None);
        assert!(matches!(evaluation.verdicts[0].1, Verdict::Disagrees(_)));
        let evaluation = evaluate(&case, &ours, &[&levm, &geth], Some(&spec_agrees));
        assert!(matches!(evaluation.verdicts[0].1, Verdict::Excluded(_)));
        assert!(!evaluation.is_open());
        let evaluation = evaluate(&case, &ours, &[&levm, &geth], Some(&spec_differs));
        assert!(matches!(evaluation.verdicts[0].1, Verdict::Disagrees(_)));

        let evaluation = evaluate(&case, &ours, &[&levm, &wrong_geth], Some(&spec_differs));
        assert!(matches!(evaluation.verdicts[0].1, Verdict::Disagrees(_)));
        assert!(evaluation.is_open());
        assert_eq!(
            evaluation.signature(),
            "levm,geth: block_gas,block_regular_gas,gas_used,status halt(InvalidParameter)/halt(InvalidOpcode)"
        );
    }
}
