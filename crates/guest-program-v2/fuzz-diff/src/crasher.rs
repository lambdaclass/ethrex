//! A crasher file, `<dir>/<id>.json`: the minimized case, what each executor reported on it,
//! the differences, the spec's verdict when it ran, and the case as generated.

use std::path::Path;

use crate::case::Case;
use crate::json::Json;
use crate::oracle::Error;
use crate::outcome::{Outcome, compare};
use crate::run::{Evaluation, Verdict};

pub struct Crasher<'a> {
    pub id: String,
    pub target: &'a str,
    pub seed: u64,
    pub index: u64,
    pub signature: String,
    pub case: &'a Case,
    pub original: &'a Case,
    pub evaluation: &'a Evaluation,
    /// The spec's report on the minimized case, when it ran.
    pub spec: Option<&'a Result<Outcome, Error>>,
}

fn result_json(result: &Result<Outcome, Error>) -> Json {
    match result {
        Ok(outcome) => outcome.to_json(),
        Err(error) => Json::object(vec![("error", Json::str(format!("{error:?}")))]),
    }
}

/// Whom the spec sides with: the guest's EVM (`ours`), the oracles, or neither.
pub fn spec_verdict(evaluation: &Evaluation, spec: &Result<Outcome, Error>) -> String {
    let Ok(spec) = spec else {
        return "unavailable".into();
    };
    let ours_agrees = evaluation
        .ours
        .as_ref()
        .is_ok_and(|ours| compare(ours, spec).is_empty());
    let wrong: Vec<&str> = evaluation
        .oracles
        .iter()
        .filter(|(_, result)| {
            result
                .as_ref()
                .is_ok_and(|outcome| !compare(outcome, spec).is_empty())
        })
        .map(|(name, _)| *name)
        .collect();
    match (ours_agrees, wrong.is_empty()) {
        (true, true) => "ours and every oracle".into(),
        (true, false) => format!("ours ({} wrong)", wrong.join(",")),
        (false, true) => "the oracles: ours is wrong".into(),
        (false, false) => format!("neither: ours is wrong, and so is {}", wrong.join(",")),
    }
}

impl Crasher<'_> {
    pub fn to_json(&self) -> Json {
        let evaluation = self.evaluation;
        let verdicts = evaluation
            .verdicts
            .iter()
            .map(|(name, verdict)| {
                let value = match verdict {
                    Verdict::Agrees => Json::str("agrees"),
                    Verdict::Excluded(names) => {
                        Json::str(format!("excluded: {}", names.join(", ")))
                    }
                    Verdict::Unsupported(reason) => Json::str(format!("unsupported: {reason}")),
                    Verdict::Failed(reason) => Json::str(format!("failed: {reason}")),
                    Verdict::Disagrees(differences) => Json::Array(
                        differences
                            .iter()
                            .map(|difference| difference.to_json())
                            .collect(),
                    ),
                };
                (name.to_string(), value)
            })
            .collect();
        let mut outcomes = vec![("ours".to_string(), result_json(&evaluation.ours))];
        for (name, result) in &evaluation.oracles {
            outcomes.push((name.to_string(), result_json(result)));
        }
        let mut entries = vec![
            ("id", Json::str(&self.id)),
            ("target", Json::str(self.target)),
            ("seed", Json::Number(self.seed.to_string())),
            ("index", Json::Number(self.index.to_string())),
            ("fork", Json::str(self.case.fork.name())),
            ("signature", Json::str(&self.signature)),
            ("verdicts", Json::Object(verdicts)),
        ];
        if let Some(spec) = self.spec {
            entries.push(("spec", Json::str(spec_verdict(evaluation, spec))));
            outcomes.push(("spec".to_string(), result_json(spec)));
        }
        entries.push(("outcomes", Json::Object(outcomes)));
        entries.push(("case", self.case.to_json()));
        entries.push(("generated", self.original.to_json()));
        Json::object(entries)
    }

    pub fn write(&self, directory: &Path) -> std::io::Result<std::path::PathBuf> {
        std::fs::create_dir_all(directory)?;
        let path = directory.join(format!("{}.json", self.id));
        std::fs::write(&path, self.to_json().pretty())?;
        Ok(path)
    }
}

/// The minimized case of a crasher file.
pub fn load(path: &Path) -> Result<Case, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let json = Json::parse(&text)?;
    Case::from_json(json.get("case").ok_or("no case in the crasher")?)
}
