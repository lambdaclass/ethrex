//! EIP-8151 `ecrecover` pricing and its code check (invariants `REC-*`).

use bytes::Bytes;
use ethrex_common::{Address, H256, U256};
use ethrex_soundness_hegota::*;

const SENDER: Address = Address::repeat_byte(0x5E);
const PROBE: Address = Address::repeat_byte(0xEC);

/// The 128-byte `ecrecover` input of a signature by `secret` of `digest`, with
/// the legacy `v` of 27 or 28, and the signer's address.
fn signed(secret: &secp256k1::SecretKey, signer: Address, digest: [u8; 32]) -> (Vec<u8>, Address) {
    let (recovery_id, compact) = secp256k1::SECP256K1
        .sign_ecdsa_recoverable(&secp256k1::Message::from_digest(digest), secret)
        .serialize_compact();
    let v = 27 + u64::try_from(i32::from(recovery_id)).expect("0 or 1");
    let mut input = digest.to_vec();
    input.extend_from_slice(H256::from_low_u64_be(v).as_bytes());
    input.extend_from_slice(&compact);
    (input, signer)
}

/// `PROBE`'s code: optionally `BALANCE(warm)` to warm an address, then
/// `STATICCALL(gas, ecrecover, input)`, storing the success flag in slot 0 and
/// the output word in slot 1.
fn probe(input: &[u8], gas: u64, warm: Option<Address>) -> Bytes {
    let mut code = Vec::new();
    if let Some(address) = warm {
        code.push(0x73);
        code.extend_from_slice(address.as_bytes());
        code.extend_from_slice(&[0x31, 0x50]);
    }
    code.extend_from_slice(&mstore_bytes(input));
    code.extend_from_slice(&[0x60, 0x20, 0x61, 0x01, 0x00, 0x60, 0x80, 0x5F, 0x60, 0x01]);
    code.push(0x62);
    code.extend_from_slice(&gas.to_be_bytes()[5..]);
    code.extend_from_slice(&[
        0xFA, 0x5F, 0x55, // STATICCALL; SSTORE(0, success)
        0x61, 0x01, 0x00, 0x51, 0x60, 0x01, 0x55, // SSTORE(1, MLOAD(256))
        0x00,
    ]);
    Bytes::from(code)
}

/// Runs `PROBE` and returns its two slots and whether `signer` is in the block
/// access list.
fn run_probe(code: Bytes, signer: Address) -> (U256, U256, bool) {
    let tx = frame_tx(
        SENDER,
        vec![verify(None, 3), default_frame(Some(PROBE), Bytes::new())],
    );
    let mut db = state(&[
        (SENDER, Seed::with_code(approve_code(3))),
        (PROBE, Seed::with_code(code)),
    ]);
    let report = run(&mut db, &tx).expect("valid transaction");
    assert_eq!(receipt(&report, 1).0, 1, "the probe frame succeeds");
    let listed = bal_lists(&bal(&mut db), signer);
    (
        slot(&db, PROBE, H256::zero()),
        slot(&db, PROBE, H256::from_low_u64_be(1)),
        listed,
    )
}

fn word(address: Address) -> U256 {
    U256::from_big_endian(H256::from(address).as_bytes())
}

#[test]
fn recovery_failure_warm_cold_and_auth_costs() {
    let (secret, signer) = secp_key(0x81);
    let (input, signer) = signed(&secret, signer, [0x11; 32]);
    // A failed recovery (v = 29) costs the 2,800 base and nothing more.
    let mut bad = input.clone();
    bad[63] = 29;
    let (ok, _, _) = run_probe(probe(&bad, 2_800, None), signer);
    assert_eq!(
        ok,
        U256::one(),
        "REC-001 a failed recovery cost more than 2,800"
    );
    let (ok, _, _) = run_probe(probe(&bad, 2_799, None), signer);
    assert_eq!(
        ok,
        U256::zero(),
        "REC-001 a failed recovery cost less than 2,800"
    );
    // A successful recovery of a cold signer: 2,800 + 3,000 + 100.
    let (ok, output, _) = run_probe(probe(&input, 5_900, None), signer);
    assert_eq!(
        (ok, output),
        (U256::one(), word(signer)),
        "REC-001 cold recovery"
    );
    let (ok, _, _) = run_probe(probe(&input, 5_899, None), signer);
    assert_eq!(
        ok,
        U256::zero(),
        "REC-001 cold recovery cost less than 5,900"
    );
    // Warm: 2,800 + 100 + 100, the 3,000 the precompile always charged.
    let (ok, output, _) = run_probe(probe(&input, 3_000, Some(signer)), signer);
    assert_eq!(
        (ok, output),
        (U256::one(), word(signer)),
        "REC-001 warm recovery"
    );
    let (ok, _, _) = run_probe(probe(&input, 2_999, Some(signer)), signer);
    assert_eq!(
        ok,
        U256::zero(),
        "REC-001 warm recovery cost less than 3,000"
    );
    // EIP-7702's authority recovery keeps its 3,000-gas component.
    assert_eq!(
        ethrex_levm::gas_cost::PER_AUTH_BASE_COST_AMSTERDAM,
        7_816,
        "REC-001 the authority recovery cost moved"
    );
}

#[test]
fn unpaid_recovery_check_leaves_no_bal_read() {
    let (secret, signer) = secp_key(0x82);
    let (input, signer) = signed(&secret, signer, [0x22; 32]);
    // One gas short of the cold code check: an out-of-gas call that never
    // touched the signer.
    let (ok, _, listed) = run_probe(probe(&input, 5_899, None), signer);
    assert_eq!(
        ok,
        U256::zero(),
        "REC-002 an underfunded recovery succeeded"
    );
    assert!(!listed, "REC-002 an unpaid code check recorded the signer");
    // Paid: the signer is read and recorded.
    let (ok, _, listed) = run_probe(probe(&input, 5_900, None), signer);
    assert_eq!(ok, U256::one(), "REC-002 a funded recovery failed");
    assert!(
        listed,
        "REC-002 a paid code check did not record the signer"
    );
}
