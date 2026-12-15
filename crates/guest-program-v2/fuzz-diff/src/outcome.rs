//! What one executor reports for a case, and the comparison of two reports field by field:
//! status with the halt kind, gas used, return data,
//! logs in order, the post-state of every account, and the block access list.

use std::collections::BTreeSet;
use std::fmt;

use primitives::{Address, B256};

use crate::bal::{self, Bal};
use crate::case::{World, hex};
use crate::json::Json;

/// `vm/exceptions.py`'s exceptional halts, by the spec's names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HaltKind {
    OutOfGas,
    StackUnderflow,
    StackOverflow,
    InvalidJumpDest,
    InvalidOpcode,
    InvalidParameter,
    WriteInStaticContext,
    OutOfBoundsRead,
    InvalidContractPrefix,
    AddressCollision,
    KzgProofError,
    /// The base class itself, which MODEXP raises past EIP-7823's operand limit.
    ExceptionalHalt,
    /// An oracle's kind with no spec counterpart, by its own name.
    Other(String),
}

impl fmt::Display for HaltKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Other(name) => write!(f, "other({name})"),
            known => write!(f, "{known:?}"),
        }
    }
}

impl HaltKind {
    /// The class the spec raises when the precompile at `address` fails other than on gas:
    /// `OutOfGasError` for any BN254 input it refuses (`alt_bn128.py`), the bare
    /// `ExceptionalHalt` for a MODEXP length past EIP-7823's limit, `KZGProofError` for
    /// POINT_EVALUATION and `InvalidParameter` for BLAKE2F and the BLS12-381 operations. The
    /// others fail only on gas. An oracle that names its precompile failures its own way has
    /// them translated through this, from the precompile its transaction calls.
    pub fn of_precompile_failure(address: &Address) -> Option<Self> {
        let [prefix @ .., high, low] = address.0;
        if prefix != [0; 18] {
            return None;
        }
        match u16::from_be_bytes([high, low]) {
            0x05 => Some(Self::ExceptionalHalt),
            0x06..=0x08 => Some(Self::OutOfGas),
            0x09 | 0x0b..=0x11 => Some(Self::InvalidParameter),
            0x0a => Some(Self::KzgProofError),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Success,
    Revert,
    Halt(HaltKind),
    /// Reverted or halted; the oracle does not say which (a t8n receipt's status 0).
    Failed,
    /// The transaction is invalid: nothing ran and nothing changed.
    Rejected,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Halt(kind) => write!(f, "halt({kind})"),
            other => write!(f, "{}", format!("{other:?}").to_lowercase()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Log {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Vec<u8>,
}

/// One executor's report. A field it cannot report is `None` and is compared only between the
/// executors that do report it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub status: Status,
    /// What the receipt charges: after refunds, with the calldata floor.
    pub gas_used: u64,
    /// EIP-7778 and EIP-8037: the transaction's block gas before refunds, split into its
    /// regular and state dimensions.
    pub block_regular_gas: Option<u64>,
    pub block_state_gas: Option<u64>,
    /// The block's `gas_used`, `max(regular, state)` of the one transaction.
    pub block_gas: u64,
    pub output: Option<Vec<u8>>,
    pub logs: Vec<Log>,
    pub post: World,
    /// The block access list of the block of this one transaction: what it read and changed
    /// at index 1. Not reported for a rejected transaction, whose block would be invalid.
    pub bal: Option<Bal>,
}

impl Outcome {
    /// A rejected transaction: the pre-state unchanged, nothing charged or logged.
    pub fn rejected(pre: &World) -> Self {
        Self {
            status: Status::Rejected,
            gas_used: 0,
            block_regular_gas: Some(0),
            block_state_gas: Some(0),
            block_gas: 0,
            output: Some(Vec::new()),
            logs: Vec::new(),
            post: pre.clone(),
            bal: None,
        }
    }
}

/// One field on which two reports differ, with both values as text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub field: String,
    pub left: String,
    pub right: String,
}

impl Difference {
    pub(crate) fn new(
        field: impl Into<String>,
        left: impl fmt::Display,
        right: impl fmt::Display,
    ) -> Self {
        Self {
            field: field.into(),
            left: left.to_string(),
            right: right.to_string(),
        }
    }

    /// What a crasher's signature groups by: the field without its account or slot (a block
    /// access list's field keeps the list it is about), and for the status both values, which
    /// tell one root cause from another.
    pub fn kind(&self) -> String {
        if self.field == "status" {
            return format!("status {}/{}", self.left, self.right);
        }
        if let Some(rest) = self.field.strip_prefix("bal:") {
            return match rest.split(':').collect::<Vec<_>>().as_slice() {
                ["order"] => "bal:order".to_string(),
                [_, list] => format!("bal:{list}"),
                _ => "bal:account".to_string(),
            };
        }
        self.field
            .split(':')
            .next()
            .unwrap_or(&self.field)
            .to_string()
    }

    pub fn to_json(&self) -> Json {
        Json::object(vec![
            ("field", Json::str(&self.field)),
            ("left", Json::str(&self.left)),
            ("right", Json::str(&self.right)),
        ])
    }
}

fn statuses_match(left: &Status, right: &Status) -> bool {
    match (left, right) {
        (Status::Failed, Status::Revert | Status::Halt(_) | Status::Failed)
        | (Status::Revert | Status::Halt(_), Status::Failed) => true,
        _ => left == right,
    }
}

fn logs_text(logs: &[Log]) -> String {
    let entries: Vec<String> = logs
        .iter()
        .map(|log| {
            let topics: Vec<String> = log.topics.iter().map(|topic| hex(&topic.0)).collect();
            format!(
                "{{{} [{}] {}}}",
                hex(&log.address.0),
                topics.join(" "),
                hex(&log.data)
            )
        })
        .collect();
    format!("[{}]", entries.join(", "))
}

/// Every field on which `left` and `right` differ, in a fixed order.
pub fn compare(left: &Outcome, right: &Outcome) -> Vec<Difference> {
    let mut differences = Vec::new();
    if !statuses_match(&left.status, &right.status) {
        differences.push(Difference::new("status", &left.status, &right.status));
    }
    if left.gas_used != right.gas_used {
        differences.push(Difference::new("gas_used", left.gas_used, right.gas_used));
    }
    if let (Some(a), Some(b)) = (left.block_regular_gas, right.block_regular_gas)
        && a != b
    {
        differences.push(Difference::new("block_regular_gas", a, b));
    }
    if let (Some(a), Some(b)) = (left.block_state_gas, right.block_state_gas)
        && a != b
    {
        differences.push(Difference::new("block_state_gas", a, b));
    }
    if left.block_gas != right.block_gas {
        differences.push(Difference::new(
            "block_gas",
            left.block_gas,
            right.block_gas,
        ));
    }
    if let (Some(a), Some(b)) = (&left.output, &right.output)
        && a != b
    {
        differences.push(Difference::new("output", hex(a), hex(b)));
    }
    if left.logs != right.logs {
        differences.push(Difference::new(
            "logs",
            logs_text(&left.logs),
            logs_text(&right.logs),
        ));
    }
    let addresses: BTreeSet<&Address> = left.post.keys().chain(right.post.keys()).collect();
    for address in addresses {
        let at = hex(&address.0);
        match (left.post.get(address), right.post.get(address)) {
            (Some(_), None) => differences.push(Difference::new(
                format!("account:{at}"),
                "present",
                "absent",
            )),
            (None, Some(_)) => differences.push(Difference::new(
                format!("account:{at}"),
                "absent",
                "present",
            )),
            (Some(a), Some(b)) => {
                if a.nonce != b.nonce {
                    differences.push(Difference::new(format!("nonce:{at}"), a.nonce, b.nonce));
                }
                if a.balance != b.balance {
                    differences.push(Difference::new(
                        format!("balance:{at}"),
                        crate::case::quantity(&a.balance.to_be_bytes()),
                        crate::case::quantity(&b.balance.to_be_bytes()),
                    ));
                }
                if a.code != b.code {
                    differences.push(Difference::new(
                        format!("code:{at}"),
                        hex(&a.code),
                        hex(&b.code),
                    ));
                }
                let keys: BTreeSet<&B256> = a.storage.keys().chain(b.storage.keys()).collect();
                for key in keys {
                    let value = |account: &crate::case::Account| {
                        account.storage.get(key).map_or("0x0".to_string(), |value| {
                            crate::case::quantity(&value.to_be_bytes())
                        })
                    };
                    let (x, y) = (value(a), value(b));
                    if x != y {
                        differences.push(Difference::new(
                            format!("storage:{at}:{}", hex(&key.0)),
                            x,
                            y,
                        ));
                    }
                }
            }
            (None, None) => {}
        }
    }
    if let (Some(a), Some(b)) = (&left.bal, &right.bal) {
        bal::compare(a, b, &mut differences);
    }
    differences
}

impl Outcome {
    pub fn to_json(&self) -> Json {
        let optional =
            |value: Option<u64>| value.map_or(Json::Null, |v| Json::Number(v.to_string()));
        Json::object(vec![
            ("status", Json::str(self.status.to_string())),
            ("gasUsed", Json::Number(self.gas_used.to_string())),
            ("blockRegularGas", optional(self.block_regular_gas)),
            ("blockStateGas", optional(self.block_state_gas)),
            ("blockGas", Json::Number(self.block_gas.to_string())),
            (
                "output",
                self.output
                    .as_ref()
                    .map_or(Json::Null, |output| Json::str(hex(output))),
            ),
            (
                "logs",
                Json::Array(
                    self.logs
                        .iter()
                        .map(|log| {
                            Json::object(vec![
                                ("address", Json::str(hex(&log.address.0))),
                                (
                                    "topics",
                                    Json::Array(
                                        log.topics
                                            .iter()
                                            .map(|topic| Json::str(hex(&topic.0)))
                                            .collect(),
                                    ),
                                ),
                                ("data", Json::str(hex(&log.data))),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("post", crate::case::alloc_json(&self.post)),
            (
                "bal",
                self.bal.as_ref().map_or(Json::Null, |bal| bal.to_json()),
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::Account;
    use primitives::U256;

    fn outcome() -> Outcome {
        let mut post = World::new();
        post.insert(
            Address([1; 20]),
            Account {
                nonce: 1,
                balance: U256::from_u64(10),
                ..Account::default()
            },
        );
        Outcome {
            status: Status::Success,
            gas_used: 21_000,
            block_regular_gas: Some(21_000),
            block_state_gas: Some(0),
            block_gas: 21_000,
            output: Some(vec![1]),
            logs: vec![],
            post,
            bal: None,
        }
    }

    #[test]
    fn equal_reports_have_no_difference() {
        assert!(compare(&outcome(), &outcome()).is_empty());
    }

    #[test]
    fn each_field_is_reported_once_with_both_values() {
        let left = outcome();
        let mut right = outcome();
        right.status = Status::Halt(HaltKind::OutOfGas);
        right.gas_used = 30_000;
        right.output = Some(vec![]);
        right
            .post
            .get_mut(&Address([1; 20]))
            .unwrap()
            .storage
            .insert(B256([9; 32]), U256::ONE);
        right.post.insert(Address([2; 20]), Account::default());
        let differences = compare(&left, &right);
        let fields: Vec<&str> = differences.iter().map(|d| d.field.as_str()).collect();
        assert_eq!(
            fields,
            [
                "status",
                "gas_used",
                "output",
                "storage:0x0101010101010101010101010101010101010101:0x0909090909090909090909090909090909090909090909090909090909090909",
                "account:0x0202020202020202020202020202020202020202",
            ]
        );
        assert_eq!(differences[0].right, "halt(OutOfGas)");
        assert_eq!(differences[0].kind(), "status success/halt(OutOfGas)");
        assert_eq!(differences[1].kind(), "gas_used");
        assert_eq!(differences[3].kind(), "storage");
        assert_eq!(
            (differences[3].left.as_str(), differences[3].right.as_str()),
            ("0x0", "0x1")
        );
    }

    #[test]
    fn an_unreported_field_is_not_compared() {
        let left = outcome();
        let mut right = outcome();
        right.status = Status::Failed;
        right.output = None;
        right.block_regular_gas = None;
        // A failed receipt matches a revert or a halt, never a success.
        assert_eq!(compare(&left, &right).len(), 1);
        let mut halted = outcome();
        halted.status = Status::Halt(HaltKind::StackUnderflow);
        assert!(compare(&halted, &right).is_empty());
        halted.status = Status::Revert;
        assert!(compare(&right, &halted).is_empty());
    }
}
