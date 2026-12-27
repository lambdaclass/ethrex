use super::*;
use ethrex_storage::EngineType;

fn empty_store() -> Store {
    Store::new("", EngineType::InMemory).expect("in-memory store")
}

#[test]
fn classify_forkchoice_error_maps_store_error_to_internal_never_invalid() {
    use super::{InvalidForkChoice, RpcErr, classify_forkchoice_error};
    use ethrex_storage::error::StoreError;

    let store = empty_store();
    let err = classify_forkchoice_error(
        &store,
        InvalidForkChoice::StoreError(StoreError::Custom("simulated disk I/O failure".to_string())),
    )
    .expect_err("local StoreError must return Err(RpcErr::Internal), never PayloadStatus::INVALID");

    match err {
        RpcErr::Internal(msg) => assert!(
            msg.contains("simulated disk I/O failure"),
            "unexpected internal error message: {msg}"
        ),
        other => panic!("expected RpcErr::Internal, got {other:?}"),
    }
}

#[tokio::test]
async fn classify_forkchoice_error_maps_protocol_invalid_and_recoverable_variants_exactly() {
    use super::{
        ForkChoiceErrorAction, InvalidAncestorsCheck, InvalidForkChoice, RpcErr,
        check_invalid_ancestors, classify_forkchoice_error,
    };
    use crate::types::payload::PayloadValidationStatus;
    use ethrex_blockchain::error::ForkChoiceElement;
    use ethrex_common::{U256, types::BlockHeader};

    let store = empty_store();

    // Recoverable missing-head / unreachable-state variants -> StartSync.
    for err in [
        InvalidForkChoice::Syncing,
        InvalidForkChoice::StateNotReachable,
    ] {
        assert!(
            matches!(
                classify_forkchoice_error(&store, err),
                Ok(ForkChoiceErrorAction::StartSync)
            ),
            "expected StartSync"
        );
    }

    // Missing replay bodies -> FetchBodies (no full sync).
    let missing_hash = H256::repeat_byte(0xab);
    assert!(matches!(
        classify_forkchoice_error(&store, InvalidForkChoice::MissingBodies(vec![missing_hash])),
        Ok(ForkChoiceErrorAction::FetchBodies(hashes)) if hashes == vec![missing_hash]
    ));

    // UnlinkedHead / ReorgDeferred / UnexecutedHead -> SYNCING without starting a sync (#7792).
    for err in [
        InvalidForkChoice::UnlinkedHead,
        InvalidForkChoice::ReorgDeferred,
        InvalidForkChoice::UnexecutedHead,
    ] {
        assert!(
            matches!(
                classify_forkchoice_error(&store, err),
                Ok(ForkChoiceErrorAction::Respond(resp))
                    if resp.payload_status.status == PayloadValidationStatus::Syncing
            ),
            "expected SYNCING response without StartSync"
        );
    }

    // Valid already-canonical ancestor -> ValidAlreadyCanonical.
    assert!(matches!(
        classify_forkchoice_error(&store, InvalidForkChoice::NewHeadAlreadyCanonical),
        Ok(ForkChoiceErrorAction::ValidAlreadyCanonical)
    ));

    // Invalid forkchoice state variants -> -38002 InvalidForkChoiceState.
    for err in [
        InvalidForkChoice::Disconnected(ForkChoiceElement::Head, ForkChoiceElement::Finalized),
        InvalidForkChoice::ElementNotFound(ForkChoiceElement::Safe),
        InvalidForkChoice::Unordered,
    ] {
        assert!(
            matches!(
                classify_forkchoice_error(&store, err),
                Err(RpcErr::InvalidForkChoiceState(_))
            ),
            "expected RpcErr::InvalidForkChoiceState"
        );
    }

    // TooDeepReorg -> -38006 TooDeepReorg.
    assert!(matches!(
        classify_forkchoice_error(
            &store,
            InvalidForkChoice::TooDeepReorg {
                reorg_depth: 500,
                limit: 128,
            }
        ),
        Err(RpcErr::TooDeepReorg(_))
    ));

    // InvalidAncestor with known PoS header -> INVALID with exact ancestor hash.
    let pos_header = BlockHeader {
        number: 10,
        difficulty: U256::zero(),
        ..Default::default()
    };
    let pos_hash = pos_header.hash();
    store.add_block_header(pos_hash, pos_header).await.unwrap();
    let Ok(ForkChoiceErrorAction::Respond(resp)) =
        classify_forkchoice_error(&store, InvalidForkChoice::InvalidAncestor(pos_hash))
    else {
        panic!("expected Respond for PoS InvalidAncestor");
    };
    assert_eq!(resp.payload_status.status, PayloadValidationStatus::Invalid);
    assert_eq!(resp.payload_status.latest_valid_hash, Some(pos_hash));
    assert!(resp.payload_status.validation_error.is_some());

    // InvalidAncestor with terminal PoW header (number > 0, difficulty > 0) -> INVALID
    // with latestValidHash == 0x00..00 per Engine API paris.md (both replay and cached paths).
    let pow_header = BlockHeader {
        number: 9,
        difficulty: U256::from(1000u64),
        ..Default::default()
    };
    let pow_hash = pow_header.hash();
    store.add_block_header(pow_hash, pow_header).await.unwrap();
    let Ok(ForkChoiceErrorAction::Respond(resp)) =
        classify_forkchoice_error(&store, InvalidForkChoice::InvalidAncestor(pow_hash))
    else {
        panic!("expected Respond for PoW InvalidAncestor");
    };
    assert_eq!(resp.payload_status.status, PayloadValidationStatus::Invalid);
    assert_eq!(resp.payload_status.latest_valid_hash, Some(H256::zero()));

    let invalid_pos_child = H256::repeat_byte(0xcd);
    store
        .set_latest_valid_ancestor(invalid_pos_child, pow_hash)
        .await
        .unwrap();
    let Ok(InvalidAncestorsCheck::Invalid(cached_resp)) =
        check_invalid_ancestors(&store, None, invalid_pos_child).await
    else {
        panic!("expected cached Invalid response for child of terminal PoW block");
    };
    assert_eq!(
        cached_resp.payload_status.latest_valid_hash,
        Some(H256::zero())
    );

    // InvalidAncestor with unknown header -> INVALID with latestValidHash == None (null).
    let unknown_ancestor = H256::repeat_byte(0xab);
    let Ok(ForkChoiceErrorAction::Respond(resp)) =
        classify_forkchoice_error(&store, InvalidForkChoice::InvalidAncestor(unknown_ancestor))
    else {
        panic!("expected Respond for unknown InvalidAncestor");
    };
    assert_eq!(resp.payload_status.status, PayloadValidationStatus::Invalid);
    assert_eq!(resp.payload_status.latest_valid_hash, None);

    // PreMergeBlock -> INVALID with latestValidHash == 0x00..00 per Engine API spec.
    let Ok(ForkChoiceErrorAction::Respond(resp)) =
        classify_forkchoice_error(&store, InvalidForkChoice::PreMergeBlock)
    else {
        panic!("expected Respond for PreMergeBlock");
    };
    assert_eq!(resp.payload_status.status, PayloadValidationStatus::Invalid);
    assert_eq!(resp.payload_status.latest_valid_hash, Some(H256::zero()));

    // InvalidHeadHash / InvalidHead -> INVALID with latestValidHash == None (never
    // fabricating an unrelated canonical head hash).
    for err in [
        InvalidForkChoice::InvalidHeadHash,
        InvalidForkChoice::InvalidHead,
    ] {
        let Ok(ForkChoiceErrorAction::Respond(resp)) = classify_forkchoice_error(&store, err)
        else {
            panic!("expected Respond for protocol-invalid head");
        };
        assert_eq!(resp.payload_status.status, PayloadValidationStatus::Invalid);
        assert_eq!(resp.payload_status.latest_valid_hash, None);
        assert!(resp.payload_status.validation_error.is_some());
    }
}

#[tokio::test]
async fn mined_pow_ancestor_normalizes_to_zero_hash_and_pos_preserves_hash() {
    use super::{ForkChoiceErrorAction, InvalidForkChoice, classify_forkchoice_error};
    use crate::types::payload::PayloadValidationStatus;
    use ethrex_common::{
        U256,
        types::{BlockHeader, Genesis},
    };
    use ethrex_storage::{EngineType, Store};

    let mut store = Store::new("", EngineType::InMemory).unwrap();
    store.add_initial_state(Genesis::default()).await.unwrap();
    let genesis_header = store.get_block_header(0).unwrap().unwrap();

    // Mined pre-merge PoW block (height >= 1, difficulty > 0): Engine API `paris.md` and
    // Geth `invalid()` both normalize `latestValidHash` to `0x00..00`.
    let mined_pow = BlockHeader {
        parent_hash: genesis_header.hash(),
        number: 1,
        difficulty: U256::from(0x20000u64),
        ..Default::default()
    };
    let mined_pow_hash = mined_pow.hash();
    store
        .add_block_header(mined_pow_hash, mined_pow)
        .await
        .unwrap();
    let Ok(ForkChoiceErrorAction::Respond(pow_resp)) =
        classify_forkchoice_error(&store, InvalidForkChoice::InvalidAncestor(mined_pow_hash))
    else {
        panic!("expected Respond for mined PoW InvalidAncestor");
    };
    assert_eq!(
        pow_resp.payload_status.status,
        PayloadValidationStatus::Invalid
    );
    assert_eq!(
        pow_resp.payload_status.latest_valid_hash,
        Some(H256::zero())
    );

    // Post-merge PoS block (difficulty == 0): preserves its own block hash.
    let pos_block = BlockHeader {
        parent_hash: mined_pow_hash,
        number: 2,
        difficulty: U256::zero(),
        ..Default::default()
    };
    let pos_hash = pos_block.hash();
    store.add_block_header(pos_hash, pos_block).await.unwrap();
    let Ok(ForkChoiceErrorAction::Respond(pos_resp)) =
        classify_forkchoice_error(&store, InvalidForkChoice::InvalidAncestor(pos_hash))
    else {
        panic!("expected Respond for PoS InvalidAncestor");
    };
    assert_eq!(
        pos_resp.payload_status.status,
        PayloadValidationStatus::Invalid
    );
    assert_eq!(pos_resp.payload_status.latest_valid_hash, Some(pos_hash));
}

#[tokio::test]
async fn ethrex_nonzero_difficulty_genesis_fixture_returns_genesis_hash() {
    use super::{ForkChoiceErrorAction, InvalidForkChoice, classify_forkchoice_error};
    use crate::types::payload::PayloadValidationStatus;
    use ethrex_common::types::Genesis;
    use ethrex_storage::{EngineType, Store};
    use std::path::Path;

    // Local ethrex compatibility contract (not Geth `invalid()` parity, which checks
    // `difficulty != 0` without a height guard): `fixtures/genesis/execution-api.json`
    // configures a non-zero difficulty on genesis block 0, and ethrex's Engine API tests
    // (`crates/networking/rpc/engine/payload.rs`) require `latestValidHash == Some(genesis)`.
    let fixture_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/genesis/execution-api.json");
    let genesis: Genesis = serde_json::from_str(
        &std::fs::read_to_string(&fixture_path).expect("read execution-api.json"),
    )
    .expect("parse execution-api.json");
    let mut store = Store::new("", EngineType::InMemory).unwrap();
    store.add_initial_state(genesis).await.unwrap();
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    assert!(!genesis_header.difficulty.is_zero());

    let Ok(ForkChoiceErrorAction::Respond(resp)) = classify_forkchoice_error(
        &store,
        InvalidForkChoice::InvalidAncestor(genesis_header.hash()),
    ) else {
        panic!("expected Respond for genesis InvalidAncestor");
    };
    assert_eq!(resp.payload_status.status, PayloadValidationStatus::Invalid);
    assert_eq!(
        resp.payload_status.latest_valid_hash,
        Some(genesis_header.hash())
    );
}
