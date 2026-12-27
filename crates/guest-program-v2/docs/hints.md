# Hints: what the guest asks the prover, and how it checks the answers

A hint (a ZisK free-input call, or fcall) asks the executor for a value the guest could compute
itself but would rather check: an inverse, a square root, a quotient. Nothing in the proof
constrains the answer. This page lists every hint the guest uses on ZisK 1.4.0-alpha, the check
it makes before using each answer, why a dishonest answer can only halt the guest, why an honest
one always passes, and what a hints-stream producer must emit for it.

## Overview

The rule:

- Every hint answer is checked in the guest before it is used.
- A failed check has two sound outcomes. The guest either discards the hint and computes
  without it, or halts through the panic hook before `write_output`, so there is no output and
  no proof.
- A failed check never becomes validity false or an EVM outcome (a failed precompile, an
  exceptional halt). The first would let a prover make the guest reject a valid block. The
  second would let it change what a block does.

ziskemu always answers honestly, so no fixture can catch a guest that trusts a hint. Only the
checks, and the host tests that feed them wrong answers, protect the guest.

The guest meets hints in three ways:

| Class | Who checks the answer | Examples |
|---|---|---|
| Hints the guest asks itself | the guest's own code, in `crypto` and `evm` | GLV split, Fp2 inverses, square roots, big division, EVM division |
| Hints inside ziskos routines the guest calls | ziskos, inside the routine | `lift_x_secp256k1_c`, `inv_fn_secp256k1_c`, `decompress_bls12_381_c` |
| Syscalls whose results a hints ROM reads from the stream | the syscall's own constraints | `arith256`, `add256`, the curve and field operations |

Only the first class is the guest's responsibility to check. The release ELF halts on every
failed check except the keccak-f cache's, which discards the hint (and is off in the release
ELF). The other two classes matter to whoever produces the hints stream for proving.

Word counts and fcall names below are those of ZisK `v1.4.0-alpha`, the tag `bin/zisk`'s
manifest pins for `ziskos`.

## How to use and test it

1. Run the host tests that feed each check a wrong answer and assert the halt:

   ```bash
   cargo test --release -p crypto --lib -- a_lying_glv_hint_halts a_wrong_inverse_halts \
     a_lying_root_hint_halts a_wrong_hint_halts keccakf_cache_wrong_stored_state_is_computed
   cargo test --release -p evm --lib -- a_lying_division_hint_halts_before_any_output \
     a_quotient_one_too_large_halts a_remainder_not_below_the_divisor_halts \
     a_product_that_wraps_past_2_256_halts a_swapped_quotient_and_remainder_halts
   ```

   On the host, the ZisK arms of `crypto` and of `evm`'s `arith` compile under `cfg(test)`
   against models of the syscalls and the hints. Each model can be told to lie (a `LIE` or
   `CORRUPT` thread-local), and the test checks that the lie ends in the check's panic. On ZisK
   that panic is the halting hook.

2. Count the hints a call asks. These are the numbers a producer needs:

   ```bash
   cargo test --release -p crypto --lib -- calls_count_their_operations a_check_counts_its_operations \
     a_pairing_check_counts_its_operations a_verification_counts_its_operations \
     a_membership_test_counts_its_operations --nocapture
   ```

3. Run the crypto test guest under ziskemu, which answers every hint honestly, and compare its
   outputs with the host arm's. Build `bin/zisk` with `--features crypto-test` (see
   [bin/zisk/README.md](../bin/zisk/README.md#build)). Write the vectors with
   `cargo run --release -p crypto --example emit-vectors -- --out <dir>`: each `<name>.bin` is
   one call and `<name>.out` the host arm's output for it. Frame each `.bin` as ziskemu expects
   (a little-endian u64 length, then the bytes, then zero padding to a multiple of 8), run it
   with `ziskemu -e <elf> -i <framed input>`, and compare the output with `<name>.out`.

### Example

What the count tests of step 2 assert:

| Call | Hints asserted | Test |
|---|---|---|
| BLS12 G2 addition | 1 inverse | `bls12_twist`: `calls_count_their_operations` |
| BLS12 map to G2 | 1 square root | `bls12_twist`: `calls_count_their_operations` |
| BLS12 pairing check, `k` pairs | `69k + 31` inverses | `bls12_pairing`: `a_check_counts_its_operations` |
| BN254 pairing check, two pairs | `2 × 178 + 70` = 426 inverses | `bn254_pairing`: `a_pairing_check_counts_its_operations` |
| BN254 G2 membership | 89 inverses | `bn254_g2`: `a_membership_test_counts_its_operations` |
| KZG point evaluation | 33 inverses | `kzg`: `a_verification_counts_its_operations` |

The BLS12 pairing check asks 69 inverses a pair plus 31: 169 for 2 pairs and 238 for 3. The BN254
pairing check asks 178 a pair plus 70. With `--nocapture` the tests also print the Fp2 operation
counts, and the map to G2 prints its inverse count, which depends on the input.

In step 1, `a_lying_glv_hint_halts` feeds six lies: a magnitude of 2^128 for either half, a sign
of 2 for either half, a k2 off by one bit within the bounds, and k1's sign flipped. Each ends in
the panic `secp256k1's GLV hint failed its check`. `a_lying_division_hint_halts_before_any_output`
feeds six lies to DIV and SDIV (below), each of which halts before the quotient is written.

## The hints the guest checks

All but the EVM's division are asked through a `guest_zisk_*` wrapper in `bin/zisk/src/main.rs`
(`mod guest_symbols`) that returns ziskos's answer unchecked. The caller in `crypto` checks it.
The EVM's division is asked and checked in line in `crates/evm/src/arith.rs`.

### secp256k1 GLV split

- **Asks:** `fcall_secp256k1_glv_decompose(k)` for `k = u2 = s/r mod n`, through
  `guest_zisk_secp256k1_glv_hint`. The answer is `k1 ‖ k2 ‖ sign1 ‖ sign2`.
- **Used for:** the R half of `u1·G + u2·R` in public-key recovery: transaction senders,
  EIP-7702 authorities (`crates/evm/src/transaction.rs`) and ECRECOVER
  (`crates/evm/src/precompiles.rs`).
- **Check** (`checked_split`, `crates/crypto/src/secp256k1.rs`): both magnitudes below 2^128
  (their top two limbs zero), both signs 0 or 1, and
  `(-1)^sign1·k1 + (-1)^sign2·k2·λ ≡ k (mod n)`, computed with `mul_add_mod`.
- **A dishonest hint can only halt.** An answer that passes is a valid split, and every valid
  split gives the same point: `[k1]R + [k2]φ(R) = [u2]R`. Any other answer halts.
- **An honest hint always passes.** ziskos's producer splits by Babai rounding (the scalar's
  coordinates in a short lattice basis, rounded to the nearest integers), whose bounds keep both
  halves below 2^128 (the tests check the integers). The hint is asked only after `r` and `s`
  are in range and R exists.

### BN254 Fp2 inverse

- **Asks:** `fcall_bn254_fp2_inv(a)` through `guest_zisk_bn254_fp2_inverse`.
- **Used for:** every slope of the affine steps on the twist in ECPAIRING's Miller loop and G2
  membership test, `1/y_P` per pair, and the final exponentiation
  (`crates/crypto/src/{bn254_pairing,bn254_g2,bn254_final_exp}.rs`).
- **Check** (`inverse`, `crates/crypto/src/bn254_final_exp.rs`): `a · answer = 1`, compared on
  the field operation's canonical output.
- **A dishonest hint can only halt.** A nonzero element has exactly one inverse, so an answer
  that passes is it. A non-canonical representation of it is the same element and works as an
  operand. Any other answer halts.
- **An honest hint always passes.** It is only asked for nonzero elements. For points that
  passed their checks, the module documentation proves every denominator nonzero, and a zero
  denominator in the membership test returns "not in G2" before any hint.

### BLS12-381 Fp2 inverse

- **Asks:** `fcall_bls12_381_fp2_inv(a)` through `guest_zisk_bls12_381_fp2_inverse`. An Fp
  inverse is asked as the Fp2 inverse of `(a, 0)`, whose imaginary part the check forces to 0
  (`inverse` in `crates/crypto/src/bls12_g1.rs`).
- **Used for:** the BLS12 pairing check, KZG point evaluation, G2 addition, G2 MSM, and the maps
  to G1 and G2 (`crates/crypto/src/{bls12_pairing,kzg,bls12_twist,bls12_g2_msm,bls12_g1}.rs`).
- **Check** (`inverse`, `crates/crypto/src/bls12_381_tower.rs`): `a · answer = 1`, on the
  canonical output.
- **Dishonest and honest:** as for BN254. A zero denominator is handled before the hint (the
  point at infinity, or "not in G2").

### BLS12-381 Fp square root

- **Asks:** `fcall_bls12_381_fp_sqrt(a)` through `guest_zisk_bls12_381_fp_sqrt`, which passes
  ziskos a copy padded to the 8 words it reads. The answer is a flag and a root: `1, √a` or
  `0, √(2a)`.
- **Used for:** BLS12_MAP_FP_TO_G1's simplified SWU map (`square_root` in
  `crates/crypto/src/bls12_g1.rs`).
- **Check:** the root is canonical (below p, since its sign is read), and either the flag is 1
  and `r² = a`, or the flag is 0 and `r² = 2a`. Any other flag halts.
- **A dishonest hint can only halt.** `r² = 2a` proves that `a` is not a square, because 2 is
  not a square modulo p (p ≡ 3 mod 8) and `a ≠ 0`. So a passing answer is either a real root or a
  real proof of non-residuosity. Either root of a square gives the same point: the map then picks
  the sign from `u`.
- **An honest hint always passes.** `a = g(x) ≠ 0` always (a root would be a point of order 2,
  and the curve's order is odd), and for a nonzero `a` exactly one of `a` and `2a` is a square.
  One hint serves both of SWU's cases.

### BLS12-381 Fp2 square root

- **Asks:** `fcall_bls12_381_fp2_sqrt(a)` through `guest_zisk_bls12_381_fp2_sqrt`, which passes
  ziskos a copy padded to the 16 words it reads. The answer is `1, √a` or `0, √(a·ξ)`.
- **Used for:** BLS12_MAP_FP2_TO_G2 (`crates/crypto/src/bls12_twist.rs`).
- **Check:** both coordinates of the root below p, and either the flag is 1 and `r² = a`, or the
  flag is 0 and `r² = a·ξ`.
- **Dishonest and honest:** as for Fp, with ξ, a non-square in Fp2, in place of 2.

### Big-integer division (long MODEXP)

- **Asks:** `fcall_bigint_div(t, N)` through `guest_zisk_bigint_div`: a quotient and a remainder
  with their lengths in limbs.
- **Used for:** each reduction of MODEXP's long path, for moduli of 49 to 1,024 significant
  bytes (`Divider::reduce` in `crates/crypto/src/modexp_long.rs`). On its Montgomery path (an odd
  modulus and an exponent of 16 bits or more) it is used only for the base's reduction and its
  move to Montgomery form.
- **Check** (`division_holds`, `crates/crypto/src/modexp_long.rs`): both lengths within their
  buffers (ziskos itself halts past them), the unwritten rest of each buffer zeroed, `r < N`,
  and `q·N + r = t` computed in full.
- **A dishonest hint can only halt.** By the uniqueness of Euclidean division, only one `q` and
  one `r` satisfy `q·N + r = t` with `0 ≤ r < N`, so a passing answer is the true one. The tests
  try a quotient off by one, a remainder off by one, `r + N` with `q − 1` (which keeps the
  equation but breaks `r < N`) and an oversized length (`a_wrong_hint_halts`).
- **An honest hint always passes.** The buffers are sized for the true quotient of `t` by `N`.

### EVM division (DIV and SDIV)

- **Asks:** `FCALL_UINT256_DIV` (fcall 19, the one ziskos's `div_rem256_c` asks) with `a` and `b`
  as its two 4-word parameters, in line in `division_hint` (`crates/evm/src/arith.rs`). It copies
  the answer `q ‖ r`, 8 words, into the first 64 bytes of one static block with one input copy.
  Then it fires `arith256` on the parameters the same block holds, preset to `q·b + r`. It
  reaches the block by loading its address from a constant slot (`HINT_ADDRESS`). The fcall and
  the `arith256` are those of `div_rem256_c`, in the same order.
- **Used for:** DIV, and SDIV on the operands' magnitudes, when the divisor is not zero and an
  operand is wider than one limb. One-limb operands and a zero divisor are computed natively
  (`div_rem_native`).
- **Check** (`check_division`): `arith256`'s low half equals `a` and its high half is zero, so a
  quotient whose product wraps past 2^256 fails; and `r < b`. A failed check is an `assert!`,
  which halts through the panic hook.
- **A dishonest hint can only halt.** By the uniqueness of Euclidean division, only one `q` and
  one `r` satisfy `q·b + r = a` over 512 bits with `0 ≤ r < b`, so a passing answer is the true
  one. The quotient is used only after the check. The tests try a quotient or a remainder one
  too large, `q − 1` with `r + b`, a quotient whose product wraps, a 4-word answer and an answer
  shifted by a length word (`a_lying_division_hint_halts_before_any_output`).
- **An honest hint always passes.** It is asked only for a nonzero divisor.
- **Why in line:** ziskos's `div_rem256_c` reads its answer one CSR at a time and builds a
  parameter block per call. Being a call, it also makes DIV's threaded handler start over in a
  full handler that saves its registers. In line, the handler makes no call.

### Keccak-f cache (feature `keccakf-cache`, off in the release ELF)

- **Asks:** `fcall_set_keccakf_cache_index` to cache a permutation under an index, and
  `fcall_get_keccakf_cache_index(state)` for the index a permutation with input `state` was
  cached under (`guest_zisk_keccakf_cache_set_index`, `guest_zisk_keccakf_cache_get_index`).
- **Check** (`checked_hit`, `crates/crypto/src/keccakf_cache.rs`): the index names an entry of
  the guest's own table, and that entry's stored input state equals `state` word for word.
- **A dishonest hint can only cost steps.** A failed check is a miss: the guest computes the
  permutation itself. This is the one hint the guest discards instead of halting on.
- **An honest hint always passes** when the permutation was cached.

## Hints inside ziskos routines

The guest calls some of zisklib's checked routines directly. Each asks its own fcall and checks
the answer inside ziskos, halting on a wrong one through the same panic hook:

| Routine | Fcall | ziskos's check | Caller |
|---|---|---|---|
| `lift_x_secp256k1_c` | `fcall_secp256k1_fp_sqrt` | `y² = x³ + 7`, parity; "no root" certified | recovery |
| `inv_fn_secp256k1_c` | `fcall_secp256k1_fn_inv` | `r · r⁻¹ = 1` | recovery |
| `decompress_bls12_381_c` | `fcall_bls12_381_fp_sqrt` | root canonical, squared; "no root" certified | KZG |
| `scalar_mul_bls12_381_c` | `fcall_msb_pos_256` | top bit set, scalar rebuilt equal | KZG, up to 2 |

A "no root" answer is certified the same way in both square-root routines: the hint returns a
root of `x` times a fixed non-residue, which the routine checks. `decompress_bls12_381_c` also
accepts only `0xc0` followed by 47 zero bytes as the point at infinity. For the scalar
multiplication, ziskos checks that the hinted top bit of the scalar is set and that the scalar
rebuilt from the bits its loop walks equals the input. It asks its hint once per call, and only
when the scalar reduced mod r is not 0, 1 or 2, which ziskos answers directly. The guest makes
no call for a point at infinity. So a KZG point evaluation asks it at most twice (for `[y]G1`
and `[z]π`; it skips a zero `y` or `z`).

Because the guest calls these `_c` routines directly, no built-in hint covers their fcalls: a
producer must emit them itself (below). Of the `zkvm_*` accelerators the guest still calls, only
`zkvm_secp256r1_verify` asks fcalls, and its wrapper emits ziskos's built-in hint natively, so a
native producer gets those words for free.

The ZisK library's assembly routines that `bin/zisk` reaches through its `guest_zkvmcall_*`
thunks ask no fcall:

- `zkvm_bn254_g1_add`, `zkvm_bn254_g1_mul`, `zkvm_bls12_g1_add` and `zkvm_bls12_g1_msm` serve
  ECADD, ECMUL, G1ADD and G1MSM. ECMUL's routine finds the scalar's top bit itself. Their curve
  operations, and the BLS12-381 routines' `arith384_mod`, still read the stream (below).
- `zkvm_keccak256` serves keccak256 of 192 bytes or more, and `zkvm_sha256` serves SHA-256.
  Their `keccak_f`, `sha256_f` and DMA operations read nothing from the stream.

The inline U256 routines behind the EVM's arithmetic ask none
([crates/evm/README.md](../crates/evm/README.md)). The EVM's division asks its fcall itself
(above), not through `div_rem256_c`.

## What a hints-stream producer must emit

A hints-enabled ZisK ROM reads the answer of every fcall, and the result of some syscalls, from
one untagged stream, in execution order, with no fallback. A missing or extra word shifts every
later read. ziskos's `zkvm_*` wrappers emit their built-in hints natively. The raw syscalls and
fcalls the guest calls directly do not, and neither do the ZisK library routines it reaches
through thunks and inline zkvmcalls. So a producer for this guest must emit, in order,
everything below. An fcall's answer is read as `[n, n words]`.

| Fcall | Words in | Stream words out | Calls per use |
|---|---|---|---|
| `fcall_secp256k1_glv_decompose` | 4 | `[10, 10 words]` | 1 per recovery |
| `fcall_bn254_fp2_inv` | 8 | `[8, 8 words]` | see below |
| `fcall_bls12_381_fp2_inv` | 12 | `[12, 12 words]` | see below |
| `fcall_bls12_381_fp_sqrt` | 8 (6 limbs, zero-padded) | `[7, 7 words]` | 1 per map to G1 |
| `fcall_bls12_381_fp2_sqrt` | 16 (12 limbs, zero-padded) | `[13, 13 words]` | 1 per map to G2 |
| `fcall_bigint_div` | `t`, `N`, with lengths | `[q + r + 2, q, q words, r, r words]` | 1 per reduction |
| `fcall_uint256_div` (fcall 19) | 8 (`a`, `b`) | `[8, q(4), r(4)]` | see below |
| `fcall_msb_pos_256` (inside ziskos) | 4, plus an input count | `[2, limb, bit]` | KZG, up to 2 |
| other ziskos-internal fcalls | per routine | as recorded | as each routine asks |

Calls per use:

- **GLV split:** one per recovery (transaction sender, EIP-7702 authority, ECRECOVER), after
  `lift_x`'s square root and `inv_fn`'s inverse.
- **BN254 Fp2 inverse:** ECPAIRING asks 89 for every finite G2 point (its membership test, run
  whether or not its pair is skipped). It asks 89 more for each pair of two finite points in the
  Miller loop, and 70 for the final exponentiation once per call that runs the loop: 178 a pair
  of finite points plus 70. A call of one pair runs no Miller loop on either curve (the pairing
  is non-degenerate), but it still checks its points.
- **BLS12-381 Fp2 inverse:** a BLS12 pairing check asks 69 per pair plus 31, a KZG point
  evaluation 33, and a G2 addition 1. A map to G2 asks a number that depends on the input, a map
  to G1 up to 2, and a G2 MSM one per affine step, which depends on the scalars.
- **Big division:** one for the base when it has `n` words or more and is not below N (`n` being
  N's length in 256-bit words). Then one for every square and every multiply, the window table's
  powers included (2 for 2-bit windows, 14 for 4-bit ones): each product is a `2n`-word buffer,
  so it always takes the hint. On the Montgomery path, after the base's, there is one more for
  B·R and none per product. Its words in are `4·len(t) + 4·len(N)` limbs plus the two length
  words, `t` and `N` being counted in 256-bit words.
- **EVM division:** one per DIV or SDIV whose divisor is not zero and whose operands (SDIV's
  magnitudes) are not both one limb, followed at once by its `arith256`'s 8 words. SDIV's
  negations come around it, each one `add256` (5 words) through the `sub` zkvmcall, whether or
  not `add256-inplace` is on. There is one for each negative operand before the fcall, and one
  for the quotient after the `arith256` when the signs differ. They also run on the native
  paths (operands of one limb, or a zero divisor), where no fcall comes between them.
- **SMOD's negations** (`signed_rem_in_place`, `crates/evm/src/arith.rs`): no fcall, but the same
  `add256` words through the `sub` zkvmcall, whether or not `add256-inplace` is on. There is one
  for each negative operand before the remainder, and one for the remainder after it when the
  dividend is negative. They run whether the remainder comes from `arith256_mod` or from the
  native one-limb path.
- **`fcall_msb_pos_256`:** up to two per KZG point evaluation, one per scalar multiplication
  whose point is finite and whose scalar reduced mod r is not 0, 1 or 2. ECMUL asks none.
- **ziskos-internal fcalls:** whatever the routine asks. ziskos's `hints` feature records the
  same words when the routine runs natively.

The BN254 count per pair is the G2 membership test's 89 (62 doublings and 23 additions in
`[x]Q`, then four steps), one for `1/y_P`, 65 doublings, 21 additions and the two closing lines.
The BLS12 count per pair is `1/y_P` and 68 slopes, the loop's own steps doubling as the G2
membership test. A G2 point whose pair is skipped runs the same steps without lines. The final
exponentiation asks 70 (BN254) or 31 (BLS12) once per check that runs the Miller loop.

Syscalls whose results a hints ROM also reads from the stream, and which no built-in hint covers
when the guest calls them directly or through ZisK's library routines:

| Syscall | Words per call | Guest paths |
|---|---|---|
| `arith256` | 8 | EVM MUL (in `zkvm_u256_le_mul`), EXP, DIV and SDIV (one after each division fcall); long MODEXP |
| `add256` | 5 | EVM ADD, SUB (in `zkvm_u256_le_add`, `_sub`; `add256-inplace`, the default); SDIV's and SMOD's negations (in `_sub`, always); long MODEXP |
| `arith384_mod` | 6 | MODEXP for 33 to 48-byte moduli; BLS12 field arithmetic, G1ADD's and G1MSM's routines |
| secp256k1 add, dbl | 8 | recovery |
| BN254 curve and complex operations | 8 | ECADD's and ECMUL's routines, ECPAIRING |
| BLS12-381 curve and complex operations | 12 | every BLS12 precompile, KZG |

The ROM computes the rest, and they need nothing in the stream: `keccak_f`, `sha256_f`,
`arith256_mod` (MOD's and SMOD's, fired in line, and ADDMOD's and MULMOD's routines included),
the BLAKE2b rounds, chained or not, DMA, JUMPDEST and input reads. So do the routines behind
SIGNEXTEND, SGT, BYTE, SHL and SHR, which run no precompile at all.

## Design decisions

- **Hints where the check is cheaper than the computation.** An inverse costs one product to
  check and an exponentiation to compute; a square root likewise. A GLV split costs one
  `mul_add_mod` to check and a lattice reduction to compute. Long MODEXP on a checked division
  replaces `zkvm_modexp`'s allocating glue.
- **Ask in line where a call would cost every execution.** A threaded handler that calls a
  function saves its registers on every path. So the EVM's division asks its fcall and fires its
  `arith256` through CSR writes on a static block, rather than through `div_rem256_c`.
- **Halt rather than fall back.** A fallback would carry a second, unhinted path for every
  primitive. Halting is sound because an honest prover never fails a check, and it keeps the
  guest's behavior identical to the spec's for every proof that exists.
- **Negative answers carry a certificate.** "Not a square" comes with a root of `2a` or `a·ξ`.
  The guest never takes "no" on the executor's word.
- **Compare canonical outputs.** The checks compare the field operation's canonical result, so a
  hint in a non-canonical but equal representation passes and works, and nothing depends on how
  the executor represents its answer. Square roots are the exception: their sign is read, so
  the root itself must be canonical.

## Invariants and soundness

| Invariant | Test |
|---|---|
| Every lie about the GLV split halts | `secp256k1::tests::a_lying_glv_hint_halts` |
| Any split that passes recombines to `u2` and agrees with libsecp256k1 | `the_hinted_split_recombines_and_agrees_with_libsecp256k1s` |
| A wrong Fp2 inverse halts (BN254, BLS12) | `bn254_final_exp`, `bls12_381_tower`: `a_wrong_inverse_halts` |
| A lying root or flag halts (Fp, Fp2) | `bls12_g1`, `bls12_twist`: `a_lying_root_hint_halts` |
| A wrong quotient, remainder or length halts | `modexp_long::tests::a_wrong_hint_halts` |
| A wrong cached state is computed, not used | `keccakf_cache_wrong_stored_state_is_computed` |
| A lying EVM division hint halts DIV and SDIV before the quotient is written | `evm`'s `arith::tests::a_lying_division_hint_halts_before_any_output` |
| A wrong quotient, a remainder not below the divisor, a wrapping product or swapped words fail the division check | `evm`'s `arith::tests`: `a_quotient_one_too_large_halts`, `a_remainder_not_below_the_divisor_halts`, `a_product_that_wraps_past_2_256_halts`, `a_swapped_quotient_and_remainder_halts` |
| The hint counts per call | the five count tests of step 2 |

Nothing in the guest calls `div_rem256_c`. MOD and SMOD ask no hint: one `arith256_mod` gives
their remainder.

## References

- ziskos at `v1.4.0-alpha`: `zisklib/fcalls/` (the wrappers and their word counts),
  `zisklib/lib/` (the checked routines); ZisK's `ziskasm/zisklib/zkvm/` (the library routines the
  guest reaches through thunks and inline zkvmcalls).
- Code: `bin/zisk/src/main.rs` (`mod guest_symbols`), `crates/crypto/src/{secp256k1,
  bn254_final_exp,bls12_381_tower,bls12_g1,bls12_twist,modexp_long,keccakf_cache,zisk}.rs`,
  `crates/evm/src/arith.rs` (the EVM division).
- EIPs: 196, 197, 2537, 4844, 198 and 7823 (MODEXP), 7702.
- Docs: [crates/crypto/README.md](../crates/crypto/README.md),
  [bin/zisk/README.md](../bin/zisk/README.md), [crates/evm/README.md](../crates/evm/README.md),
  [zisk-cost-model.md](zisk-cost-model.md), [README.md](README.md).
