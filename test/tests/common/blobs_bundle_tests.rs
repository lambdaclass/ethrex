use ethrex_common::types::{
    BYTES_PER_BLOB, BlobsBundle, BlobsBundleError, Fork, blobs_bundle::blob_from_bytes,
};

/// Helper: create a valid blob bundle with one blob for pre-Osaka (version 0).
fn valid_bundle_and_tx() -> (BlobsBundle, ethrex_common::types::EIP4844Transaction) {
    let blobs = vec![blob_from_bytes("Hello, world!".as_bytes().into()).unwrap()];
    let bundle = BlobsBundle::create_from_blobs(&blobs, None).unwrap();
    let blob_versioned_hashes = bundle.generate_versioned_hashes();

    let tx = ethrex_common::types::EIP4844Transaction {
        blob_versioned_hashes,
        ..Default::default()
    };
    (bundle, tx)
}

#[test]
fn validate_cheap_accepts_valid_blobs() {
    let (bundle, tx) = valid_bundle_and_tx();
    assert!(bundle.validate_cheap(&tx, Fork::Prague).is_ok());
}

#[test]
fn validate_cheap_rejects_empty_bundle() {
    let bundle = BlobsBundle::empty();
    let tx = ethrex_common::types::EIP4844Transaction::default();

    assert!(matches!(
        bundle.validate_cheap(&tx, Fork::Prague),
        Err(BlobsBundleError::BlobBundleEmptyError)
    ));
}

#[test]
fn validate_cheap_rejects_wrong_lengths() {
    // Bundle with 1 blob but 2 commitments
    let blobs = vec![blob_from_bytes("data".as_bytes().into()).unwrap()];
    let mut bundle = BlobsBundle::create_from_blobs(&blobs, None).unwrap();
    let blob_versioned_hashes = bundle.generate_versioned_hashes();

    let tx = ethrex_common::types::EIP4844Transaction {
        blob_versioned_hashes,
        ..Default::default()
    };

    // Add an extra commitment to cause a length mismatch
    bundle.commitments.push([0u8; 48]);

    assert!(matches!(
        bundle.validate_cheap(&tx, Fork::Prague),
        Err(BlobsBundleError::BlobsBundleWrongLen)
    ));
}

#[test]
fn validate_cheap_rejects_version_fork_mismatch() {
    // version-0 bundle on Osaka fork should fail
    let (bundle, tx) = valid_bundle_and_tx();
    assert!(matches!(
        bundle.validate_cheap(&tx, Fork::Osaka),
        Err(BlobsBundleError::InvalidBlobVersionForFork)
    ));
}

#[test]
fn validate_cheap_rejects_wrong_versioned_hashes() {
    let (bundle, mut tx) = valid_bundle_and_tx();
    // Replace the versioned hash with a bogus one
    tx.blob_versioned_hashes = vec![ethrex_common::H256::zero()];

    assert!(matches!(
        bundle.validate_cheap(&tx, Fork::Prague),
        Err(BlobsBundleError::BlobVersionedHashesError)
    ));
}

#[test]
fn validate_cheap_passes_with_invalid_kzg_proofs() {
    // Create a bundle with valid structure but invalid KZG proofs.
    // validate_cheap() should pass (KZG skipped), validate() should fail.
    let blobs = vec![[0u8; BYTES_PER_BLOB]];
    let valid_bundle = BlobsBundle::create_from_blobs(&blobs, None).unwrap();

    // Use valid commitments but zero out proofs to make KZG invalid
    let bundle = BlobsBundle {
        blobs,
        commitments: valid_bundle.commitments,
        proofs: vec![[0u8; 48]], // invalid proof
        version: 0,
    };

    let blob_versioned_hashes = bundle.generate_versioned_hashes();
    let tx = ethrex_common::types::EIP4844Transaction {
        blob_versioned_hashes,
        ..Default::default()
    };

    // Cheap validation passes (no KZG check)
    assert!(
        bundle.validate_cheap(&tx, Fork::Prague).is_ok(),
        "validate_cheap should pass with structurally valid but KZG-invalid bundle"
    );

    // Full validation fails on KZG proof
    let result = bundle.validate(&tx, Fork::Prague);
    assert!(
        result.is_err(),
        "validate should fail for invalid KZG proofs, but got Ok"
    );
    let err = result.unwrap_err();
    assert!(
        matches!(
            err,
            BlobsBundleError::BlobToCommitmentAndProofError | BlobsBundleError::Kzg(_)
        ),
        "validate should fail with a KZG-related error, got: {err:?}"
    );
}

/// Regression (`kzg-sidecar-constraints`): EIP-7594 limits a single transaction to 6
/// blobs. A 7-blob transaction must be rejected on Osaka, even though the per-block
/// limit is higher.
#[test]
fn validate_cheap_rejects_more_than_six_blobs_per_tx_on_osaka() {
    // Build one valid Osaka (version 1) blob, then replicate it to 7 blobs so the
    // bundle stays structurally valid (matching commitments / cell-proofs / hashes)
    // and the only thing wrong is the per-transaction blob count.
    let one = BlobsBundle::create_from_blobs(&vec![[0u8; BYTES_PER_BLOB]], Some(1)).unwrap();
    let bundle = BlobsBundle {
        blobs: vec![one.blobs[0]; 7],
        commitments: vec![one.commitments[0]; 7],
        proofs: one.proofs.repeat(7),
        version: 1,
    };
    let tx = ethrex_common::types::EIP4844Transaction {
        blob_versioned_hashes: bundle.generate_versioned_hashes(),
        ..Default::default()
    };

    assert!(
        bundle.validate_cheap(&tx, Fork::Osaka).is_err(),
        "a transaction with more than 6 blobs must be rejected on Osaka (EIP-7594)"
    );
}

/// Regression (`kzg-sidecar-constraints`): on Osaka the only valid blob wrapper
/// version is 1. A version-2 bundle must be rejected, not merely any non-zero version.
#[test]
fn validate_cheap_rejects_noncanonical_wrapper_version_on_osaka() {
    let bundle = BlobsBundle::create_from_blobs(&vec![[0u8; BYTES_PER_BLOB]], Some(2)).unwrap();
    let tx = ethrex_common::types::EIP4844Transaction {
        blob_versioned_hashes: bundle.generate_versioned_hashes(),
        ..Default::default()
    };

    assert!(
        matches!(
            bundle.validate_cheap(&tx, Fork::Osaka),
            Err(BlobsBundleError::InvalidBlobVersionForFork)
        ),
        "wrapper version 2 must be rejected on Osaka (only version 1 is valid)"
    );
}

/// A one-blob version-1 bundle in its eth/72 elided form (commitments and cell proofs, no
/// blobs) with a transaction committing to it.
fn elided_v1_bundle_and_tx() -> (BlobsBundle, ethrex_common::types::EIP4844Transaction) {
    let full = BlobsBundle::create_from_blobs(&vec![[0u8; BYTES_PER_BLOB]], Some(1)).unwrap();
    let tx = ethrex_common::types::EIP4844Transaction {
        blob_versioned_hashes: full.generate_versioned_hashes(),
        ..Default::default()
    };
    let elided = BlobsBundle {
        blobs: Vec::new(),
        ..full
    };
    (elided, tx)
}

#[test]
fn validate_elided_accepts_a_v1_bundle_on_osaka() {
    let (bundle, tx) = elided_v1_bundle_and_tx();
    assert!(bundle.validate_elided(&tx, Fork::Osaka).is_ok());
}

/// The elided form only exists with the EIP-7594 cell-proof wrapper, version 1: version 0
/// and every version above 1 are rejected, not only version 0.
#[test]
fn validate_elided_rejects_every_wrapper_version_but_1() {
    for version in [0, 2, 255] {
        let (mut bundle, tx) = elided_v1_bundle_and_tx();
        bundle.version = version;
        assert!(
            matches!(
                bundle.validate_elided(&tx, Fork::Osaka),
                Err(BlobsBundleError::InvalidBlobVersionForFork)
            ),
            "wrapper version {version} must be rejected"
        );
    }
}

/// eth/72 (and so the elided form) starts at Osaka.
#[test]
fn validate_elided_rejects_a_fork_before_osaka() {
    let (bundle, tx) = elided_v1_bundle_and_tx();
    assert!(matches!(
        bundle.validate_elided(&tx, Fork::Prague),
        Err(BlobsBundleError::InvalidBlobVersionForFork)
    ));
}

/// A bundle that carries its blobs is not elided: checking it without its KZG proofs would
/// admit blobs nobody verified.
#[test]
fn validate_elided_rejects_a_bundle_with_blobs() {
    let full = BlobsBundle::create_from_blobs(&vec![[0u8; BYTES_PER_BLOB]], Some(1)).unwrap();
    let tx = ethrex_common::types::EIP4844Transaction {
        blob_versioned_hashes: full.generate_versioned_hashes(),
        ..Default::default()
    };
    assert!(matches!(
        full.validate_elided(&tx, Fork::Osaka),
        Err(BlobsBundleError::UnexpectedBlobs)
    ));
}

/// The one-blob elided bundle repeated `count` times, with a transaction committing to every
/// copy, so each commitment still hashes to its versioned hash.
fn elided_v1_bundle_and_tx_of(
    count: usize,
) -> (BlobsBundle, ethrex_common::types::EIP4844Transaction) {
    let (one, tx) = elided_v1_bundle_and_tx();
    let bundle = BlobsBundle {
        commitments: one.commitments.repeat(count),
        proofs: one.proofs.repeat(count),
        ..one
    };
    let tx = ethrex_common::types::EIP4844Transaction {
        blob_versioned_hashes: tx.blob_versioned_hashes.repeat(count),
        ..tx
    };
    (bundle, tx)
}

/// From Osaka a transaction carries at most 6 blobs (EIP-7594), so an elided bundle of 6 is
/// accepted.
#[test]
fn validate_elided_accepts_six_blobs_on_osaka() {
    let (bundle, tx) = elided_v1_bundle_and_tx_of(6);
    assert!(bundle.validate_elided(&tx, Fork::Osaka).is_ok());
}

/// Seven blobs fit the per-block limit of 9 but break the per-transaction cap of 6 from
/// Osaka (EIP-7594), which holds for the elided form as for the full one.
#[test]
fn validate_elided_rejects_seven_blobs_on_osaka() {
    let (bundle, tx) = elided_v1_bundle_and_tx_of(7);
    assert!(matches!(
        bundle.validate_elided(&tx, Fork::Osaka),
        Err(BlobsBundleError::MaxBlobsExceeded)
    ));
}
