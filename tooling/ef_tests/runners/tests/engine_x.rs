//! `enginetest` on `blockchain_test_engine_x` fixtures, which take their genesis from the
//! file of their pre-allocation group.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value, json};

/// Writes an `engine_x` file with the fixtures `a`, `b` and `c`, which deliver the two blocks
/// of `enginetest_two_blocks.json` and share its genesis, after `edit` changed them.
fn engine_x_file(test: &str, edit: impl FnOnce(&mut Map<String, Value>)) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join("enginetest_two_blocks.json");
    let engine: Map<String, Value> =
        serde_json::from_slice(&std::fs::read(source).unwrap()).unwrap();
    let mut fixture = engine.values().next().unwrap().clone();
    let fields = fixture.as_object_mut().unwrap();
    let group = json!({
        "network": fields["network"],
        "genesis": fields.remove("genesisBlockHeader").unwrap(),
        "pre": fields.remove("pre").unwrap(),
    });
    fields.insert("preHash".to_string(), "0x01".into());

    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("pre_alloc")).unwrap();
    std::fs::create_dir_all(root.join("for_fork")).unwrap();
    std::fs::write(root.join("pre_alloc/0x01.json"), group.to_string()).unwrap();
    let mut fixtures: Map<String, Value> = ["a", "b", "c"]
        .map(|name| (name.to_string(), fixture.clone()))
        .into_iter()
        .collect();
    edit(&mut fixtures);
    let file = root.join("for_fork/fixtures.json");
    std::fs::write(&file, Value::Object(fixtures).to_string()).unwrap();
    file
}

/// The exit status, and whether each fixture that ran passed, by name.
fn run(file: &Path) -> (Option<i32>, Vec<(String, bool)>) {
    let output = Command::new(env!("CARGO_BIN_EXE_enginetest"))
        .arg("--json")
        .arg(file)
        .output()
        .expect("failed to run the binary");
    let results: Vec<Value> = serde_json::from_slice(&output.stdout).expect("a JSON array");
    let verdict = |r: &Value| (r["name"].as_str().unwrap().into(), r["pass"] == true);
    (output.status.code(), results.iter().map(verdict).collect())
}

fn verdicts(passed: [bool; 3]) -> Vec<(String, bool)> {
    ["a", "b", "c"]
        .map(String::from)
        .into_iter()
        .zip(passed)
        .collect()
}

#[test]
fn fixtures_of_a_group_pass_one_after_another() {
    let file = engine_x_file("engine_x_pass", |_| {});
    assert_eq!(run(&file), (Some(0), verdicts([true, true, true])));
}

/// The client can stay at a descendant of a fixture's last block that an earlier fixture
/// delivered: it may skip a forkchoice update to an ancestor of its head.
#[test]
fn a_fixture_that_ends_at_an_ancestor_of_the_head_passes() {
    let file = engine_x_file("engine_x_ancestor", |fixtures| {
        let payloads = fixtures["b"]["engineNewPayloads"].as_array_mut().unwrap();
        payloads.pop();
        let last = payloads[0]["params"][0]["blockHash"].clone();
        fixtures["b"]["lastblockhash"] = last;
    });
    assert_eq!(run(&file), (Some(0), verdicts([true, true, true])));
}

/// A fixture's last block is checked on a shared client too, and the fixture after a failed
/// one passes.
#[test]
fn a_failed_fixture_leaves_the_others_alone() {
    let file = engine_x_file("engine_x_fail", |fixtures| {
        fixtures["b"]["lastblockhash"] = format!("0x{}", "11".repeat(32)).into();
    });
    assert_eq!(run(&file), (Some(1), verdicts([true, false, true])));
}

#[test]
fn a_fixture_of_another_network_than_its_group_fails() {
    let file = engine_x_file("engine_x_network", |fixtures| {
        fixtures["b"]["network"] = "Heze".into();
    });
    assert_eq!(run(&file), (Some(1), verdicts([true, false, true])));
}

/// Without its group's file a fixture cannot run, which is not a failure of the fixture.
#[test]
fn a_missing_group_is_a_runner_error() {
    let file = engine_x_file("engine_x_missing", |fixtures| {
        fixtures["b"]["preHash"] = "0x02".into();
    });
    assert_eq!(run(&file), (Some(2), Vec::new()));
}
