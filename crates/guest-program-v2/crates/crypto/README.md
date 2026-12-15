# crypto

Every cryptographic primitive the stateless guest needs, behind one trait. The ZisK arm runs them
on ZisK's precompile syscalls and on hints it checks; the host arm runs them on standard crates for
host tests and host callers. Both arms reject exactly the inputs the execution spec rejects.

This page has two layers. Sections 1 to 3 are for an engineer new to the guest: what the crate does,
how to run it, and how each precompile is built. Section 4 is for an auditor: every hint and its
check, the curve and subgroup checks against the EIPs, encodings, the cfg arms, and the tests that
pin each family.

The page describes the crate on ZisK 1.4.0-alpha (ziskos tag `v1.4.0-alpha`, pinned in
[`bin/zisk/Cargo.toml`](../../bin/zisk/Cargo.toml)). It names ZisK's operations and hints but not
their parameter layouts or IDs, which move with the ZisK version. Cost figures here and in the
code's comments are approximate ziskemu measurements of single operations, and they shift with the
ZisK version. [`docs/zisk-cost-model.md`](../../docs/zisk-cost-model.md) explains what ZisK charges, and
[`docs/hints.md`](../../docs/hints.md) lists every hint in the guest.

## 1. Overview

### What it does

`Crypto` ([`src/lib.rs`](src/lib.rs)) has one method per primitive: keccak256, SHA-256,
RIPEMD-160, secp256k1 recovery, secp256r1 verification, MODEXP, BN254 (add, mul, pairing check),
BLAKE2F, KZG point evaluation, and EIP-2537's seven BLS12-381 operations. keccak256 also has
`keccak256_opcode` for the KECCAK256 opcode's inputs, which is `keccak256` unless an
implementation memoizes them (the ZisK one does), `keccak256_parts` for a message split across
slices, and the sponge-state methods (`keccak256_keeping`, `keccak256_resumed`,
`keccak256_entry`) that let the trie re-hash an edited node from the state its unchanged leading
blocks left.

Inputs are the precompiles' own encodings. A method returns `None` or `false` when the spec would
reject the input (a coordinate not below the field modulus, a point off its curve or outside its
subgroup, a length that is not a whole number of pairs), and the caller maps that to the
precompile's failure. Gas, input framing and the call-level checks belong to the callers in
`crates/evm`: ECRECOVER's `v`, the low-s rule for transaction signatures, the KZG versioned hash.

### Where it sits

| Caller | What it calls |
|---|---|
| `evm::precompiles::run` | every precompile except IDENTITY |
| `evm::transaction` | signing hashes; sender and EIP-7702 authority recovery |
| `trie` | `keccak256` and `keccak256_parts` for node hashes |
| `ssz::merkle` | `sha256_pair` for `hash_tree_root` |
| `stateless::requests` | `sha256_parts` and `sha256` for the requests hash |

`bin/zisk` builds one `ZiskCrypto` per run and passes it down; host code passes `&HostCrypto`.
[`docs/data-flow.md`](../../docs/data-flow.md) shows where these calls fall between reading the
input and writing the output.

### Public API

- `Crypto`, implemented by `ZiskCrypto` (only on ZisK) and `HostCrypto` (feature `host`).
- `KECCAK_EMPTY`; `MODEXP_MAX_LEN`, 1,024 bytes (EIP-7823); the pair lengths `BN254_PAIR_LEN` (192),
  `BLS12_G1_MSM_PAIR_LEN` (160), `BLS12_G2_MSM_PAIR_LEN` (288) and `BLS12_PAIR_LEN` (384).
- `ops`: the `crypto-test` call format, one primitive call per input, decoded by the same code in
  the host emitter and in the ZisK test guest.
- `parts`: keccak256 and SHA-256 over a caller-supplied permutation or compression, which hash
  several slices where they lie.
- `keccak_memo` and `keccakf_cache` (the keccak repeat caches), `bls_encoding` (EIP-2537's 64-byte
  field elements to ZisK's 48), `profile` (ZisK profile tags, empty in a release ELF).

## 2. How to use and test it

### Steps

1. Run the host tests. They cover the host arm and, through models of ZisK's operations, the
   algorithm code of the ZisK arm.
2. For a change to curve or field code, run the long differential runs of the family you touched.
3. Write the `crypto-test` vectors, then run them under ZisK's emulator, where `src/zisk.rs`
   itself runs.

### Run the host tests

```bash
cargo test --release -p crypto
```

This runs the unit tests of every module (the ZisK arm's algorithms against their models and the
reference crates, and the hint checks against lying models), `tests/vectors.rs` (the host arm
against the published vectors in `tests/data/`) and `tests/zisk_vector_coverage.rs` (the
`crypto-test` calls against the branches of the ZisK arm). The crate's dev-dependency on itself
turns on `host`, so no feature flag is needed.

### Run the long differential runs

The randomized differentials run a few cases by default. An environment variable sets a long run:

- `BN254_FINAL_EXP_CASES` (default 64): `bn254_final_exp::tests::the_final_exponentiation_matches_the_exact_power`
- `BN254_G2_CASES` (64): `bn254_g2::tests::membership_matches_the_order_check`
- `BN254_PAIRING_CASES` (16): `bn254_pairing::tests::the_reduced_pairing_matches_arkworks`
- `BLS12_FINAL_EXP_CASES` (16): `bls12_381_tower::tests::the_final_exponentiation_matches_the_exact_power`
- `BLS12_PAIRING_CASES` (6): `bls12_pairing::tests::the_check_matches_blst`
- `BLS12_G1_CASES` and `BLS12_G2_CASES` (64 each): `bls12_pairing::tests::g1_membership_matches_the_order_check` and `membership_matches_the_order_check`
- `BLS12_G2_MSM_CASES` (24): `bls12_g2_msm::tests::random_calls_match_the_host_arm`
- `BLS12_MAP_CASES` (16): `the_map_matches_blst` in `bls12_g1` and `bls12_twist`
- `KZG_CASES` (8): `kzg::tests::verification_matches_c_kzg`

```bash
KZG_CASES=10000 cargo test --release -p crypto kzg::tests::verification_matches_c_kzg
```

### Write the crypto-test vectors

```bash
cargo run --release -p crypto --example emit-vectors -- --out vectors/crypto
# wrote <n> vectors to vectors/crypto
```

Each vector is a pair: `<index>-<op>.bin` holds one `ops` call (an op byte, then the arguments), and
`.out` holds the host arm's output (a status byte, then the result). `manifest.tsv` names each
vector's source. Keccak runs twice per call, so that on ZisK a 20-, 32- or 64-byte input also takes
the memo's hit path. A result of 256 bytes or more (G2 points, long MODEXP results) does not fit
after the status byte in the guest's 256-byte output, so it is replaced by its length and its
SHA-256, with the status's `0x80` bit set ([`src/ops.rs`](src/ops.rs)). Two of them:

```
<index>-keccak256  .bin 01                       keccak256 of no data
                   .out 01 c5d2…a470 c5d2…a470   OK, then the hash twice
<index>-bn254_add  .bin 07 18b1…3dc9 …           geth's bn256Add chfast1: op 7, p1 ‖ p2
                   .out 01 2243…9703 301d…c915   OK, then the sum
```

### Run them under ZisK

Build `bin/zisk` with its `crypto-test` feature, with the flags its
[README](../../bin/zisk/README.md) gives, and run each `.bin` through ziskemu, framed as that
README describes:

```bash
cd bin/zisk
cargo-zisk build --release --features crypto-test
ziskemu -e target/elf/riscv64ima-zisk-zkvm-elf/release/guest-zisk -i <vector>.zisk -o <vector>.public
```

The `crypto-test` guest runs `crypto::ops::run(&ZiskCrypto::new(), input)` and writes the result.
Its first `output_len` bytes (from `manifest.tsv`; ziskemu pads the output to 4-byte slots) must
equal the vector's `.out` byte for byte.

### A working example

The host arm through the trait and through the `ops` format, with its output:

```rust
use crypto::ops::{Op, encode, run};
use crypto::{Crypto, HostCrypto};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn main() {
    // MODEXP: 3^5 mod 7, written into a buffer as long as the modulus.
    let mut out = [0u8; 1];
    assert!(HostCrypto.modexp(&[3], &[5], &[7], &mut out));
    println!("modexp: {out:?}");

    // ECADD: BN254's generator (1, 2) added to itself.
    let mut generator = [0u8; 64];
    generator[31] = 1;
    generator[63] = 2;
    let sum = HostCrypto.bn254_g1_add(&generator, &generator).unwrap();
    println!("ecadd: {}", hex(&sum));

    // An x-coordinate equal to p is rejected, not reduced.
    let mut at_p = generator;
    at_p[..32].copy_from_slice(&[
        0x30, 0x64, 0x4e, 0x72, 0xe1, 0x31, 0xa0, 0x29, 0xb8, 0x50, 0x45, 0xb6, 0x81, 0x81, 0x58,
        0x5d, 0x97, 0x81, 0x6a, 0x91, 0x68, 0x71, 0xca, 0x8d, 0x3c, 0x20, 0x8c, 0x16, 0xd8, 0x7c,
        0xfd, 0x47,
    ]);
    println!("ecadd at p: {:?}", HostCrypto.bn254_g1_add(&at_p, &generator));

    // The same MODEXP as a crypto-test call: op 6, three u32 lengths, the operands.
    let call = encode(Op::Modexp, &[0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 3, 5, 7]);
    println!("ops::run: {:?}", run(&HostCrypto, &call));
}
```

With `crypto = { path = "crates/crypto", features = ["host"] }` and `cargo run --release`:

```
modexp: [5]
ecadd: 030644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd315ed738c0e0a7c92e7845f96b2ae9c0a68a6a449e3538fc7ff3ebf7a5a18a2c4
ecadd at p: None
ops::run: [1, 5]
```

`None` is what `evm::precompiles` turns into ECADD's exceptional halt. In the guest, `[1, 5]` is
what the `crypto-test` ELF must write for the same input.

## 3. Design

### Two arms

- `ZiskCrypto` ([`src/zisk.rs`](src/zisk.rs)), gated by
  `all(target_os = "zkvm", target_vendor = "zisk")`: ziskos's accelerators, the ZisK library's
  assembly routines, raw syscalls and checked hints.
- `HostCrypto` ([`src/host/`](src/host)), feature `host`: host-only crates (tiny-keccak, sha2,
  ripemd, k256, p256, arkworks, blst, c-kzg), with MODEXP and BLAKE2F written from the spec's code.

The ZisK arm's algorithm modules (`secp256k1`, `bn254_*`, `bls12_*`, `kzg*`, `modexp*`,
`blake2b_round`) compile under `any(test, <ZisK cfg>)`. In a host test build, each module's
`syscall` block is replaced by a model of the ZisK operations it calls, written on blst, arkworks or
the host arm, so the ZisK algorithm runs in host tests against the reference crates. The models
count operations, and they can be told to lie, which is how the hint checks are tested. Only
`src/zisk.rs`, the routing itself, has no host build; the `crypto-test` guest runs it.

Features:

- `host`: `HostCrypto`. Its crates are declared under `cfg(not(target_os = "zkvm"))`, so no feature
  combination can pull one into the ZisK ELF.
- `keccakf-cache`: ZisK's keccak-f cache in place of the software memo.
- `profiling`: ZisK profile tags per component and per precompile, which ziskemu's `-X` report
  aggregates. `bin/zisk`'s `profiling` feature turns it on, and that ELF is never proved.

### Module map

| Module | Serves | ZisK primitives |
|---|---|---|
| `zisk.rs` | the ZisK arm's routing | none of its own |
| `host/` | the host arm | none |
| `parts.rs` | keccak256, SHA-256 parts and pairs | keccak-f, SHA-256 compression |
| `keccak_memo.rs` | the default keccak repeat cache | none |
| `keccakf_cache.rs` | the keccak-f cache (feature) | cache fcalls |
| `blake2b_round.rs` | BLAKE2F | BLAKE2b round |
| `modexp384.rs` | MODEXP, modulus up to 48 bytes | `arith256_mod`, `arith384_mod` |
| `modexp_long.rs` | MODEXP, 49 to 1,024 bytes | `arith256`, `add256`, division hint |
| `secp256k1.rs`, `build.rs` | ECRECOVER, transaction senders | curve add and double, GLV hint |
| `bn254_g1.rs` | ECPAIRING's G1 decoder; a tested ECADD and ECMUL path that is not linked | curve add and double, zisklib scalar mul |
| `bn254_final_exp.rs` | BN254's Fp12 tower, final exponentiation | Fp2 add, sub, mul; inverse hint |
| `bn254_g2.rs` | BN254's G2 subgroup test | the same |
| `bn254_pairing.rs` | ECPAIRING | the same |
| `bls_encoding.rs` | EIP-2537's field encoding | none |
| `bls12_381_tower.rs` | BLS12-381's Fp12 tower, final exponentiation | Fp2 add, sub, mul; inverse hint |
| `bls12_pairing.rs` | PAIRING_CHECK, G1 and G2 membership | Fp2 and curve operations |
| `bls12_twist.rs` | G2ADD, MAP_FP2_TO_G2 | Fp2 operations, Fp2 square-root hint |
| `bls12_g2_msm.rs` | G2MSM | the twist's steps |
| `bls12_g1.rs` | MAP_FP_TO_G1 | `arith384_mod`, curve operations, Fp square-root hint |
| `kzg.rs`, `kzg_lines.rs` | POINT_EVALUATION | the BLS12-381 layer, zisklib G1 helpers |
| `ops.rs` | the `crypto-test` format | none |
| `profile.rs` | profile tags | none |

### How a precompile call reaches a syscall

```mermaid
flowchart TD
    call["EVM call to a precompile address"] --> run["evm::precompiles::run<br/>gas, input framing, call-level checks"]
    run --> trait["Crypto method on ZiskCrypto<br/>src/zisk.rs"]
    trait -->|"RIPEMD160,<br/>P256VERIFY"| zkvm["ziskos zkvm_* accelerator,<br/>declared by zkvm-interface"]
    trait -->|"keccak256 from 192 bytes, one-buffer SHA-256,<br/>ECADD, ECMUL, BLS12 G1ADD and G1MSM"| asm["ZisK library assembly routine,<br/>bin/zisk's guest_zkvmcall_* thunk"]
    asm --> circuits
    trait -->|"every other primitive"| ours["our module<br/>secp256k1, bn254_*, bls12_*, kzg,<br/>modexp*, blake2b_round, parts"]
    ours --> raw["raw syscalls and zisklib helpers,<br/>ziskos C exports"]
    ours --> hint["guest_zisk_* hint wrapper,<br/>bin/zisk/src/main.rs"]
    hint --> fcall["ziskos fcall:<br/>the executor's answer, unproven"]
    fcall --> check{"our check"}
    check -->|"passes"| ours
    check -->|"fails"| halt["panic, then the halting hook:<br/>no output, no proof"]
    zkvm --> circuits["ZisK precompile circuits<br/>prove each syscall's result"]
    raw --> circuits
```

Three kinds of symbol reach ziskos. `zkvm_*` accelerators are declared by `zkvm-interface`. Raw
syscalls (`syscall_*`) and zisklib's C helpers (`*_c`) are ziskos's own unmangled exports. The
`guest_zisk_*` wrappers are defined in `bin/zisk`, the only crate that links ziskos, around ziskos
items that are not C symbols, among them the fcalls. The `guest_zkvmcall_*` thunks, also in
`bin/zisk`, reach the ZisK library's assembly routines instead: each is a `csrs` of the routine's
id, which the transpiler turns into a tail jump into the routine. A missing symbol fails the ZisK
link; nothing falls back silently.

### keccak256

- Below 192 bytes the sponge is ours: `parts::keccak256` over the raw keccak-f syscall. ziskos's
  Rust `zkvm_keccak256` loads, XORs and stores every block, the first into a zero state included,
  and pads the last as a full 136-byte block; ours copies the first block into the zero state and
  XORs the padded tail only up to its padding byte. The permutation sequence equals zisklib's,
  which `keccak_sponges_permute_the_states_zisklib_keccak256_permutes` pins.
- From 192 bytes on, keccak256 runs on the ZisK library's assembly `zkvm_keccak256`
  (`ziskasm/zisklib/zkvm/keccak.zisk`, through bin/zisk's `guest_zkvmcall_keccak256`). It XORs
  each block after the first in two steps a word, against our sponge's load, XOR and store, and
  the padded last block whole. Its setup costs more than our sponge's, so below one block and a
  56-byte tail ours costs less (`KECCAK_ROUTINE_MIN_LEN`). The routine moves bytes with the DMA
  precompiles, asks no hint and has no `end`. A misaligned message of up to 1,024 bytes (every
  witness node) is first copied to an aligned stack buffer, since the routine reads every block
  after the first with 8-byte loads where the message lies.
- Empty input returns `KECCAK_EMPTY` without a call.
- 20-, 32- and 64-byte inputs (addresses, storage slots, mapping-slot preimages) go through a
  direct-mapped memo first, allocated zeroed once by `ZiskCrypto::new`: 2^14 buckets of 104 bytes
  (1,703,936 bytes) for the 20- and 64-byte inputs (and the KECCAK256 opcode's other inputs under
  64 bytes, below), and 2^19 entries of 64 bytes (33,554,432 bytes) for the 32-byte inputs, long
  enough for a chain of hashes each over the one before that a block runs again in every
  transaction. One probe function per length loads the input as 3, 4 or 8 words. A hit compares
  the length and every word, never a tag (see section 4); a 32-byte entry carries no length, and
  a zero first hash word marks it empty.
- Only those three lengths borrow the memo. `KeccakMemo::hash` takes the memo's `RefCell`,
  dispatches on the length first, and borrows it in `hash_word` or `hash_short`, each out of
  line, so every other input goes straight to the sponge or the routine. Borrowing before the
  dispatch would cost every other input (witness nodes, codes and post-state nodes, most of a
  block's keccak calls) about 20 steps for the borrow and the frame a lookup needs. A memo
  already borrowed is skipped.
- The KECCAK256 opcode's inputs take `KeccakMemo::hash_opcode` (through
  `Crypto::keccak256_opcode` and its ZisK implementation): the 20-, 32- and 64-byte inputs go
  where `hash` sends them, and any other input of 1 to 63 bytes to `hash_opcode_short`, which
  keeps it in the 20- and 64-byte inputs' buckets, keyed by its length and every word, so a short
  entry never answers a 20- or 64-byte probe, nor theirs it. A block may hash the same short
  memory again and again in a loop. The empty input is the constant `KECCAK_EMPTY`. Only the
  opcode takes this path; witness nodes, codes and every other caller keep `hash`. An opcode
  input that never repeats pays the memo's miss.
- `keccak256_parts` hashes several slices where they lie, such as a transaction inside its trie
  leaf, with partial blocks in an 8-aligned stack buffer. It does not go through the memo.
- With `keccakf-cache`, the executor's keccak-f cache replaces the memo and catches a repeated
  permutation of any input length.

### SHA-256 and RIPEMD-160

- `sha256` of one buffer (the SHA256 precompile, the requests hash's outer hash, the KZG versioned
  hash) runs on the ZisK library's assembly `zkvm_sha256` (`ziskasm/zisklib/zkvm/sha256.zisk`,
  through bin/zisk's `guest_zkvmcall_sha256`). It sets up for about 5.5 K less a call than ziskos's
  Rust `zkvm_sha256`, but copies every block with a DMA operation where the Rust version compresses
  an 8-aligned block where it lies, so aligned messages of about 13 blocks or more cost more on it.
  A length split would change the hot caller's register allocation and cost more than it saves,
  so every one-buffer hash takes the routine.
- `sha256_parts` (each request's hash) pads and compresses over the raw SHA-256 compression syscall.
- `sha256_pair` hashes SSZ's two 64-byte siblings in place: two compressions from the initial state,
  the second over a constant padding block, with no buffer. The caller passes the constants
  (`parts::Sha256PairConstants::NEW`) by reference from its own struct: on ZisK, a constant's
  address costs an `auipc` and an `addi` whose price changes with where code and data land, while a
  pointer the caller holds is one load on every build.
- `ripemd160` is `zkvm_ripemd160` (software inside ziskos; ZisK has no RIPEMD-160 precompile).
  ziskos writes 12 zero bytes and then the digest, so the arm takes bytes 12 to 32.

### BLAKE2F (EIP-152)

`blake2b_round::compress` runs the rounds through ziskos's `syscall_blake2b_rounds_chain`, the call
zisklib's own `blake2b_compress` makes. Each run of up to ten rounds is one chain with constant
schedule indices, and its middle rounds pass the state to the next round without going through
memory, which ZisK 1.4.0 prices well below one round syscall a round. The host arm's
`host/blake2f.rs` is written from the spec's `crypto/blake2.py`, because none of the host-only
crates exposes F with a caller-chosen round count.

### MODEXP (EIP-198, EIP-7823)

`ZiskCrypto::modexp` ([`src/zisk.rs`](src/zisk.rs)) chooses a path by the modulus's significant
bytes:

- Any operand over 1,024 bytes, or `out` not as long as the modulus: `false` (EIP-7823). The limit
  also keeps ziskos inside its fcall limits.
- An all-zero modulus, or 1: zeros, without a syscall.
- 1 to 48 bytes, [`modexp384`](src/modexp384.rs): one `arith256_mod` (up to 32 bytes) or
  `arith384_mod` (33 to 48) per square or multiply, in place. Binary below 16 exponent bits, 2-bit
  windows up to 84, 4-bit windows from 85: for a random exponent of each length, the fewest
  products. Bases of 0 and 1 and exponents of 0 and 1 return at once, and the operands are read
  and written a word at a time.
- 49 to 1,024 bytes, [`modexp_long`](src/modexp_long.rs): 256-bit words, schoolbook products on
  `arith256` and `add256`, and each reduction by ziskos's division hint, checked. An odd modulus
  with an exponent of 16 bits or more takes Montgomery products instead (CIOS, zisklib's design
  for odd moduli reimplemented): no division per product, one to move the base to Montgomery
  form, and every syscall's parameter block preset once per call, so a word of a row costs a
  carry store and the two syscalls. A two-word modulus (49 to 64 bytes) takes the product written
  out, with no loop and with a square reading x's words where they lie: there the loops and
  per-row setup cost more than the syscalls. Shorter exponents keep the plain path, whose
  products need no setup. Every buffer lives in one 37,088-byte scratch, allocated on the first
  such call and kept for the run. `long_modexp` reaches the scratch's static through its address
  in a constant slot (`LONG_MODEXP_ADDRESS` in `src/zisk.rs`): formed in place, the address would
  be a pc-relative pair whose add ZisK prices by where the code sits
  ([docs/zisk-cost-model.md](../../docs/zisk-cost-model.md)).
- `out` is the caller's buffer, zeroed first, with the result right-aligned.

Nothing follows the two paths: within EIP-7823's bounds every modulus `modexp384` declines, above
48 significant bytes, is one `modexp_long` takes, so the guest does not link `zkvm_modexp`.

### secp256k1 recovery (ECRECOVER, senders, EIP-7702 authorities)

[`src/secp256k1.rs`](src/secp256k1.rs) computes `Q = u1·G + u2·R` with `u1 = −z/r` and `u2 = s/r`
mod n, on the raw secp256k1 add and double syscalls:

- The G part adds entries of two static tables, `[d]G` and `[d](2^128·G)` for d up to 2,048, at
  the signed radix-2^12 digits of u1's two 128-bit halves: 22 additions and no doublings of its own.
  `build.rs` generates the tables (262,272 bytes) with plain u64 arithmetic, and
  `every_table_entry_is_its_multiple` checks each entry against k256.
- The R part splits `u2 ≡ k1 + k2·λ (mod n)`, both halves below 2^128, and adds width-5 NAF digits
  of each over `R, 3R, …, 15R` and their images under `φ(x, y) = (β·x, y) = [λ](x, y)`.
- Both parts share one ladder: 127 doublings and 70 additions, where zisklib's 4-way Straus loop
  (one doubling chain shared by all four scalars) makes about 126 and 130.
- A `Schedule` says what each of the 129 positions adds: k1's and k2's R-table entries as one
  `u64` of two indexes into `naf_tables`' 32 points, and a bitmap of the positions with an R entry
  or one of u1's radix digits. The R tables are written without zeroing them first, and a negated
  y is `p − y` in complements (`negate_y`).
- `double_mul` writes the 129 positions out, one block each. From 128 to 120 a block doubles
  unless the sum is at infinity and adds through `add` and its flag. From 119 down the sum is
  finite, so a block is a doubling, one aligned load of both R entries, a branch when neither is
  due, and at the 10 radix positions u1's two G digits by constant index. A sum still at infinity
  at 120, or cancelled by an addition below it, goes on in `Ladder` (out of line and cold), which
  finishes that position's additions and visits only the positions the bitmap marks, jumping
  between them with `leading_zeros` and doubling through the gaps.
- `double_mul` takes the two G tables' addresses once a recovery, through
  `core::hint::black_box`, and its blocks read the tables through them. Formed at each radix
  position, each address would be a pc-relative pair whose second instruction is free only when
  the table's offset from it happens to be a multiple of 4,096, so any change to the code's size
  would move a recovery's cost. Only four instructions address the tables: two at entry and two
  in `Ladder`'s out-of-line path.
- Every path makes the same curve syscalls, with the same operands, in the same order as a plain
  position-by-position loop, which the tests keep as a reference. So the hints stream and the
  operation counts are those of that loop.
- Why: a position-by-position loop pays about 11 steps of bookkeeping at each of 127 positions,
  around about 198 curve operations, and even a loop that visits only the marked positions pays
  some at each (the infinity flag, the bitmap scan, the G digit counter, narrow loads). Entries
  are `u64` and digits `i64` because narrow loads cost several times an aligned 8-byte one
  ([`docs/zisk-cost-model.md`](../../docs/zisk-cost-model.md)). The written-out blocks add about
  75 KB to the ELF.
- R's y comes from zisklib's `lift_x_secp256k1_c` and `r⁻¹` from `inv_fn_secp256k1_c`, both checked
  inside ziskos. The GLV split is ziskos's hint, checked here (section 4).
- Rejected: r or s outside [1, n), a recovery id above 1, an r that is no x-coordinate, Q at
  infinity. A high s is accepted, as ECRECOVER allows; `evm::transaction` applies the low-s rule to
  transactions. The address is the last 20 bytes of keccak256(x ‖ y).

### secp256r1 (P256VERIFY, EIP-7951)

`zkvm_secp256r1_verify` as it is: the verdict is a successful status and `verified`. Every range and
curve check is ziskos's; the host arm uses the p256 crate.

### BN254 (EIP-196, EIP-197)

- ECADD runs on the ZisK library's assembly `zkvm_bn254_g1_add` (`ziskasm/zisklib/zkvm/bn254.zisk`,
  through bin/zisk's `guest_zkvmcall_bn254_g1_add`): the same checks (both coordinates below p, on
  the curve, (0, 0) at infinity) and no fcall, out of line. `src/bn254_g1.rs` keeps an
  alternative path with its tests, not linked: a word-wise decoder, both coordinates below p, and
  `y² = x³ + 3` in three `arith256_mod` products; then the curve add syscall for different x,
  double for equal points, infinity for opposite ones. ziskos's Rust `zkvm_bn254_g1_add` decodes
  byte by byte and checks the curve with more products than the addition itself costs.
- ECMUL runs on the ZisK library's assembly `zkvm_bn254_g1_mul` (`ziskasm/zisklib/zkvm/bn254.zisk`,
  through bin/zisk's `guest_zkvmcall_bn254_g1_mul`): the same checks (both coordinates below p, on
  the curve, (0, 0) at infinity), the scalar reduced modulo r, and no fcall, out of line. The
  unlinked path in `src/bn254_g1.rs` uses the same decoder, then zisklib's `scalar_mul_bn254_c`,
  given the whole 256-bit scalar. It reduces the scalar modulo r with one `arith256_mod` when the
  scalar is r or more, which gives the spec's unreduced product because G1 has prime order r. It
  answers scalars of 0, 1 and 2 directly; otherwise it runs double-and-add from the scalar's top
  bit, which it asks of its own `fcall_msb_pos_256` hint and checks (that bit must be set, and the
  loop's bits must recompose the scalar).
- ECPAIRING ([`src/bn254_pairing.rs`](src/bn254_pairing.rs)): every pair is decoded and checked
  first. An empty input pairs to `true`. One pair needs no pairing: e(P, Q) = 1 exactly when P or
  Q is at infinity, the pairing being non-degenerate on groups of prime order. Several pairs run
  one affine optimal-ate Miller loop over 6x + 2 in non-adjacent form, every finite pair at once,
  each line divided by y_P so it is sparse, closing with the lines to ψ(Q) and −ψ²(Q). Then one
  final exponentiation ([`src/bn254_final_exp.rs`](src/bn254_final_exp.rs)): the easy part with
  one Fp6 inverse, the hard part by the 2009 chain with three powers by x, each power squaring by
  Karabina's compressed squaring (squares kept in a compressed form that holds only in the
  cyclotomic subgroup, decompressed with one inverse where a product needs them). A final
  exponentiation asks 70 inverse hints.
- G2 membership ([`src/bn254_g2.rs`](src/bn254_g2.rs)) is
  `[x+1]Q + ψ([x]Q) + ψ²([x]Q) = ψ³([2x]Q)` (ePrint 2022/348): one 63-bit scalar multiplication,
  where `[r]Q = O` takes a 254-bit one.
- Everything runs in place on ZisK's Fp2 add, sub and mul, each of which overwrites its first
  operand. ziskos's pairing copies both operands into a parameter block and back and returns every
  Fp12 by value, which costs more than the operations.

### BLS12-381 (EIP-2537)

| Precompile | ZisK path |
|---|---|
| G1ADD | the ZisK library's assembly `zkvm_bls12_g1_add` after `bls_encoding::pack` |
| G1MSM | the ZisK library's assembly `zkvm_bls12_g1_msm`, each pair packed |
| G2ADD | `bls12_twist::add_points` |
| G2MSM | `bls12_g2_msm::msm` |
| PAIRING_CHECK | `bls12_pairing::pairing_check` |
| MAP_FP_TO_G1 | `bls12_g1::map_fp_to_g1` |
| MAP_FP2_TO_G2 | `bls12_twist::map_fp2_to_g2` |

- Encoding: a field element is 64 bytes big-endian. `pack` drops the 16 leading bytes, rejecting
  any that is not zero, and the ZisK library's routines check the remaining 48 against p on the
  two G1 paths. Our own paths decode with `bls12_pairing::element`, or G2MSM's own `decode`
  ([`src/bls12_g2_msm.rs`](src/bls12_g2_msm.rs)), both of which check all 64.
- [`bls12_381_tower.rs`](src/bls12_381_tower.rs) is the in-place Fp12 tower and final
  exponentiation. The hard part raises to 3λ (ePrint 2020/875): the result is the pairing value
  cubed, and 3 is coprime to r, so it is 1 exactly when the value is. A final exponentiation asks 31
  inverse hints.
- PAIRING_CHECK: G1 points are checked on the curve (ziskos's `is_on_curve_bls12_381_c`) and in G1
  by σ(P) = [−x²]P; G2 points on the twist. One pair takes the non-degeneracy shortcut. Several run
  one affine Miller loop over |x|, all finite pairs at once, then conjugate (x is negative). The G2
  test ψ(Q) = [x]Q is folded into the loop: the loop's T ends as [|x|]Q, so a finite pair's test is a
  comparison; a G2 point whose G1 partner is at infinity runs the same steps without lines.
- G2ADD: no subgroup check, as the EIP says; complete addition (chord, tangent, or infinity).
- G2MSM: every point checked canonical, on the twist and in G2 (infinity skipped before any check).
  GLS turns each 255-bit scalar into four 64-bit digits over `(−ψ)^j(Q)`, so all terms share one run
  of 64 doublings: Straus's method (every term's width-4 NAF digits on that one doubling chain)
  for 1 to 9 pairs, Pippenger's bucket method (signed buckets per window) from 10. Pairs go
  through in chunks of 512, so one 625,956-byte scratch serves any call.
- The maps are RFC 9380's: the simplified SWU map to an isogenous curve (11-isogeny for G1 with
  Z = 11; 3-isogeny for G2 with Z = −(2 + u)), the isogeny, then cofactor clearing (G1 by
  h_eff = 1 − x on the curve syscalls; G2 by the ψ-based formula), all complete because the point
  need not be in the subgroup yet. One square-root hint serves both SWU branches.

### KZG point evaluation (EIP-4844)

[`src/kzg.rs`](src/kzg.rs) parses in the spec's order, C, z, y, π, and any failure is `false`,
which `evm::precompiles` turns into the precompile's error.

- C and π: zisklib's `decompress_bls12_381_c` (the compression bit set; `0xc0` then 47 zero bytes as
  the only infinity encoding; x below p; a checked square root for y; its sign bit), then
  `bls12_pairing::in_g1` for a finite point. Together they are the spec's `validate_kzg_g1`.
- z and y: 32 bytes big-endian, below r (`bytes_to_bls_field`).
- The spec's `e(C − [y]G1, −G2)·e(π, [τ]G2 − [z]G2) = 1` is rearranged by bilinearity to
  `e(C − [y]G1 + [z]π, −G2)·e(π, [τ]G2) = 1`. Both G2 points are now constants, so every Miller-loop
  line's slope and offset is a constant. [`kzg_lines.rs`](src/kzg_lines.rs) holds the 68 lines of
  each point (26,112 bytes), and the loop evaluates them at the G1 point alone.
  `the_tables_are_the_spec_points_lines` re-derives both tables from the spec's points on every run.
- The G1 side is two scalar multiplications and two additions on zisklib's
  `scalar_mul_bls12_381_c` and `add_bls12_381_c`.
- With one G1 point at infinity, the equation holds exactly when the other is at infinity too
  (non-degeneracy, both G2 points finite), so the loop runs only for two finite points.

### What ZisK shaped

ziskos's `zkvm_*` accelerators are used as they are wherever their glue (copies, byte-wise codecs,
rebuilt parameter blocks, allocation) costs little next to their syscalls; where it costs more, this
crate issues the syscalls itself, as the sections above describe. Each such path is held to the same
bar: differentials against a reference crate, lying-hint tests, and the `crypto-test` vectors under
ziskemu.

Design decisions and their trade-offs:

- Hints only where checking is much cheaper than computing: an inverse costs one product to check,
  a square root one square, a division one product, the GLV split one multiply-add.
- Inverses one at a time, not batched: a hint plus one check costs less than a batched inverse's
  three products. Fp6 products are schoolbook: on ZisK an Fp2 addition is a syscall like a
  product, so Karatsuba's method (fewer products for more additions: 6 products and 15 additions)
  loses to schoolbook's 9 products and 8 additions.
- A failed hint check halts rather than recomputing: only a dishonest prover gets there.
- Fixed scratch buffers: the guest's heap never frees, so per-call buffers would pile up. The long
  MODEXP path and G2MSM keep one buffer for the run, allocated on first use, so a block that never
  calls them pays nothing.
- Static tables (secp256k1's 262 KB, KZG's 26 KB) trade per-call work for a larger ROM image,
  which costs every run a little.
- The larger precompile entry points are `#[inline(never)]`: inlined into
  `evm::precompiles::run`, they reshape its frame and dispatch, and every precompile call pays.

## 4. Invariants and soundness

### Two kinds of hint

- **fcalls** (free-input calls) run inside the guest's execution. The executor answers, and nothing
  proves the answer. Every fcall answer this crate uses is checked before use (below). ziskemu
  always answers honestly, so no fixture can catch a guest that trusts one; every check is tested
  on the host with a model that lies.
- **The hints stream** feeds precomputed precompile results to the prover. The precompile circuits
  constrain each result, so a wrong one fails the proof rather than changing an output. ziskos's
  built-in hints cover its own `zkvm_*` functions; where this crate issues syscalls directly
  instead, or runs the ZisK library's assembly routines through `bin/zisk`'s thunks (ECADD, ECMUL,
  G1ADD, G1MSM), a hints-stream producer must emit those results itself, in call order. Here that
  means `arith256` and `add256` (long MODEXP), `arith384_mod` (MODEXP's 33 to 48-byte moduli,
  BLS12-381 field arithmetic, the BLS12-381 routines' curve checks), the secp256k1 add and double,
  and the BN254 and BLS12-381 curve and Fp2 operations, the routines' included. The keccak256
  and SHA-256 routines run only keccak-f, SHA-256 compressions and DMA, which the ROM computes,
  so they add nothing to the stream. The guest-wide list, with the words each call reads, is in
  [`docs/hints.md`](../../docs/hints.md) ("What a hints-stream producer must emit"), which is the
  source of truth.

The rule for a failed fcall check: discard the answer and compute without it, or halt through the
panic hook before `write_output`. A failed check never becomes an EVM outcome or
`successful_validation = false`, since either would let a prover choose the block's verdict.

### Hints this crate checks

**`fcall_bigint_div`** (wrapper `guest_zisk_bigint_div`), MODEXP's long path: one call for the
base when it has n words or more and is at least N, then one per square or multiply, always,
including each power of the window table. On the Montgomery path (an odd modulus and an
exponent of 16 bits or more) the products ask none: after the base's, one more call moves it to
Montgomery form (B·R mod N, with B·R a 2n-word buffer). `Divider::reduce`
([`src/modexp_long.rs`](src/modexp_long.rs)) skips the hint only for a value shorter than N or
of N's length and below it, and every product it is given is a 2n-word buffer, so only the base's
reduction can skip.

- Asked: q and r with t = q·N + r.
- Checked (`division_holds`): the reported lengths fit their buffers, whose unwritten limbs are
  zeroed first; r < N; and q·N + r = t, computed in full with no carry out.
- A dishonest answer cannot change the result: r < N and t = q·N + r determine q and r uniquely
  (the uniqueness of Euclidean division), so any answer that passes is the true division. One that
  fails halts.
- An honest answer always passes: N has no leading zero bytes, so N ≥ 2^(256·(n−1)) for its n
  words, and q fits the `len(t) + 1 − n` words reserved for it (`Divider::reduce`).
- Tests: `a_wrong_hint_halts`, `the_division_check_accepts_only_the_true_division`.

**`fcall_secp256k1_glv_decompose`** (wrapper `guest_zisk_secp256k1_glv_hint`), once per recovery.

- Asked: magnitudes k1, k2 and two signs with ±k1 ± k2·λ ≡ u2 (mod n).
- Checked (`checked_split`, [`src/secp256k1.rs`](src/secp256k1.rs)): each magnitude below
  2^128 (its two top limbs zero), each sign 0 or 1, and (−1)^s1·k1 + (−1)^s2·k2·λ ≡ u2 (mod n) by
  one `arith256_mod`.
- A dishonest answer cannot change the key: R lies in the curve's group of prime order n, where
  φ = [λ], so any passing split sums to [k1]R + [k2]φ(R) = [u2]R, and the ladder's additions are
  complete (`add` and `add_finite`). One that fails halts.
- An honest answer always passes: the producer splits u2 by Babai rounding (u2's coordinates in a
  fixed short lattice basis, rounded to the nearest integers), which bounds both halves below
  2^128; `the_producers_basis_bounds_both_halves_below_2_128` checks the integers.
- Tests: `a_lying_glv_hint_halts` (either half at 2^128, a sign of 2, k2 off by one bit, k1's sign
  flipped), `any_split_that_passes_gives_the_same_point`,
  `the_hinted_split_recombines_and_agrees_with_libsecp256k1s`.

**`fcall_bn254_fp2_inv`** and **`fcall_bls12_381_fp2_inv`** (wrappers
`guest_zisk_bn254_fp2_inverse` and `guest_zisk_bls12_381_fp2_inverse`): every inverse in the BN254
pairing and G2 test, and in every BLS12-381 path of ours. An Fp inverse is the Fp2 inverse of
(a, 0) (`inverse` in `src/bls12_g1.rs`).

- Checked (`inverse`, in [`src/bn254_final_exp.rs`](src/bn254_final_exp.rs) and
  [`src/bls12_381_tower.rs`](src/bls12_381_tower.rs)): a·a⁻¹ = 1, compared on the Fp2 product's
  canonical output.
- A dishonest answer cannot change a result: a field element has one inverse. A non-canonical
  encoding of it is the same element, and it is only ever used as an operand, which the operations
  accept in any form. Anything else halts.
- An honest answer passes exactly when a ≠ 0, and no call site asks for 0. Some test for zero first
  and take another branch: `double_point` and `add_point` return "not in G2" (`src/bn254_g2.rs`),
  `tangent` and `chord` return `None` (`src/bls12_pairing.rs`), and the Fp6 norm, the
  decompression of Karabina's compressed squares, the SWU denominator and the isogeny
  denominators each check for zero. In the rest, zero cannot occur for checked points: y_P ≠ 0 for
  a finite point of G1, since a group of odd order has no point of order 2, and the BN254 Miller
  loop's slope denominators are nonzero for points of G2 (argued in `src/bn254_pairing.rs`'s
  module documentation).
- Tests: `a_wrong_inverse_halts` in both towers; `no_point_of_the_twist_meets_a_zero_denominator`,
  `a_zero_denominator_is_declined` (BN254 G2).

**`fcall_bls12_381_fp_sqrt`** and **`fcall_bls12_381_fp2_sqrt`** (wrappers
`guest_zisk_bls12_381_fp_sqrt` and `guest_zisk_bls12_381_fp2_sqrt`): the SWU step of MAP_FP_TO_G1
and MAP_FP2_TO_G2, once per call.

- Asked: a flag and a root, either 1 and √a, or 0 and √(2a) in Fp (√(a·ξ) in Fp2).
- Checked (`square_root`, in [`src/bls12_g1.rs`](src/bls12_g1.rs) and
  [`src/bls12_twist.rs`](src/bls12_twist.rs)): the root is canonical, every part below p, so
  the sign test reads its true parity and the output stays canonical; then root² = a with flag 1,
  or root² = 2a (a·ξ) with flag 0. Any other flag halts.
- A dishonest answer cannot change the point. A passing "square" answer is one of a's two roots, and
  the map then sets y's sign from u's (sgn0), so either root gives the same y. A passing "not a
  square" answer proves a is not a square, since 2 is not a square in Fp (p ≡ 3 mod 8), ξ is not
  one in Fp2, and a ≠ 0. So the branch taken is the spec's.
- An honest answer always passes: a = g(x) is never 0, since a root of g would be a point of order
  2 on the isogenous curve, whose group order is odd; and exactly one of a and 2a (a·ξ) is a square.
- One hint serves both SWU branches: √g(x2) = u³·r·√(Z³/2) (√(Z³/ξ) in Fp2), a constant.
- Tests: `a_lying_root_hint_halts` in `bls12_g1` and `bls12_twist`.

**The keccak-f cache fcalls** (feature `keccakf-cache`, off by default): the executor's answer is
only an index into a table the guest keeps. The cached output is used only when that entry exists,
was written in this run, and holds an input state equal word for word; anything else is a miss and
the permutation is computed. A wrong answer is discarded, never halted on. Tests:
`keccakf_cache_wrong_stored_state_is_computed`, `keccakf_cache_out_of_range_index_is_computed`,
`keccakf_cache_unwritten_entry_is_computed`, `keccakf_cache_overwritten_entry_is_computed`.

The keccak memo is not a hint, but it is keyed on prover-chosen bytes (storage keys, CREATE2 salts),
so a hit compares the stored length and every word of the input. A crafted bucket collision only
evicts an entry and costs one recomputation; `keccak_memo_compares_every_byte_not_a_tag` and
`keccak_memo_collision_misses_and_evicts` pin it. A 32-byte entry, which has no length, hits only
with a non-zero first hash word, so an empty one never answers the zero input
(`keccak_memo_zero_word_input_is_not_an_empty_entry`). A memo another caller holds is neither read
nor written (`keccak_memo_borrowed_elsewhere_is_skipped`), and a length the memo does not hold
reaches the computation unchanged (`keccak_memo_passes_other_lengths_through`). The opcode's short
inputs hit after their first hash at every length the path takes
(`keccak_memo_short_inputs_hit_after_their_first_hash`), keep their length in the key against the
20- and 64-byte probes (`keccak_memo_short_inputs_keep_the_length_in_the_key`), compare every byte
(`keccak_memo_short_inputs_compare_every_byte`) and skip a borrowed memo
(`keccak_memo_short_inputs_skip_a_borrowed_memo`), and the opcode's path shares the memos
(`keccak_memo_opcode_path_shares_the_memos_and_adds_short_inputs`).

### Hints checked inside ziskos

These are used as they are, and whatever fcalls they make, ziskos checks with `assert!`, which the
halting hook turns into a halt: `lift_x_secp256k1_c` and `inv_fn_secp256k1_c` (secp256k1);
`decompress_bls12_381_c`, `scalar_mul_bls12_381_c`, `add_bls12_381_c` (KZG);
`is_on_curve_bls12_381_c`, `is_on_curve_twist_bn254_c`; and the accelerators `zkvm_ripemd160`
and `zkvm_secp256r1_verify`. The assembly routines in the ZisK library behind
ECADD and ECMUL (`ziskasm/zisklib/zkvm/bn254.zisk`) and G1ADD and G1MSM
(`ziskasm/zisklib/zkvm/bls12_381.zisk`) make no fcall: they run on the curve syscalls and check
each point's field and curve membership themselves, and G1MSM's subgroup membership too. Nor do
the routines behind SHA-256 and keccak256 from 192 bytes (`ziskasm/zisklib/zkvm/sha256.zisk` and
`keccak.zisk`): at ZisK 1.4.0-alpha neither reaches an fcall, a halt or `end`.
`lift_x_secp256k1_c` answers "no root" only with a certificate it checks, so a valid signature
cannot be refused.

### What a failed check does

Each check calls a `#[cold]` `halt()` that panics with a message naming the hint.
`bin/zisk/src/main.rs` installs a panic hook that halts the machine, because ZisK's default
panic path does not halt reliably and the exit code is not part of the proof. The run ends with no
output, so there is nothing to prove. The `panic-test` guest checks that hook under ziskemu.
[`docs/memory-and-errors.md`](../../docs/memory-and-errors.md) covers halts and the panic policy.

### Raw syscall preconditions

The raw curve syscalls are proven only on their domain: finite points with canonical coordinates,
and for an addition, two points with different x. Each call site enforces it, and the host models of
these operations assert it, so a host test fails where ziskemu would compute garbage:

- `sum_of_finite` in [`src/bn254_g1.rs`](src/bn254_g1.rs) (the unlinked ECADD path): add for
  different x, double for equal points (y ≠ 0, the group's order being odd), infinity for
  opposite ones.
- secp256k1's `add` ([`src/secp256k1.rs`](src/secp256k1.rs)): the same, with the accumulator's
  infinity flag kept apart from the point. The written-out positions of the ladder, where the sum
  is known to be finite, add through `add_finite` instead: it adds for different x and doubles
  for equal points, and for opposite ones it returns false without a syscall, and the ladder goes
  on through `add` with the flag set.
- BLS12-381 G1 membership's `times_abs_x` ([`src/bls12_pairing.rs`](src/bls12_pairing.rs))
  returns "not in G1" where T = ±P would reach an addition, which only a point outside G1 does.
- BLS12-381's map to G1 adds through `sum` ([`src/bls12_g1.rs`](src/bls12_g1.rs)), complete
  in the same way, and KZG adds through zisklib's `add_bls12_381_c`, which doubles equal points and
  returns infinity for opposite ones.
- The affine twist steps run on Fp2 operations, not on curve syscalls. Their one precondition, a
  nonzero slope denominator, is covered under the inverse hints above.
- `arith256_mod` and `arith384_mod` refuse a zero modulus: a zero modulus is answered before any call
  (`modexp` in [`src/modexp384.rs`](src/modexp384.rs)).
- The BLAKE2b round takes a schedule index of 0 to 9. ziskos's chain writes every index as a
  constant below 10, so none is computed at run time. ziskemu reduces a larger index modulo 10
  while the circuit proves only 0 to 9, so the emulator could not catch an index bug; the host
  model's `run` ([`src/blake2b_round.rs`](src/blake2b_round.rs)) runs the same schedule and
  asserts the index is below 10.
- In-place operations write over an operand they read. Every implementation reads all operands
  before it writes (`src/modexp384.rs`, at `power_by_bits`, cites ziskemu, the assembly emulator
  and the proof's memory trace).

### Curve and subgroup checks against the EIPs

| Operation | Field | Curve | Subgroup |
|---|---|---|---|
| ECADD, ECMUL, ECPAIRING's G1 | below p | y² = x³ + 3 | none needed (cofactor 1) |
| ECPAIRING's G2 | each part below p | the twist | `bn254_g2::in_g2` |
| G1ADD, G2ADD | all 64 bytes below p | yes | none (EIP-2537) |
| G1MSM | below p | yes | yes, in the ZisK library routine |
| G2MSM | below p | the twist | ψ(Q) = [x]Q |
| PAIRING_CHECK | below p | both | σ(P) = [−x²]P, ψ(Q) = [x]Q |
| MAP_FP_TO_G1, MAP_FP2_TO_G2 | input below p | by construction | output cofactor-cleared |
| KZG C and π | x below p, compressed | checked root | σ(P) = [−x²]P |
| KZG z and y | below r | none | none |

- The point at infinity is all zero bytes (BN254, BLS12-381) or `0xc0` and 47 zero bytes (KZG).
- In both pairing checks, every point is checked, and any invalid one fails the whole call, whether
  or not its pair would be skipped for a point at infinity. Every failure is the same `None`, so the
  order the checks run in does not show.
- Empty inputs: ECPAIRING pairs to `true` (EIP-197); PAIRING_CHECK, G1MSM and G2MSM fail (EIP-2537
  requires at least one pair).
- The one-pair shortcut answers only after both points pass every check above; the
  non-degeneracy argument needs them in G1 and G2. Its fast path, all 192 or 384 bytes zero, is the
  pair (O, O), which needs no check.
- Scalars are taken whole, never reduced before the call (ECMUL, both MSMs). G2MSM reduces modulo r
  internally, which is the same product because every point was checked in G2.
- The fast membership tests are exact, not probabilistic. Each module's documentation proves it,
  and tests check the numbers the proof uses in exact integers:
  `the_test_accepts_exactly_g2_by_its_numbers` (BN254), `the_g1_test_is_exact_by_its_numbers` and
  `the_g2_test_is_exact_by_its_numbers` (BLS12-381). Differentials against `[r]Q = O` on points of
  every small order dividing the cofactors back them: `membership_matches_the_order_check` (both
  curves), `g1_membership_matches_the_order_check`, `points_outside_g2_are_rejected` (G2MSM),
  `a_twist_point_outside_g2_fails_the_call` (ECPAIRING).

### Canonical encodings

- Inputs are never reduced to make them fit. A field element at or above p is rejected (BN254's
  `below_p`, BLS12-381's `element` with its 16 leading bytes, `pack`), and KZG's z and y at or above
  r. For BN254's G1, the `crypto-test` vectors include coordinates equal to p and coordinates
  lifted by p, which reduce to a valid point and must still be rejected.
- Every encoded output is canonical: the field and curve operations return canonical limbs, and
  the encoders write them as they are, with infinity as all zeros.
- Equality checks compare canonical values: an operation's output against another's (the inverse
  check, the ψ and σ tests, the curve equations).

### cfg arms

- The ZisK cfg, `all(target_os = "zkvm", target_vendor = "zisk")`, gates `ZiskCrypto` and every
  `syscall` block. The host models live under `cfg(all(test, not(<ZisK cfg>)))`, so the two never
  meet in one build.
- The ZisK-arm modules compile on the host under `cfg(test)`, where the models compute what the ZisK
  operations compute (through blst, arkworks or the host arm), count operations, and lie on demand.
  Tests assert the operation and hint counts, such as `a_pairing_check_counts_its_operations`.
- `src/zisk.rs` compiles only for ZisK. [`tests/zisk_vector_coverage.rs`](tests/zisk_vector_coverage.rs)
  checks that the `crypto-test` vector set reaches every method of `ZiskCrypto` and a list of named
  branches beyond them: every input check before ziskos is called, the routes inside the arm (the
  long MODEXP path's Montgomery products, written out for two words and in loops, and its hinted
  divisions; SHA-256's three padding tails), and a failing verdict of each verifier. It classifies
  a call by its bytes and the host's output, never by its label, so a vector cannot count for a
  branch it does not take.
- The host-only crates are declared only for non-zkVM targets in `Cargo.toml`, so no feature
  combination can link one into the ZisK ELF.

### Memory and panics

- Per run: the keccak memos, 35,258,368 bytes, at `ZiskCrypto::new`; the G2MSM scratch (625,956
  bytes) and the long MODEXP scratch (37,088 bytes) on first use, kept until the run ends.
- Per call: G1MSM's packed pairs, and each pairing check's list of finite pairs. The heap never
  frees, so these stay allocated; [`docs/memory-and-errors.md`](../../docs/memory-and-errors.md)
  has the heap bounds.
- The caches and scratches sit behind `RefCell`s taken with `try_borrow_mut`. A nested call computes
  without the cache, or with a fresh scratch, instead of panicking.
- No input reaches a panic. The only panics are the halts of failed hint checks.

### Tests that pin each family

`tests/vectors.rs` runs the host arm over 17 published vector files (`tests/data/*.tsv`: EEST,
go-ethereum's vectors as nimbus-eth1 collects them, EIP-152's, hand-built edges), whose expected
outputs the execution spec computed; the spec's precompiles give the same outputs at
`tests-zkevm@v21.0.7`. The `crypto-test` ELF must match the host arm on every call. The ZisK arm's algorithms are pinned in host tests:

- keccak256, against tiny-keccak:
  `keccak256_equals_the_one_shot_hash_at_every_length_and_alignment`,
  `keccak_sponges_agree_with_the_host_arm_on_random_inputs`.
- SHA-256, against sha2: `parts_equal_the_one_shot_hash_at_every_length_and_split`,
  `a_pair_hashes_as_its_64_bytes`.
- BLAKE2F, against the spec-derived host code and EIP-152's vectors: `eip152_vectors`,
  `both_arms_agree_on_random_inputs`, `both_arms_agree_around_every_group_of_ten`.
- MODEXP up to 48 bytes, against the host's big integers:
  `both_arms_agree_on_random_operands_around_every_boundary`,
  `every_window_width_matches_the_host_arm_around_its_bit_lengths`.
- MODEXP long path, the same reference: `random_operands_match_the_host_arm`,
  `edge_cases_match_the_host_arm`, `products_and_squares_match_the_host`; its Montgomery path
  forced on and off against each other and the host, reaching every ending of a product
  (`the_montgomery_path_matches_the_plain_path_and_the_host`), the written-out two-word product
  against the general one (`the_written_out_product_matches_the_general_one`), and its inverse
  (`the_negated_inverse_is_minus_the_inverse_mod_2_256`).
- secp256k1, against k256: `random_recoveries_match_the_host_arm`,
  `edge_scalars_and_ids_match_the_host_arm`, `a_high_s_recovers_a_key_on_both_arms`. The ladder
  against a plain position-by-position loop, by their traced syscall sequences:
  `the_scheduled_ladder_makes_the_reference_ladders_syscalls` (edge and random scalars, splits and
  points), `sums_through_infinity_give_the_reference_ladders_syscalls` (each sum cancelled at its
  intended addition, in the flagged top blocks and inside the chain),
  `a_single_top_addition_at_every_position_gives_the_reference_ladders_syscalls`,
  `a_sum_cancelled_inside_the_chain_resumes_with_the_rest_of_its_position` and
  `a_position_with_every_addition_gives_the_sum`.
- BN254 add and mul's unlinked paths, against arkworks: `add_matches_the_host_arm`,
  `mul_matches_the_host_arm`. The ZisK library routines behind ECADD, ECMUL, G1ADD and G1MSM
  have no host test; the `crypto-test` ELF checks them against the host arm's outputs.
- BN254 pairing, against arkworks: `the_reduced_pairing_matches_arkworks`,
  `checks_match_the_host_arm`, `the_final_exponentiation_matches_the_exact_power`.
- BLS12-381 tower and pairing, against blst: `the_tower_operations_match_blst`,
  `powers_by_x_match_blst`, `the_check_matches_blst`, `edge_inputs_match_blst`.
- G2ADD and both maps, against blst: `addition_matches_blst`, `the_map_matches_blst`,
  `clearing_the_cofactor_multiplies_by_h_eff`, `times_h_eff_multiplies_by_h_eff`.
- G2MSM, against the host arm (blst): `msm_matches_the_host_arm`, `random_calls_match_the_host_arm`.
- KZG, against c-kzg: `verification_matches_c_kzg`, `edge_inputs_match_c_kzg`,
  `the_rearranged_equation_is_the_spec_one`.

## 5. References

- EIPs: 152 (BLAKE2F), 196 (ECADD, ECMUL), 197 (ECPAIRING), 198 (MODEXP), 2537 (BLS12-381), 4844
  (point evaluation), 7702 (authorizations), 7823 (MODEXP bounds), 7951 (P256VERIFY).
- Execution specs at `tests-zkevm@v21.0.7`:
  `src/ethereum/forks/amsterdam/vm/precompiled_contracts/` (`ecrecover.py`, `sha256.py`,
  `ripemd160.py`, `modexp.py`, `alt_bn128.py` with `bytes_to_g1`, `bytes_to_g2` and
  `alt_bn128_pairing_check`, `blake2f.py`, `point_evaluation.py`, `bls12_381/`, `p256verify.py`)
  and `src/ethereum/crypto/` (`bls12_381.py` with `bytes_to_field_element`, `bytes_to_fq2`,
  `bytes_to_g1` and `bytes_to_g2`; `kzg.py` with `verify_kzg_proof`,
  `validate_kzg_g1` and `bytes_to_bls_field`; `blake2.py`; `elliptic_curve.py` with
  `secp256k1_recover`).
- RFC 9380, Hashing to Elliptic Curves (simplified SWU, the isogeny maps of appendix E, sgn0,
  h_eff); RFC 7693, BLAKE2.
- Papers: ePrint 2022/348, "Fast subgroup membership testings for G1, G2 and GT on pairing-friendly
  curves" (BN254's G2 test); ePrint 2020/875, "Efficient final exponentiation via cyclotomic
  structure for pairings over families of elliptic curves" (BLS12-381's hard part); "On the final
  exponentiation for calculating pairings on ordinary elliptic curves" (2009, BN254's hard part);
  "Squaring in cyclotomic subgroups" (2010, Karabina's compressed squaring).
- ZisK: [github.com/0xPolygonHermez/zisk](https://github.com/0xPolygonHermez/zisk) at tag
  `v1.4.0-alpha` (ziskos's syscalls, fcalls and zkvm_* accelerators; the ZisK library's assembly
  routines under `ziskasm/zisklib/zkvm/`); eth-act's
  [`zkvm-standards`](https://github.com/eth-act/zkvm-standards) (`zkvm-interface`).
- Code outside the crate: `bin/zisk/src/main.rs` (the `guest_zisk_*` wrappers, the `crypto-test`
  guest, the halting panic hook), `crates/evm/src/precompiles.rs` (gas and call-level checks).
- Other pages: [`docs/README.md`](../../docs/README.md), [`docs/data-flow.md`](../../docs/data-flow.md),
  [`docs/hints.md`](../../docs/hints.md), [`docs/zisk-cost-model.md`](../../docs/zisk-cost-model.md),
  [`docs/memory-and-errors.md`](../../docs/memory-and-errors.md), [`../evm/README.md`](../evm/README.md),
  [`../../bin/zisk/README.md`](../../bin/zisk/README.md).
