//! Oracle 3: geth's `evm t8n` at `GETH_VERSION`, as a subprocess. It gets the same signed bytes
//! (`--input.txs` as an RLP body) and runs a whole block, so its pre-state carries the system
//! contracts its post-block calls need and its post-state and block access list leave out what
//! the system calls touch.

use std::path::PathBuf;
use std::process::Command;

use primitives::Address;

use super::system_contracts::{SYSTEM_ADDRESSES, SYSTEM_CONTRACTS};
use super::t8n::{self, Scratch};
use super::{Error, Oracle};
use crate::case::{
    Account, CHAIN_ID, Case, CaseFork, alloc_json, env_json, hex, parse_address, parse_bytes, rlp,
};
use crate::json::Json;
use crate::outcome::{Outcome, Status};

pub struct Geth {
    pub binary: PathBuf,
}

impl Geth {
    /// geth's `evm` at `binary`, which must report the release `pin` names: `evm --version`
    /// prints `evm version 1.17.8-stable-a5790770` for `v1.17.8`.
    pub fn locate(binary: PathBuf, pin: &str) -> Result<Self, String> {
        let output = Command::new(&binary)
            .arg("--version")
            .output()
            .map_err(|error| format!("cannot run {} --version: {error}", binary.display()))?;
        let text = String::from_utf8_lossy(&output.stdout);
        let Some(installed) = release(&text) else {
            return Err(format!(
                "{} --version names no release: {:?}",
                binary.display(),
                text.trim()
            ));
        };
        if installed != pin.trim_start_matches('v') {
            return Err(format!(
                "{} is geth's evm {installed}, the fuzzer pins {pin}",
                binary.display()
            ));
        }
        Ok(Self { binary })
    }
}

/// The release `evm --version` names, without its `v` and build suffix: `1.17.8` from
/// `evm version 1.17.8-stable-a5790770`.
fn release(text: &str) -> Option<&str> {
    let mut words = text.split_whitespace();
    words.find(|word| *word == "version")?;
    let version = words.next()?.trim_start_matches('v');
    version
        .split('-')
        .next()
        .filter(|release| !release.is_empty())
}

fn system_contracts() -> Vec<(Address, Account)> {
    SYSTEM_CONTRACTS
        .iter()
        .filter_map(|(address, code)| {
            Some((
                parse_address(address)?,
                Account {
                    nonce: 1,
                    code: parse_bytes(code)?,
                    ..Account::default()
                },
            ))
        })
        .collect()
}

/// The block body t8n reads from a `.rlp` file: `rlp([tx, ...])`, a typed transaction as a
/// byte string, a legacy one as its list.
pub fn body(raw: &[u8], legacy: bool) -> String {
    let mut items = Vec::new();
    if legacy {
        items.extend_from_slice(raw);
    } else {
        rlp::bytes(&mut items, raw);
    }
    let mut list = Vec::new();
    rlp::list(&mut list, &items);
    Json::str(hex(&list)).pretty()
}

impl Oracle for Geth {
    fn name(&self) -> &'static str {
        "geth"
    }

    fn run(&self, case: &Case) -> Result<Outcome, Error> {
        let scratch = Scratch::new("geth")?;
        let contracts = system_contracts();
        let mut pre = case.pre.clone();
        for (address, account) in &contracts {
            pre.insert(*address, account.clone());
        }
        let mut env = env_json(&case.env);
        env.push(("withdrawals", Json::Array(Vec::new())));
        env.push(("parentBeaconBlockRoot", Json::str(hex(&[0u8; 32]))));
        scratch.write("alloc.json", &alloc_json(&pre).pretty())?;
        scratch.write("env.json", &Json::object(env).pretty())?;
        scratch.write("txs.rlp", &body(&case.tx.encode(), case.tx.is_legacy()))?;
        let mut command = Command::new(&self.binary);
        command.args([
            "t8n",
            "--input.alloc=alloc.json",
            "--input.env=env.json",
            "--input.txs=txs.rlp",
            "--output.basedir=out",
            "--output.result=result.json",
            "--output.alloc=alloc.json",
            &format!("--state.fork={}", case.fork.t8n_name()),
            &format!("--state.chainid={CHAIN_ID}"),
            "--state.reward=-1",
        ]);
        t8n::run(command, &scratch)?;
        let mut ignore: Vec<Address> = contracts.iter().map(|(address, _)| *address).collect();
        ignore.extend(
            SYSTEM_ADDRESSES
                .iter()
                .filter_map(|address| parse_address(address)),
        );
        let result = scratch.read_json("out/result.json")?;
        let mut outcome = t8n::outcome(
            case,
            &result,
            &scratch.read_json("out/alloc.json")?,
            &ignore,
        )?;
        if outcome.status != Status::Rejected && case.fork == CaseFork::Amsterdam {
            outcome.bal = Some(t8n::block_access_list(&result, &ignore)?);
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::release;

    #[test]
    fn the_release_is_read_from_the_version_line() {
        assert_eq!(
            release("evm version 1.17.8-stable-a5790770\n"),
            Some("1.17.8")
        );
        assert_eq!(release("evm version v1.17.8"), Some("1.17.8"));
        for bad in [
            "",
            "evm",
            "evm version",
            "evm version -stable",
            "geth 1.17.8",
        ] {
            assert_eq!(release(bad), None, "{bad}");
        }
    }
}
