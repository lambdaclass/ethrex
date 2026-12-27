use ethrex_rpc::engine::client_version::{ClientVersionV1, GetClientVersionV1Request};
use ethrex_rpc::rpc::{ClientVersion, RpcHandler};
use ethrex_rpc::test_utils::{default_context_with_storage, raw_params};
use ethrex_rpc::utils::{RpcErrorMetadata, RpcRequest};
use ethrex_storage::{EngineType, Store};
use serde_json::{Value, json};

#[tokio::test]
async fn test_get_client_version_v1() {
    // Create request with a mock consensus client version
    let body = r#"{
        "jsonrpc": "2.0",
        "method": "engine_getClientVersionV1",
        "params": [{
            "code": "LH",
            "name": "Lighthouse",
            "version": "v4.6.0",
            "commit": "0xabcd1234"
        }],
        "id": 1
    }"#;
    let request: RpcRequest = serde_json::from_str(body).unwrap();

    // Setup storage
    let storage = Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");

    // Process request
    let context = default_context_with_storage(storage).await;
    let result = GetClientVersionV1Request::call(&request, context.clone()).await;

    // Verify the response
    assert!(result.is_ok());
    let response_value = result.unwrap();

    // Response should be an array
    let response_array = response_value
        .as_array()
        .expect("Response should be an array");
    assert_eq!(
        response_array.len(),
        1,
        "Should return exactly one client version"
    );

    // Verify the client version fields match the test context
    // Test context uses: name="ethrex", version="0.1.0", commit="abcd1234"
    let client_version = &response_array[0];
    assert_eq!(client_version["code"], "EX");
    assert_eq!(client_version["name"], "ethrex");
    assert_eq!(client_version["version"], "v0.1.0");
    // `commit` is `DATA, 4 bytes`, which is 0x-prefixed hex (execution-apis common.md).
    assert_eq!(client_version["commit"], "0xabcd1234");
}

#[tokio::test]
async fn test_get_client_version_v1_missing_params() {
    let body = r#"{
        "jsonrpc": "2.0",
        "method": "engine_getClientVersionV1",
        "params": [],
        "id": 1
    }"#;
    let request: RpcRequest = serde_json::from_str(body).unwrap();

    let result = GetClientVersionV1Request::parse(&request.params);
    assert!(result.is_err());
}

#[tokio::test]
async fn test_get_client_version_v1_no_params() {
    let body = r#"{
        "jsonrpc": "2.0",
        "method": "engine_getClientVersionV1",
        "id": 1
    }"#;
    let request: RpcRequest = serde_json::from_str(body).unwrap();

    let result = GetClientVersionV1Request::parse(&request.params);
    assert!(result.is_err());
}

#[tokio::test]
async fn test_client_version_v1_accepts_unknown_client_codes() {
    // Clients MUST accommodate receiving any two-letter ClientCode
    let body = r#"{
        "jsonrpc": "2.0",
        "method": "engine_getClientVersionV1",
        "params": [{
            "code": "XX",
            "name": "UnknownClient",
            "version": "v1.0.0",
            "commit": "0x12345678"
        }],
        "id": 1
    }"#;
    let request: RpcRequest = serde_json::from_str(body).unwrap();

    let storage = Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
    let context = default_context_with_storage(storage).await;
    let result = GetClientVersionV1Request::call(&request, context.clone()).await;

    assert!(result.is_ok(), "Should accept unknown client codes");
}

/// A `ClientVersionV1` is an object whose code is two letters, of either case, and whose
/// commit is 4 bytes of `DATA` (execution-apis identification.md); anything else is an
/// invalid parameter.
#[test]
fn test_client_version_v1_refuses_malformed_client_versions() {
    let parse = |client_version: Value| {
        let params = raw_params(&Some(vec![client_version]));
        GetClientVersionV1Request::parse(&params).map(|_| ())
    };
    let client_version = |code: &str, commit: &str| json!({"code": code, "name": "Lighthouse", "version": "v4.6.0", "commit": commit});

    for (code, commit) in [
        ("LH", "0xabcd1234"),
        ("lh", "0xABCD1234"),
        ("QQ", "0x00000000"),
    ] {
        assert!(
            parse(client_version(code, commit)).is_ok(),
            "{code} {commit}"
        );
    }

    let mut malformed: Vec<Value> = ["", "L", "LHX", "L1", "L ", "\u{e9}", "0x"]
        .map(|code| client_version(code, "0xabcd1234"))
        .into();
    malformed.extend(
        [
            "",
            "0x",
            "abcd1234",
            "0xabcd12",
            "0xabcd123",
            "0xabcd12345",
            "0xabcd123456",
            "0Xabcd1234",
            "0x0xabcd12",
            "0xabcd12zz",
        ]
        .map(|commit| client_version("LH", commit)),
    );
    for field in ["code", "name", "version", "commit"] {
        let mut missing = client_version("LH", "0xabcd1234");
        missing.as_object_mut().unwrap().remove(field);
        malformed.push(missing);
    }
    malformed.extend([
        json!(["LH", "Lighthouse", "v4.6.0", "0xabcd1234"]),
        json!([client_version("LH", "0xabcd1234")]),
        json!("LH"),
        json!(null),
    ]);
    for client_version in malformed {
        let error = parse(client_version.clone()).expect_err(&client_version.to_string());
        assert_eq!(
            RpcErrorMetadata::from(error).code,
            -32602,
            "{client_version}"
        );
    }
}

#[test]
fn test_from_client_version() {
    let cv = ClientVersion::new(
        "ethrex".to_string(),
        "0.1.0".to_string(),
        "rpc/engine_getClientVersionV1".to_string(), // Branch with slash
        "abc12345def67890".to_string(),              // Long commit hash
        "x86_64-apple-darwin".to_string(),
        "1.70.0".to_string(),
    );

    let client_version = ClientVersionV1::from_client_version(&cv);

    assert_eq!(client_version.code, "EX");
    assert_eq!(client_version.name, "ethrex");
    assert_eq!(client_version.version, "v0.1.0");
    // Commit should be the first 4 bytes, as 0x-prefixed DATA
    assert_eq!(client_version.commit, "0xabc12345");
}

#[test]
fn test_from_client_version_full_commit() {
    let cv = ClientVersion::new(
        "ethrex".to_string(),
        "0.1.0".to_string(),
        "main".to_string(),
        "abc12345def67890abc12345def67890abcdef01".to_string(), // Full 40-char SHA
        "x86_64-apple-darwin".to_string(),
        "1.70.0".to_string(),
    );

    let client_version = ClientVersionV1::from_client_version(&cv);

    // Commit should be the first 4 bytes, as 0x-prefixed DATA
    assert_eq!(client_version.commit, "0xabc12345");
}

fn client_version_with_commit(commit: &str) -> ClientVersionV1 {
    ClientVersionV1::from_client_version(&ClientVersion::new(
        "ethrex".to_string(),
        "0.1.0".to_string(),
        "main".to_string(),
        commit.to_string(),
        "x86_64-apple-darwin".to_string(),
        "1.70.0".to_string(),
    ))
}

#[test]
fn test_from_client_version_commit_is_lowercase_data_whatever_the_input_prefix_or_case() {
    assert_eq!(
        client_version_with_commit("0xABC12345DEF67890").commit,
        "0xabc12345"
    );
    assert_eq!(
        client_version_with_commit("ABC12345DEF67890").commit,
        "0xabc12345"
    );
}

#[test]
fn test_from_client_version_commit_without_four_hex_bytes_is_zero() {
    for commit in ["", "abc123", "unknown-commit", "0x"] {
        assert_eq!(
            client_version_with_commit(commit).commit,
            "0x00000000",
            "{commit:?}"
        );
    }
}

#[test]
fn test_client_version_v1_serialization() {
    let client_version = ClientVersionV1 {
        code: "EX".to_string(),
        name: "ethrex".to_string(),
        version: "v0.1.0".to_string(),
        commit: "0xabcd1234".to_string(),
    };

    let serialized = serde_json::to_value(&client_version).unwrap();
    assert_eq!(serialized["code"], "EX");
    assert_eq!(serialized["name"], "ethrex");
    assert_eq!(serialized["version"], "v0.1.0");
    assert_eq!(serialized["commit"], "0xabcd1234");

    // Test deserialization
    let deserialized: ClientVersionV1 = serde_json::from_value(serialized).unwrap();
    assert_eq!(deserialized, client_version);
}
