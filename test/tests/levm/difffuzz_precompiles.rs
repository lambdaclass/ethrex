//! Differential fuzzing of ECRECOVER (0x01), SHA2-256 (0x02), RIPEMD-160 (0x03), IDENTITY (0x04),
//! MODEXP (0x05), BLAKE2F (0x09) and P256VERIFY (0x100).
//!
//! Every input goes through LEVM's precompile dispatch, `execute_precompile`, with a gas limit,
//! the way a CALL reaches it: once without a precompile cache, then twice through one cache (a
//! miss and, for cacheable inputs, a hit), and the result goes through the VM's own handler,
//! `VM::handle_precompile_result`, as the calling frame would see it. That outcome must match an
//! independent model written from the EIPs, whose gas is the EIP formula rather than LEVM's
//! constants: on success the output and the gas used; on failure an exceptional halt that
//! consumes all the gas the call was given. An error that propagates out of the call instead (an
//! internal error) is always a mismatch.
//!
//! - ECRECOVER: `NativeCrypto` (libsecp256k1) against public key recovery written on `k256`
//!   field and group arithmetic, `Q = r^-1 (s R - e G)`, hashed with `tiny-keccak`. Signatures
//!   are real, then corrupted: `v` outside {27, 28} or with high bytes set, `r` and `s` at 0, 1,
//!   n - 1, n, n + 1, p and 2^256 - 1, high-s malleated signatures (valid for the precompile),
//!   `r` that is not the x of a curve point, signatures built so the recovered key is the point
//!   at infinity, flipped message bits, and short, long and empty inputs that exercise the zero
//!   padding to 128 bytes.
//! - SHA2-256 and RIPEMD-160: `NativeCrypto` (RustCrypto `sha2`, `ripemd`) against
//!   `bitcoin_hashes`, at every length around the 32-byte gas word and the 64-byte block, and
//!   across the 512-byte threshold under which LEVM skips the precompile cache.
//! - IDENTITY: the input itself, with the word-based gas.
//! - MODEXP: the whole precompile, which `crypto::difffuzz_crypto` checks only at the `Crypto`
//!   API: EIP-198 parsing with zero-filled missing bytes, against `num-bigint`. Every input runs
//!   at Paris and Prague (EIP-2565 pricing, no length bound), Osaka (EIP-7823 1024-byte bounds,
//!   EIP-7883 pricing) and the latest fork, so each one crosses the Osaka transition. Declared
//!   lengths of 0 to 1024, just past the bound and absurd, exponents longer than 32 bytes with a
//!   zero head, and truncated or extended inputs. EIP-198's own pricing (Byzantium to Berlin) is
//!   modelled too, in an ignored test: ethrex executes post-merge forks only.
//! - BLAKE2F: LEVM's `blake2b_f` against an RFC 7693 compression function written here (checked
//!   against the RFC's BLAKE2b-512("abc") digest first), with round counts of 0, 1, 12, 2^32 - 1
//!   and in between, final flags 0, 1, 2, 0x80 and 0xff, counters near 2^64, and inputs one byte
//!   short or long. Round counts too large to compute are given less gas than they cost, which
//!   must fail before any work is done.
//! - P256VERIFY: `NativeCrypto` (aws-lc-rs) and a provider with the `Crypto` trait defaults (the
//!   RustCrypto `p256` ECDSA verifier) against the EIP-7951 verification written on `p256` group
//!   arithmetic, with the curve equation checked on `num-bigint`. Signatures are real, then
//!   corrupted: `r` or `s` at 0, n, n + 1 and 2^256 - 1, high-s malleated signatures (valid
//!   under EIP-7951), public keys at (0, 0), off the curve, with a coordinate at or above p,
//!   negated or wrong, keys built so that `R'` is the point at infinity, signatures built so
//!   that `R'.x` is at or above n (valid only with `r = R'.x - n`; one x in 2^32, never hit at
//!   random), messages at or above n, and inputs of every length but 160. The independent
//!   comparison is `NativeCrypto` (aws-lc-rs) against the model. The trait-default provider runs
//!   the same RustCrypto `p256` field and group arithmetic as the model, so for it the check
//!   covers the EIP-7951 logic around that arithmetic (range checks, curve and infinity checks,
//!   the `mod n` comparison) but not the arithmetic itself.
//!
//! Gas limits are drawn around each case's cost: generous, exact, one short and zero.
//!
//! `difffuzz_precompiles_quick` runs a fixed seed for every precompile as part of the regular
//! suite. In the dev profile (`debug_assertions` on), where the CI runs it, it checks an eighth
//! of the cases; the release quick run and the ignored `difffuzz_precompiles_long` cover the
//! rest. The long test generates cases until a deadline, configured through `DIFFFUZZ_SECS`
//! (default 60), `DIFFFUZZ_SEED` (default 1) and `DIFFFUZZ_THREADS` (default 1):
//!
//! ```text
//! DIFFFUZZ_SECS=3600 DIFFFUZZ_THREADS=16 \
//!     cargo test --release -p ethrex-test --test ethrex_tests difffuzz_ -- --ignored \
//!         --skip modexp_eip198_byzantium_model
//! ```

use bitcoin_hashes::{Hash, ripemd160, sha256};
use ethrex_common::{Address, types::Fork};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_levm::{
    errors::{TxResult, VMError},
    precompiles::{
        BLAKE2F, ECRECOVER, IDENTITY, MODEXP, P256VERIFY, PRECOMPILE_CACHE_MAX_INPUT_BYTES,
        PrecompileCache, RIPEMD_160, SHA2_256, execute_precompile,
    },
    vm::VM,
};
use num_bigint::BigUint;
use tiny_keccak::{Hasher, Keccak};

use crate::crypto::difffuzz_bls_crypto::{env_or, guarded, hex};

/// SplitMix64: deterministic, so a seed reproduces a failing case.
pub(crate) struct Rng(pub(crate) u64);
impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    pub(crate) fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
    pub(crate) fn word(&mut self) -> [u8; 32] {
        let mut w = [0u8; 32];
        w.copy_from_slice(&self.bytes(32));
        w
    }
    pub(crate) fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

/// What a CALL to the precompile observes, as LEVM's call path reports it
/// (`VM::handle_precompile_result`): the output and the gas used on success; on an exceptional
/// halt, an empty output and all the gas the call was given (the EIPs' "consumes all gas"); or
/// an error that propagates out of the call instead of failing it, which no input should cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Success { output: Vec<u8>, gas_used: u64 },
    Halt { gas_used: u64 },
    Propagated(String),
}

/// Runs `input` through LEVM's precompile dispatch with `gas_limit`, and turns the result into
/// what the calling frame sees with the VM's own handler.
pub(crate) fn levm_at(
    fork: Fork,
    address: Address,
    input: &[u8],
    gas_limit: u64,
    crypto: &dyn Crypto,
    cache: Option<&PrecompileCache>,
) -> Outcome {
    let mut gas = gas_limit;
    let result = execute_precompile(address, input, &mut gas, fork, cache, crypto, None);
    match VM::handle_precompile_result(result, gas_limit, gas) {
        Ok(ctx) => match ctx.result {
            TxResult::Success => Outcome::Success {
                output: ctx.output.to_vec(),
                gas_used: ctx.gas_used,
            },
            TxResult::Revert(VMError::ExceptionalHalt(_)) if ctx.output.is_empty() => {
                Outcome::Halt {
                    gas_used: ctx.gas_used,
                }
            }
            TxResult::Revert(e) => Outcome::Propagated(format!("unexpected revert: {e:?}")),
        },
        Err(e) => Outcome::Propagated(format!("{e:?}")),
    }
}

/// The model's outcome: `cost` is the EIP gas formula, `output` is `None` when the call fails
/// regardless of gas. A failure consumes the whole `gas_limit`.
pub(crate) fn expected(cost: u64, output: Option<Vec<u8>>, gas_limit: u64) -> Outcome {
    match output {
        Some(output) if gas_limit >= cost => Outcome::Success {
            output,
            gas_used: cost,
        },
        _ => halt(gas_limit),
    }
}

/// A failed call: it consumes all the gas it was given.
pub(crate) fn halt(gas_limit: u64) -> Outcome {
    Outcome::Halt {
        gas_used: gas_limit,
    }
}

/// The last `Fork` variant, read from serde's list of expected variants so that a fork added
/// after this was written is picked up without an edit.
pub(crate) fn latest_fork() -> Fork {
    *all_forks().last().expect("Fork has variants")
}

/// Every `Fork` variant, in declaration order (from serde's "expected one of" list).
pub(crate) fn all_forks() -> Vec<Fork> {
    let err = serde_json::from_str::<Fork>("\"\"").expect_err("the empty name is no fork");
    let msg = err.to_string();
    let (_, list) = msg
        .split_once("expected one of")
        .unwrap_or_else(|| panic!("no variant list in {msg:?}"));
    let forks: Vec<Fork> = list
        .split('`')
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(|name| serde_json::from_str(&format!("\"{name}\"")).expect("a listed variant"))
        .collect();
    assert!(
        forks.windows(2).all(|w| w[0] < w[1]),
        "forks out of order: {forks:?}"
    );
    forks
}

/// The forks ethrex executes: Paris (the Merge) and later. LEVM documents pre-merge forks as
/// unsupported.
pub(crate) fn supported_forks() -> Vec<Fork> {
    all_forks()
        .into_iter()
        .filter(|f| *f >= Fork::Paris)
        .collect()
}

/// A gas limit around `cost`: mostly generous, sometimes exact, one short or zero.
pub(crate) fn gas_limit(r: &mut Rng, cost: u64) -> u64 {
    match r.below(10) {
        0 => cost,
        1 => cost.saturating_sub(1),
        2 => 0,
        3 => cost + 1,
        _ => cost + r.below(1 << 20),
    }
}

fn fmt_outcome(o: &Result<Outcome, String>) -> String {
    match o {
        Ok(Outcome::Success { output, gas_used }) => {
            format!("ok(out={} gas={gas_used})", hex(output))
        }
        Ok(Outcome::Halt { gas_used }) => format!("halt(gas={gas_used})"),
        Ok(Outcome::Propagated(e)) => format!("PROPAGATED({e})"),
        Err(panic) => format!("PANIC({panic})"),
    }
}

/// Compares one case at Osaka; see [`check_case_at`].
pub(crate) fn check_case(
    name: &str,
    address: Address,
    input: &[u8],
    gas_limit: u64,
    expected: &Outcome,
    providers: &[(&str, &dyn Crypto)],
    bad: &mut usize,
) {
    check_case_at(
        Fork::Osaka,
        name,
        address,
        input,
        gas_limit,
        expected,
        providers,
        bad,
    );
}

/// How many mismatch lines a check prints: 20, or all of them when `DIFFFUZZ_REPORT_ALL` is set.
/// The planted-bug runner sets it, so a mismatch the planted bug does not explain cannot hide
/// behind the first 20.
pub(crate) fn report_limit() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        if std::env::var_os("DIFFFUZZ_REPORT_ALL").is_some() {
            usize::MAX
        } else {
            20
        }
    })
}

/// Whether LEVM's dispatch caches a successful call to `address` with an `len`-byte input: the
/// rule of `precompile_cache_eligible_input` in `crates/vm/levm/src/precompiles.rs`, for a
/// native provider (the dispatch never caches for any other).
fn cache_eligible(address: Address, len: usize, crypto: &dyn Crypto) -> bool {
    crypto.is_native_crypto()
        && address != IDENTITY.address
        && !((address == SHA2_256.address || address == RIPEMD_160.address) && len < 512)
        && len <= PRECOMPILE_CACHE_MAX_INPUT_BYTES
}

/// Compares one case at `fork` through every provider, without a cache and through a fresh cache
/// twice (a miss, then a hit for a cacheable success), counting mismatches in `bad`.
///
/// The cache paths are checked to have run, not only to agree: after a miss that computed the
/// right outcome, the cache must hold the call exactly when it is a cacheable success
/// ([`cache_eligible`]), so a dispatch that
/// stops inserting, or caches a failure, is reported. For a cacheable success, a second cache is
/// seeded with the same call and a marker output that no precompile computes; the dispatch must
/// return the marker, so a dispatch that stops reading the cache (and recomputes the right
/// result) is reported too. The marker cache is then replayed with one gas less than the call's
/// cost, which must halt consuming the whole limit: a cache hit has to charge, and refuse,
/// exactly like a computed call. Each mismatch prints a line
/// `NAME (provider, path) MISMATCH ... levm=... expected=...` (see [`report_limit`]); the
/// planted-bug runner matches these lines.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_case_at(
    fork: Fork,
    name: &str,
    address: Address,
    input: &[u8],
    gas_limit: u64,
    expected: &Outcome,
    providers: &[(&str, &dyn Crypto)],
    bad: &mut usize,
) {
    /// Not the output of any precompile on any input this harness generates.
    const MARKER: &[u8] = b"difffuzz: served from the precompile cache";
    for (provider, crypto) in providers {
        let cache = PrecompileCache::new();
        let run = |cache| guarded(|| levm_at(fork, address, input, gas_limit, *crypto, cache));
        let mut runs = vec![
            ("uncached", gas_limit, run(None), expected.clone()),
            ("cache miss", gas_limit, run(Some(&cache)), expected.clone()),
        ];
        let cacheable = match expected {
            Outcome::Success { gas_used, .. } if cache_eligible(address, input.len(), *crypto) => {
                Some(*gas_used)
            }
            _ => None,
        };
        // Judged only when the miss computed the right outcome: a wrong one is reported below,
        // and a planted bug's report must not gain a line its `Expect:` does not name.
        let miss_ok = runs[1].2.as_ref() == Ok(expected);
        let stored = cache.get(&address, fork, input);
        if miss_ok && stored.is_some() != cacheable.is_some() {
            *bad += 1;
            if *bad <= report_limit() {
                eprintln!(
                    "{name} ({provider}, cache miss) MISMATCH fork={fork:?} input={} \
                     gas_limit={gas_limit} cached={} expected cached={}",
                    hex(input),
                    stored.is_some(),
                    cacheable.is_some()
                );
            }
        }
        runs.push(("cache hit", gas_limit, run(Some(&cache)), expected.clone()));
        if let Some(gas_used) = cacheable {
            let seeded = PrecompileCache::new();
            seeded.insert(address, fork, input, MARKER, gas_used);
            let got = guarded(|| levm_at(fork, address, input, gas_limit, *crypto, Some(&seeded)));
            let marker = Outcome::Success {
                output: MARKER.to_vec(),
                gas_used,
            };
            runs.push(("seeded cache hit", gas_limit, got, marker));
            if gas_used > 0 {
                let short = gas_used - 1;
                let got = guarded(|| levm_at(fork, address, input, short, *crypto, Some(&seeded)));
                runs.push((
                    "underfunded cache hit",
                    short,
                    got,
                    Outcome::Halt { gas_used: short },
                ));
            }
        }
        for (path, limit, got, want) in runs {
            if got.as_ref() != Ok(&want) {
                *bad += 1;
                if *bad <= report_limit() {
                    eprintln!(
                        "{name} ({provider}, {path}) MISMATCH fork={fork:?} input={} \
                         gas_limit={limit} levm={} expected={}",
                        hex(input),
                        fmt_outcome(&got),
                        fmt_outcome(&Ok(want))
                    );
                }
            }
        }
    }
}

/// Keeps every `Crypto` default.
#[derive(Debug)]
struct DefaultCrypto;
impl Crypto for DefaultCrypto {}

fn words(len: usize) -> u64 {
    len.div_ceil(32) as u64
}

fn be(v: &BigUint) -> [u8; 32] {
    let b = v.to_bytes_be();
    let mut out = [0u8; 32];
    out[32 - b.len()..].copy_from_slice(&b);
    out
}

fn big(hex: &str) -> BigUint {
    BigUint::parse_bytes(hex.as_bytes(), 16).expect("valid hex")
}

/// A 32-byte word at an edge of the range `[0, 2^256)` relative to `n` and `p`.
fn edge_word(r: &mut Rng, n: &BigUint, p: &BigUint) -> [u8; 32] {
    let max = (BigUint::from(1u8) << 256) - 1u8;
    let v = match r.below(10) {
        0 => BigUint::ZERO,
        1 => BigUint::from(1u8),
        2 => n - 1u8,
        3 => n.clone(),
        4 => n + 1u8,
        5 => p.clone(),
        6 => p - 1u8,
        7 => max,
        8 => n >> 1,
        _ => (n >> 1) + 1u8,
    };
    be(&v)
}

// ------------------------------------------------------------------ ECRECOVER

const SECP256K1_N: &str = "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141";
const SECP256K1_P: &str = "fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f";

/// EIP-2 / Yellow Paper ECRECOVER: input zero-padded to 128 bytes; `v` must be the word 27 or
/// 28 and `r`, `s` in `[1, n)` (high `s` is accepted); the output is the address left-padded to
/// 32 bytes, or empty on any failure. Costs 3000.
fn ecrecover_model(input: &[u8]) -> Vec<u8> {
    use k256::{
        AffinePoint, ProjectivePoint, Scalar, U256,
        elliptic_curve::{
            PrimeField, group::Group, ops::Reduce, point::DecompressPoint, sec1::ToEncodedPoint,
            subtle::Choice,
        },
    };
    let mut buf = [0u8; 128];
    let n = input.len().min(128);
    buf[..n].copy_from_slice(&input[..n]);
    let (h, v, r, s) = (&buf[..32], &buf[32..64], &buf[64..96], &buf[96..128]);
    if v[..31].iter().any(|&b| b != 0) || !(v[31] == 27 || v[31] == 28) {
        return Vec::new();
    }
    let scalar = |b: &[u8]| -> Option<Scalar> {
        let s = Option::<Scalar>::from(Scalar::from_repr(*k256::FieldBytes::from_slice(b)))?;
        (!bool::from(s.is_zero())).then_some(s)
    };
    let (Some(r_s), Some(s_s)) = (scalar(r), scalar(s)) else {
        return Vec::new();
    };
    let Some(big_r) = Option::<AffinePoint>::from(AffinePoint::decompress(
        k256::FieldBytes::from_slice(r),
        Choice::from(v[31] - 27),
    )) else {
        return Vec::new();
    };
    let e = <Scalar as Reduce<U256>>::reduce_bytes(k256::FieldBytes::from_slice(h));
    let r_inv = Option::<Scalar>::from(r_s.invert()).expect("r is non-zero");
    let q = (ProjectivePoint::from(big_r) * s_s - ProjectivePoint::GENERATOR * e) * r_inv;
    if bool::from(q.is_identity()) {
        return Vec::new();
    }
    let encoded = q.to_affine().to_encoded_point(false);
    let mut hash = [0u8; 32];
    let mut k = Keccak::v256();
    k.update(&encoded.as_bytes()[1..]);
    k.finalize(&mut hash);
    let mut out = vec![0u8; 32];
    out[12..].copy_from_slice(&hash[12..]);
    out
}

fn ecrecover_gen(r: &mut Rng) -> Vec<u8> {
    use k256::ecdsa::SigningKey;
    let n = big(SECP256K1_N);
    let p = big(SECP256K1_P);
    let mut msg = r.word();
    match r.below(10) {
        0 => msg = [0; 32],
        1 => msg = [0xff; 32],
        2 => msg = be(&(&n + r.below(4))),
        _ => {}
    }
    let key = loop {
        if let Ok(k) = SigningKey::from_slice(&r.word()) {
            break k;
        }
    };
    let (sig, recid) = key.sign_prehash_recoverable(&msg).expect("signing works");
    let mut input = vec![0u8; 128];
    input[..32].copy_from_slice(&msg);
    input[63] = 27 + u8::from(recid.is_y_odd());
    input[64..128].copy_from_slice(&sig.to_bytes());
    for _ in 0..=r.below(2) {
        match r.below(13) {
            0..=2 => {} // valid
            3 => {
                // High-s malleation with the other parity: still recovers the same key.
                let s = BigUint::from_bytes_be(&input[96..128]);
                if s != BigUint::ZERO && s < n {
                    input[96..128].copy_from_slice(&be(&(&n - s)));
                    input[63] ^= 27 ^ 28;
                }
            }
            4 => {
                let v: [u8; 32] = match r.below(8) {
                    0 => be(&BigUint::from(r.pick(&[0u8, 1, 26, 29, 255]))),
                    1 => be(&((BigUint::from(1u8) << 8) + 27u8)),
                    2 => be(&((BigUint::from(1u8) << 255) + 28u8)),
                    3 => r.word(),
                    _ => be(&BigUint::from(input[63] ^ (27 ^ 28))), // flipped parity
                };
                input[32..64].copy_from_slice(&v);
            }
            5 => input[64..96].copy_from_slice(&edge_word(r, &n, &p)),
            6 => input[96..128].copy_from_slice(&edge_word(r, &n, &p)),
            7 => input[64..96].copy_from_slice(&r.word()), // r usually not a curve x
            8 => {
                let bit = r.below(256) as usize;
                input[bit / 8] ^= 1 << (bit % 8);
            }
            9 => input = r.bytes(128),
            10 => input = ecrecover_infinity(r),
            _ => {
                // Low bytes of v, r and s, which zero padding of a short input can supply.
                let i = r.pick(&[63usize, 95, 127]);
                input[i] = 0;
            }
        }
    }
    match r.below(10) {
        // Truncated: the missing tail reads as zeros.
        0 => input.truncate(r.below(129) as usize),
        1 => input.truncate(r.pick(&[0usize, 1, 32, 63, 64, 96, 127])),
        // Extended: the extra bytes are ignored.
        2 => {
            let extra = r.pick(&[1usize, 31, 32, 33, 64]);
            input.extend(r.bytes(extra));
        }
        _ => {}
    }
    input
}

/// A signature whose recovered key is the point at infinity: with `R = kG`, `r = R.x` and
/// `e = s k`, `s R - e G` vanishes.
fn ecrecover_infinity(r: &mut Rng) -> Vec<u8> {
    use k256::{
        ProjectivePoint, Scalar,
        elliptic_curve::{Field, PrimeField, sec1::ToEncodedPoint},
    };
    let n = big(SECP256K1_N);
    loop {
        let k = Scalar::random(&mut RngCore(r));
        let s = Scalar::random(&mut RngCore(r));
        let big_r = (ProjectivePoint::GENERATOR * k)
            .to_affine()
            .to_encoded_point(false);
        let x = big_r.x().unwrap();
        if BigUint::from_bytes_be(x) >= n || bool::from(s.is_zero()) {
            continue;
        }
        let mut input = (s * k).to_repr().to_vec();
        input.extend(be(&BigUint::from(27 + (big_r.y().unwrap()[31] & 1))));
        input.extend_from_slice(x);
        input.extend_from_slice(&s.to_repr());
        assert!(
            ecrecover_model(&input).is_empty(),
            "built to recover infinity"
        );
        return input;
    }
}

/// `rand_core` access to the deterministic generator, for the curve crates' `random`.
pub(crate) struct RngCore<'a>(pub(crate) &'a mut Rng);
impl rand::RngCore for RngCore<'_> {
    fn next_u32(&mut self) -> u32 {
        self.0.next() as u32
    }
    fn next_u64(&mut self) -> u64 {
        self.0.next()
    }
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        dest.iter_mut().for_each(|b| *b = self.0.next() as u8);
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

fn ecrecover_check(r: &mut Rng, n: usize) -> (usize, usize) {
    let providers: [(&str, &dyn Crypto); 1] = [("NativeCrypto", &NativeCrypto)];
    let (mut recovered, mut bad) = (0, 0);
    for _ in 0..n {
        let input = ecrecover_gen(r);
        let out = ecrecover_model(&input);
        if !out.is_empty() {
            recovered += 1;
        }
        let gas = gas_limit(r, 3000);
        let exp = expected(3000, Some(out), gas);
        check_case(
            "ECRECOVER",
            ECRECOVER.address,
            &input,
            gas,
            &exp,
            &providers,
            &mut bad,
        );
    }
    (recovered, bad)
}

// ------------------------------------------------------------------ SHA2-256, RIPEMD-160, IDENTITY

/// A length around the gas word, the 64-byte block and the 512-byte cache threshold.
fn hash_len(r: &mut Rng, max: usize) -> usize {
    match r.below(6) {
        0 => r.pick(&[
            0usize, 1, 31, 32, 33, 55, 56, 63, 64, 65, 119, 120, 127, 128, 129,
        ]),
        1 => 511 + r.below(3) as usize,
        2 => 32 * r.below(40) as usize + r.below(3) as usize,
        3 => r.below(max as u64 + 1) as usize,
        _ => r.below(700) as usize,
    }
}

fn hash_input(r: &mut Rng, max: usize) -> Vec<u8> {
    let len = hash_len(r, max);
    let mut data = r.bytes(len);
    if r.below(8) == 0 {
        data.fill(r.pick(&[0u8, 0xff, 0x80]));
    }
    data
}

fn hashes_check(r: &mut Rng, n: usize, max: usize) -> usize {
    let providers: [(&str, &dyn Crypto); 1] = [("NativeCrypto", &NativeCrypto)];
    let mut bad = 0;
    for _ in 0..n {
        let input = hash_input(r, max);
        let w = words(input.len());

        let cost = 60 + 12 * w;
        let gas = gas_limit(r, cost);
        let out = sha256::Hash::hash(&input).to_byte_array().to_vec();
        let exp = expected(cost, Some(out), gas);
        check_case(
            "SHA2-256",
            SHA2_256.address,
            &input,
            gas,
            &exp,
            &providers,
            &mut bad,
        );

        let cost = 600 + 120 * w;
        let gas = gas_limit(r, cost);
        let mut out = vec![0u8; 12];
        out.extend(ripemd160::Hash::hash(&input).to_byte_array());
        let exp = expected(cost, Some(out), gas);
        check_case(
            "RIPEMD-160",
            RIPEMD_160.address,
            &input,
            gas,
            &exp,
            &providers,
            &mut bad,
        );

        let cost = 15 + 3 * w;
        let gas = gas_limit(r, cost);
        let exp = expected(cost, Some(input.clone()), gas);
        check_case(
            "IDENTITY",
            IDENTITY.address,
            &input,
            gas,
            &exp,
            &providers,
            &mut bad,
        );
    }
    bad
}

// ------------------------------------------------------------------ MODEXP

/// The index of the highest set bit, 0 for zero: EIP-198's `log2` of the exponent's head.
fn msb(bytes: &[u8]) -> u64 {
    BigUint::from_bytes_be(bytes).bits().saturating_sub(1)
}

/// The three declared lengths, the input read with zeros past its end, and its operands.
struct ModexpInput<'a> {
    input: &'a [u8],
    lens: [BigUint; 3],
}

impl<'a> ModexpInput<'a> {
    fn new(input: &'a [u8]) -> Self {
        let lens = [0, 1, 2].map(|i| BigUint::from_bytes_be(&Self::read(input, 32 * i, 32)));
        Self { input, lens }
    }

    fn read(input: &[u8], start: usize, len: usize) -> Vec<u8> {
        (start..start + len)
            .map(|i| input.get(i).copied().unwrap_or(0))
            .collect()
    }

    /// The first 32 bytes of the exponent (fewer if it is shorter), zero-filled.
    fn exp_head(&self) -> Vec<u8> {
        let head_len = self.lens[1].clone().min(BigUint::from(32u8));
        let head_len = usize::try_from(&head_len).unwrap();
        match usize::try_from(&self.lens[0]) {
            Ok(b_len) => Self::read(self.input, 96usize.saturating_add(b_len), head_len),
            // The exponent starts past any input: it reads as zeros.
            Err(_) => vec![0; head_len],
        }
    }
}

/// The MODEXP gas at `fork`, as an unbounded integer; `None` when the call fails whatever the gas
/// (from Osaka, a declared length over EIP-7823's 1024 bytes).
///
/// - EIP-198 (Byzantium): `mult_complexity(max(b, m)) * max(adjusted_exp_len, 1) / 20`, with the
///   piecewise `x^2`, `x^2/4 + 96x - 3072`, `x^2/16 + 480x - 199680`.
/// - EIP-2565 (Berlin): `max(200, ceil(max(b, m) / 8)^2 * max(iterations, 1) / 3)`.
/// - EIP-7883 (Osaka): `max(500, c * max(iterations, 1))` with `c = 16` up to 32 bytes and
///   `2 * ceil(max(b, m) / 8)^2` above, and a factor of 16 instead of 8 per exponent byte past 32.
///
/// `adjusted_exp_len` / `iterations` is `msb(exp)` for an exponent of at most 32 bytes and
/// `factor * (e - 32) + msb(head)` past that, with `msb(0) = 0` as EIP-198 defines it (EIP-7883's
/// pseudo-code would subtract one more for a zero head).
fn modexp_cost(m: &ModexpInput, fork: Fork) -> Option<BigUint> {
    let [b_len, e_len, m_len] = &m.lens;
    let limit = BigUint::from(1024u32);
    if fork >= Fork::Osaka && (*b_len > limit || *e_len > limit || *m_len > limit) {
        return None;
    }
    let big = |v: u64| BigUint::from(v);
    let max_len = b_len.max(m_len).clone();
    let factor = if fork >= Fork::Osaka { 16u8 } else { 8 };
    let head = msb(&m.exp_head());
    let iterations = if *e_len <= big(32) {
        big(head)
    } else {
        (e_len - 32u8) * factor + head
    }
    .max(big(1));
    let words = (&max_len + 7u8) / 8u8;
    Some(if fork >= Fork::Osaka {
        let complexity = if max_len > big(32) {
            &words * &words * 2u8
        } else {
            big(16)
        };
        (complexity * iterations).max(big(500))
    } else if fork >= Fork::Berlin {
        (&words * &words * iterations / 3u8).max(big(200))
    } else {
        let x = &max_len;
        let complexity = if *x <= big(64) {
            x * x
        } else if *x <= big(1024) {
            x * x / 4u8 + x * 96u8 - 3072u32
        } else {
            x * x / 16u8 + x * 480u32 - 199_680u32
        };
        complexity * iterations / 20u8
    })
}

/// EIP-198's output: `base^exp mod m` left-padded to the modulus length, zeros for a zero
/// modulus. Only called with lengths a test can afford, except that before Osaka an empty modulus
/// (and base) prices at the 200 floor whatever the exponent length, which may not even fit a
/// `usize`: the output is empty then, and nothing is read.
fn modexp_output(m: &ModexpInput) -> Vec<u8> {
    if m.lens[2] == BigUint::ZERO {
        return Vec::new();
    }
    let [b_len, e_len, m_len] = m.lens.clone().map(|l| usize::try_from(&l).unwrap());
    let base = ModexpInput::read(m.input, 96, b_len);
    let exp = ModexpInput::read(m.input, 96 + b_len, e_len);
    let modulus = ModexpInput::read(m.input, 96 + b_len + e_len, m_len);
    let md = BigUint::from_bytes_be(&modulus);
    let mut out = vec![0u8; m_len];
    if md != BigUint::ZERO {
        let v = BigUint::from_bytes_be(&base)
            .modpow(&BigUint::from_bytes_be(&exp), &md)
            .to_bytes_be();
        if v != [0] {
            out[m_len - v.len()..].copy_from_slice(&v);
        }
    }
    out
}

/// A big-endian operand of `len` bytes: zero, all ones, a power of two, small, or random.
fn modexp_operand(r: &mut Rng, len: usize) -> Vec<u8> {
    let mut v = r.bytes(len);
    if len == 0 {
        return v;
    }
    match r.below(8) {
        0 => v.fill(0),
        1 => v.fill(0xff),
        2 => {
            v.fill(0);
            let bit = r.below(8 * len as u64) as usize;
            v[len - 1 - bit / 8] = 1 << (bit % 8);
        }
        3 => {
            v.fill(0);
            v[len - 1] = r.next() as u8;
        }
        _ => {}
    }
    v
}

fn modexp_gen(r: &mut Rng, max_len: usize, heavy: bool) -> Vec<u8> {
    let len = |r: &mut Rng| match r.below(10) {
        0 => 0,
        1 => r.pick(&[1usize, 31, 32, 33, 63, 64, 65]),
        2 => max_len.saturating_sub(r.below(2) as usize),
        // Past the EIP-7823 bound: a failure from Osaka on, a priced call before it.
        3 if r.below(4) == 0 => 1025 + r.below(80) as usize,
        _ => r.below(max_len.min(64) as u64 + 1) as usize,
    };
    let (b_len, e_len, m_len) = (len(r), len(r), len(r));
    let mut header = [b_len, e_len, m_len].map(|l| be(&BigUint::from(l)));
    if r.below(12) == 0 {
        // Declared lengths at and past the EIP-7823 bound, or absurd.
        let i = r.below(3) as usize;
        header[i] = match r.below(4) {
            0 => be(&BigUint::from(1024u32)),
            1 => be(&BigUint::from(1025u32)),
            2 => [0xff; 32],
            _ => be(&(BigUint::from(1u8) << (64 + r.below(190)))),
        };
    }
    let mut input = header.concat();
    input.extend(modexp_operand(r, b_len));
    let mut exp = modexp_operand(r, e_len);
    if !heavy && e_len > 64 && b_len.max(m_len) > 64 {
        // Long and wide: keep the work small, the exponent's value to its last 8 bytes; the
        // declared length still sets the gas.
        exp[..e_len - 8].fill(0);
    }
    input.extend(exp);
    input.extend(modexp_operand(r, m_len));
    match r.below(10) {
        // Truncated: the missing bytes read as zeros.
        0 => input.truncate(r.below(input.len() as u64 + 1) as usize),
        1 => input.truncate(r.below(97) as usize),
        2 => {
            let extra = r.below(40) as usize + 1;
            input.extend(r.bytes(extra));
        }
        _ => {}
    }
    input
}

/// Calls dearer than this are given less gas than they cost, so neither side computes them.
const MODEXP_MAX_COMPUTED_COST: u64 = 1 << 30;

/// The forks MODEXP's pricing is checked at: the first one ethrex supports (Paris, under the
/// EIP-2565 pricing), the last one before Osaka, Osaka, and the latest.
fn modexp_forks() -> [Fork; 4] {
    [Fork::Paris, Fork::Prague, Fork::Osaka, latest_fork()]
}

/// Checks `n` inputs, each at every fork of `forks`, so every input crosses the Osaka transition.
fn modexp_check(r: &mut Rng, n: usize, max_len: usize, heavy: bool, forks: &[Fork]) -> usize {
    let mut bad = 0;
    for _ in 0..n {
        let input = modexp_gen(r, max_len, heavy);
        modexp_check_input(r, &input, forks, &mut bad);
    }
    bad
}

/// Checks one MODEXP input at each of `forks`.
fn modexp_check_input(r: &mut Rng, input: &[u8], forks: &[Fork], bad: &mut usize) {
    let providers: [(&str, &dyn Crypto); 1] = [("NativeCrypto", &NativeCrypto)];
    let m = ModexpInput::new(input);
    for &fork in forks {
        let (gas, exp) = match modexp_cost(&m, fork) {
            None => (1 << 40, halt(1 << 40)),
            Some(cost) => match u64::try_from(&cost) {
                Ok(cost) if cost <= MODEXP_MAX_COMPUTED_COST => {
                    let gas = gas_limit(r, cost);
                    let out = (gas >= cost).then(|| modexp_output(&m));
                    (gas, expected(cost, out, gas))
                }
                // Too dear to compute: short of gas, the call must fail before any work.
                _ => {
                    let gas = r.below(MODEXP_MAX_COMPUTED_COST);
                    (gas, halt(gas))
                }
            },
        };
        check_case_at(
            fork,
            "MODEXP",
            MODEXP.address,
            input,
            gas,
            &exp,
            &providers,
            bad,
        );
    }
}

/// An empty base and modulus price at EIP-2565's 200 floor before Osaka whatever the exponent
/// length, up to `2^256 - 1`; from Osaka the length is over EIP-7823's bound. Deterministic, since
/// the generator draws such headers rarely.
fn modexp_empty_modulus_check(r: &mut Rng, forks: &[Fork]) -> usize {
    let mut bad = 0;
    let e_lens = [
        BigUint::from(1025u32),
        BigUint::from(1u8) << 40,
        BigUint::from(1u8) << 64,
        BigUint::from(1u8) << 255,
        BigUint::from_bytes_be(&[0xff; 32]),
    ];
    for e_len in &e_lens {
        for tail in [0usize, 1, 40] {
            let mut input = [BigUint::ZERO, e_len.clone(), BigUint::ZERO]
                .map(|l| be(&l))
                .concat();
            input.extend(r.bytes(tail));
            modexp_check_input(r, &input, forks, &mut bad);
        }
    }
    bad
}

/// EIP-198 pricing, from Byzantium to Berlin. ethrex is a post-merge client (see the LEVM crate
/// docs, "Supported Forks"), and LEVM prices MODEXP by EIP-2565 at every fork before Osaka, so
/// this fails by design; it documents the gap and checks the EIP-198 model for whoever adds
/// pre-merge execution. Its path still matches the `difffuzz_` filter, so the documented long
/// runs skip it by name (`--skip modexp_eip198_byzantium_model`).
#[test]
#[ignore = "pre-merge forks are unsupported: LEVM applies EIP-2565 pricing before Berlin too"]
fn modexp_eip198_byzantium_model() {
    let mut r = Rng(0x0198_0198);
    assert_eq!(modexp_check(&mut r, 200, 256, false, &[Fork::Byzantium]), 0);
}

// ------------------------------------------------------------------ BLAKE2F

const BLAKE2B_IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

/// RFC 7693 section 3.2, the compression function F, with the round count a parameter as in
/// EIP-152.
fn blake2b_compress(rounds: u32, h: &mut [u64; 8], m: &[u64; 16], t: [u64; 2], f: bool) {
    let mut v = [0u64; 16];
    v[..8].copy_from_slice(h);
    v[8..].copy_from_slice(&BLAKE2B_IV);
    v[12] ^= t[0];
    v[13] ^= t[1];
    if f {
        v[14] = !v[14];
    }
    let g = |v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64| {
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
        v[d] = (v[d] ^ v[a]).rotate_right(32);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(24);
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
        v[d] = (v[d] ^ v[a]).rotate_right(16);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(63);
    };
    for i in 0..rounds as usize {
        let s = &SIGMA[i % 10];
        g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// EIP-152: exactly 213 bytes, a big-endian u32 round count, little-endian `h`, `m` and `t`
/// words, and a final flag of 0 or 1; costs one gas per round.
fn blake2f_cost(input: &[u8]) -> u64 {
    if input.len() < 4 {
        return 0;
    }
    u64::from(u32::from_be_bytes(input[..4].try_into().unwrap()))
}

fn blake2f_model(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() != 213 || input[212] > 1 {
        return None;
    }
    let le = |i: usize| u64::from_le_bytes(input[i..i + 8].try_into().unwrap());
    let mut h: [u64; 8] = std::array::from_fn(|i| le(4 + 8 * i));
    let m: [u64; 16] = std::array::from_fn(|i| le(68 + 8 * i));
    let t = [le(196), le(204)];
    blake2b_compress(blake2f_cost(input) as u32, &mut h, &m, t, input[212] == 1);
    Some(h.iter().flat_map(|w| w.to_le_bytes()).collect())
}

/// The reference against RFC 7693 appendix A: BLAKE2b-512("abc") is one compression of the
/// padded block with the parameter block folded into `h[0]`.
fn blake2b_reference_self_check() {
    let mut h = BLAKE2B_IV;
    h[0] ^= 0x0101_0040;
    let mut m = [0u64; 16];
    m[0] = 0x0063_6261;
    blake2b_compress(12, &mut h, &m, [3, 0], true);
    let digest: Vec<u8> = h.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert_eq!(
        hex(&digest),
        "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d1\
         7d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
    );
}

fn blake2f_gen(r: &mut Rng, max_rounds: u32) -> Vec<u8> {
    let rounds: u32 = match r.below(8) {
        0 => r.pick(&[0, 1, 2, 9, 10, 11, 12, 13, 20]),
        1 => r.pick(&[u32::MAX, u32::MAX - 1, 1 << 31, 1 << 24]),
        2 => max_rounds.saturating_sub(r.below(3) as u32),
        _ => r.below(u64::from(max_rounds) + 1) as u32,
    };
    let mut input = rounds.to_be_bytes().to_vec();
    let body = match r.below(8) {
        0 => vec![0u8; 208],
        1 => vec![0xff; 208],
        _ => r.bytes(208),
    };
    input.extend(body);
    if r.below(4) == 0 {
        // Offset counters near 2^64.
        let t0 = u64::MAX - r.below(256);
        input[196..204].copy_from_slice(&t0.to_le_bytes());
    }
    input.push(match r.below(10) {
        0 => r.pick(&[2u8, 3, 0x80, 0xff]),
        1..=5 => 1,
        _ => 0,
    });
    match r.below(16) {
        0 => input.truncate(r.pick(&[0usize, 1, 3, 4, 212])),
        1 => input.push(r.next() as u8),
        2 => {
            let extra = r.below(64) as usize + 1;
            input.extend(r.bytes(extra));
        }
        3 => input.truncate(r.below(213) as usize),
        _ => {}
    }
    input
}

fn blake2f_check(r: &mut Rng, n: usize, max_rounds: u32) -> usize {
    let providers: [(&str, &dyn Crypto); 1] = [("NativeCrypto", &NativeCrypto)];
    let mut bad = 0;
    for _ in 0..n {
        let input = blake2f_gen(r, max_rounds);
        let cost = blake2f_cost(&input);
        let (gas, exp) = if cost > u64::from(max_rounds) && input.len() == 213 {
            // Too many rounds to compute: short of gas, the call must fail before any work.
            let gas = r.below(cost);
            (gas, halt(gas))
        } else {
            let gas = gas_limit(r, cost);
            (gas, expected(cost, blake2f_model(&input), gas))
        };
        check_case(
            "BLAKE2F",
            BLAKE2F.address,
            &input,
            gas,
            &exp,
            &providers,
            &mut bad,
        );
    }
    bad
}

// ------------------------------------------------------------------ P256VERIFY

const P256_N: &str = "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551";
const P256_P: &str = "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff";
const P256_B: &str = "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b";

/// EIP-7951: exactly 160 bytes `h || r || s || qx || qy`; `r`, `s` in `[1, n)`; `qx`, `qy` in
/// `[0, p)` and on the curve (which excludes (0, 0)); `R' = h s^-1 G + r s^-1 Q` not at infinity
/// and `R'.x mod n == r`. Returns the word 1 on success and empty otherwise. Costs 6900.
fn p256_model(input: &[u8]) -> Vec<u8> {
    use p256::{
        AffinePoint, EncodedPoint, ProjectivePoint, Scalar, U256,
        elliptic_curve::{
            PrimeField,
            group::Group,
            ops::Reduce,
            sec1::{FromEncodedPoint, ToEncodedPoint},
        },
    };
    if input.len() != 160 {
        return Vec::new();
    }
    let n = big(P256_N);
    let p = big(P256_P);
    let (r, s) = (
        BigUint::from_bytes_be(&input[32..64]),
        BigUint::from_bytes_be(&input[64..96]),
    );
    if r == BigUint::ZERO || r >= n || s == BigUint::ZERO || s >= n {
        return Vec::new();
    }
    let (qx, qy) = (
        BigUint::from_bytes_be(&input[96..128]),
        BigUint::from_bytes_be(&input[128..160]),
    );
    if qx >= p || qy >= p {
        return Vec::new();
    }
    let rhs = (&qx * &qx * &qx + &p * 3u8 - &qx * 3u8 + big(P256_B)) % &p;
    if (&qy * &qy) % &p != rhs {
        return Vec::new();
    }
    let q = Option::<AffinePoint>::from(AffinePoint::from_encoded_point(
        &EncodedPoint::from_affine_coordinates(
            p256::FieldBytes::from_slice(&input[96..128]),
            p256::FieldBytes::from_slice(&input[128..160]),
            false,
        ),
    ))
    .expect("the point satisfies the curve equation");
    let scalar = |b: &[u8]| {
        Option::<Scalar>::from(Scalar::from_repr(*p256::FieldBytes::from_slice(b)))
            .expect("checked below n")
    };
    let h = <Scalar as Reduce<U256>>::reduce_bytes(p256::FieldBytes::from_slice(&input[..32]));
    let s_inv = Option::<Scalar>::from(scalar(&input[64..96]).invert()).expect("s is non-zero");
    let point = ProjectivePoint::GENERATOR * (h * s_inv)
        + ProjectivePoint::from(q) * (scalar(&input[32..64]) * s_inv);
    if bool::from(point.is_identity()) {
        return Vec::new();
    }
    let x = BigUint::from_bytes_be(point.to_affine().to_encoded_point(false).x().unwrap());
    if x % &n != r {
        return Vec::new();
    }
    let mut out = vec![0u8; 32];
    out[31] = 1;
    out
}

fn p256_gen(r: &mut Rng) -> Vec<u8> {
    use p256::{
        ecdsa::{Signature, SigningKey, signature::hazmat::PrehashSigner},
        elliptic_curve::sec1::ToEncodedPoint,
    };
    let n = big(P256_N);
    let p = big(P256_P);
    let mut msg = r.word();
    match r.below(10) {
        0 => msg = [0; 32],
        1 => msg = [0xff; 32],
        2 => msg = be(&(&n + r.below(4))),
        _ => {}
    }
    let key = loop {
        if let Ok(k) = SigningKey::from_slice(&r.word()) {
            break k;
        }
    };
    let sig: Signature = key.sign_prehash(&msg).expect("signing works");
    let pk = key.verifying_key().to_encoded_point(false);
    let mut input = msg.to_vec();
    input.extend_from_slice(&sig.to_bytes());
    input.extend_from_slice(&pk.as_bytes()[1..]);
    for _ in 0..=r.below(2) {
        match r.below(16) {
            0..=2 => {} // valid
            3 => {
                // EIP-7951 accepts both s and n - s.
                let s = BigUint::from_bytes_be(&input[64..96]);
                if s != BigUint::ZERO && s < n {
                    input[64..96].copy_from_slice(&be(&(&n - s)));
                }
            }
            4 => input[32..64].copy_from_slice(&edge_word(r, &n, &p)),
            5 => input[64..96].copy_from_slice(&edge_word(r, &n, &p)),
            6 => input[96..160].fill(0), // (0, 0) is not on the curve
            7 => {
                // Off the curve: y + 1.
                let y = (BigUint::from_bytes_be(&input[128..160]) + 1u8) % &p;
                input[128..160].copy_from_slice(&be(&y));
            }
            8 => {
                // The negated key: on the curve but the wrong one. An earlier mutation may
                // have left y at or above p; keep that noncanonical coordinate as it is.
                let y = BigUint::from_bytes_be(&input[128..160]);
                if y < p {
                    input[128..160].copy_from_slice(&be(&((&p - y) % &p)));
                }
            }
            9 => {
                // A coordinate at or above p: the same point mod p when it fits in 32 bytes.
                let i = r.pick(&[96usize, 128]);
                let c = BigUint::from_bytes_be(&input[i..i + 32]) + &p;
                if c.bits() <= 256 {
                    input[i..i + 32].copy_from_slice(&be(&c));
                } else {
                    input[i..i + 32].copy_from_slice(&be(&p));
                }
            }
            10 => {
                let bit = r.below(8 * 160) as usize;
                input[bit / 8] ^= 1 << (bit % 8);
            }
            11 => {
                // The generator as the key.
                let g = p256::AffinePoint::GENERATOR.to_encoded_point(false);
                input[96..160].copy_from_slice(&g.as_bytes()[1..]);
            }
            12 => input[..32].copy_from_slice(&r.word()), // signed a different message
            13 => input = p256_infinity(r),
            14 => {
                let variant = r.below(4).min(2); // valid half the time
                input = p256_x_above_n(r, variant);
            }
            _ => input = r.bytes(160),
        }
    }
    if r.below(10) == 0 {
        // Every length but 160 fails.
        let len = match r.below(3) {
            0 => r.pick(&[0usize, 1, 32, 64, 96, 128, 159, 161, 192]),
            1 => r.below(320) as usize,
            _ => 160,
        };
        input.resize(len, r.next() as u8);
    }
    input
}

/// A signature whose `R'` has an x coordinate at or above n, so that EIP-7951's `R'.x mod n == r`
/// holds only for `r = R'.x - n`. About one x in 2^32 is that large, so real signatures never
/// reach it. With `R = (x, y)` for such an x, `Q = r^-1 (s R - h G)` makes
/// `h s^-1 G + r s^-1 Q = R`. `variant` 0 is that valid signature; 1 puts the unreduced `R'.x`
/// in `r` (at or above n: invalid); 2 uses `r + 1` (invalid).
fn p256_x_above_n(r: &mut Rng, variant: u64) -> Vec<u8> {
    use p256::{
        AffinePoint, ProjectivePoint, Scalar,
        elliptic_curve::{
            Field, PrimeField, point::DecompressPoint, sec1::ToEncodedPoint, subtle::Choice,
        },
    };
    let n = big(P256_N);
    let p = big(P256_P);
    loop {
        let t = BigUint::from_bytes_be(&r.bytes(28)) % (&p - &n);
        if t == BigUint::ZERO {
            continue;
        }
        let x = be(&(&n + &t));
        let Some(big_r) = Option::<AffinePoint>::from(AffinePoint::decompress(
            p256::FieldBytes::from_slice(&x),
            Choice::from(r.below(2) as u8),
        )) else {
            continue;
        };
        let r_s = Option::<Scalar>::from(Scalar::from_repr(*p256::FieldBytes::from_slice(&be(&t))))
            .expect("p - n < n");
        let (h, s) = (
            Scalar::random(&mut RngCore(r)),
            Scalar::random(&mut RngCore(r)),
        );
        if bool::from(s.is_zero()) {
            continue;
        }
        let r_inv = Option::<Scalar>::from(r_s.invert()).expect("t is non-zero");
        let q = ((ProjectivePoint::from(big_r) * s - ProjectivePoint::GENERATOR * h) * r_inv)
            .to_affine();
        let r_field = match variant {
            0 => be(&t),
            1 => x,
            _ => be(&(&t + 1u8)),
        };
        let mut input = h.to_repr().to_vec();
        input.extend_from_slice(&r_field);
        input.extend_from_slice(&s.to_repr());
        input.extend_from_slice(&q.to_encoded_point(false).as_bytes()[1..]);
        assert_eq!(
            p256_model(&input).is_empty(),
            variant != 0,
            "built so that R'.x >= n"
        );
        return input;
    }
}

/// An input whose `R' = h s^-1 G + r s^-1 Q` is the point at infinity: `Q = -(h / r) G`.
fn p256_infinity(r: &mut Rng) -> Vec<u8> {
    use p256::{
        ProjectivePoint, Scalar,
        elliptic_curve::{Field, PrimeField, sec1::ToEncodedPoint},
    };
    loop {
        let (h, r_s, s) = (
            Scalar::random(&mut RngCore(r)),
            Scalar::random(&mut RngCore(r)),
            Scalar::random(&mut RngCore(r)),
        );
        let Some(r_inv) = Option::<Scalar>::from(r_s.invert()) else {
            continue;
        };
        if bool::from(h.is_zero()) || bool::from(s.is_zero()) {
            continue;
        }
        let q = (ProjectivePoint::GENERATOR * -(h * r_inv)).to_affine();
        let mut input = h.to_repr().to_vec();
        input.extend_from_slice(&r_s.to_repr());
        input.extend_from_slice(&s.to_repr());
        input.extend_from_slice(&q.to_encoded_point(false).as_bytes()[1..]);
        assert!(p256_model(&input).is_empty(), "built to reach infinity");
        return input;
    }
}

fn p256_check(r: &mut Rng, n: usize) -> (usize, usize) {
    let providers: [(&str, &dyn Crypto); 2] = [
        ("NativeCrypto", &NativeCrypto),
        ("trait defaults", &DefaultCrypto),
    ];
    let (mut valid, mut bad) = (0, 0);
    for _ in 0..n {
        let input = p256_gen(r);
        let out = p256_model(&input);
        if !out.is_empty() {
            valid += 1;
        }
        let gas = gas_limit(r, 6900);
        let exp = expected(6900, Some(out), gas);
        check_case(
            "P256VERIFY",
            P256VERIFY.address,
            &input,
            gas,
            &exp,
            &providers,
            &mut bad,
        );
    }
    (valid, bad)
}

// ------------------------------------------------------------------ drivers

/// Unoptimized builds run the reference arithmetic far slower, so they run fewer cases.
const QUICK_DIVISOR: usize = if cfg!(debug_assertions) { 8 } else { 1 };

#[test]
pub(crate) fn difffuzz_precompiles_quick() {
    blake2b_reference_self_check();
    let mut r = Rng(0x0EC0_5EED);

    let (recovered, bad_ecrecover) = ecrecover_check(&mut r, 2000 / QUICK_DIVISOR);
    let bad_hashes = hashes_check(&mut r, 2000 / QUICK_DIVISOR, 5000);
    let bad_modexp = modexp_check(&mut r, 400 / QUICK_DIVISOR, 1024, false, &modexp_forks());
    let bad_modexp = bad_modexp + modexp_empty_modulus_check(&mut r, &modexp_forks());
    let bad_blake2f = blake2f_check(&mut r, 2000 / QUICK_DIVISOR, 2000);
    let (valid, bad_p256) = p256_check(&mut r, 2000 / QUICK_DIVISOR);
    eprintln!(
        "difffuzz_precompiles_quick: ecrecover recovered={recovered} mismatches={bad_ecrecover}; \
         hashes mismatches={bad_hashes}; modexp mismatches={bad_modexp}; blake2f mismatches={bad_blake2f}; \
         p256 valid={valid} mismatches={bad_p256}"
    );
    assert!(
        recovered > 400 / QUICK_DIVISOR,
        "too few recoveries: {recovered}"
    );
    assert!(
        valid > 250 / QUICK_DIVISOR,
        "too few valid P-256 signatures: {valid}"
    );
    assert_eq!(
        bad_ecrecover + bad_hashes + bad_modexp + bad_blake2f + bad_p256,
        0
    );
}

#[test]
#[ignore = "long-running differential fuzzer, see the module docs"]
fn difffuzz_precompiles_long() {
    blake2b_reference_self_check();
    let secs: u64 = env_or("DIFFFUZZ_SECS", 60);
    let seed: u64 = env_or("DIFFFUZZ_SEED", 1);
    let threads: usize = env_or("DIFFFUZZ_THREADS", 1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            std::thread::spawn(move || {
                let mut r = Rng(seed ^ (t as u64).wrapping_mul(0xA24B_AED4_963E_E407));
                let (mut cases, mut bad) = (0usize, 0usize);
                while std::time::Instant::now() < deadline {
                    bad += ecrecover_check(&mut r, 200).1;
                    bad += hashes_check(&mut r, 200, 50_000);
                    bad += modexp_check(&mut r, 50, 1024, true, &modexp_forks());
                    bad += blake2f_check(&mut r, 200, 1 << 16);
                    bad += p256_check(&mut r, 200).1;
                    cases += 1000;
                }
                (cases, bad)
            })
        })
        .collect();
    let (mut cases, mut bad) = (0, 0);
    for h in handles {
        let (c, b) = h.join().unwrap();
        cases += c;
        bad += b;
    }
    eprintln!(
        "difffuzz_precompiles_long: seed={seed} threads={threads} secs={secs} cases={cases} \
         mismatches={bad}"
    );
    assert_eq!(bad, 0);
}
