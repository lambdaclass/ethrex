# bin/zisk

The ZisK guest binary. It holds ziskos's entry point, the input and output calls, and the panic
hook that halts the machine. It also holds the global allocator and the C symbols through which
the library crates call into ziskos. It is the only crate that links `ziskos`, and it is its own
Cargo workspace, so ZisK's dependency tree never enters the library workspace's lockfile or the
host build.

## Overview

`main` (`src/main.rs`) does four things in order:

1. `install_halting_panic_hook`: any later panic halts the machine with no output.
2. `read_input`: reads the input through the zkvm-standards IO call that ziskos exports. There is
   no copy: the bytes stay 8-aligned in the read-only input region.
3. `run`: `stateless::run(input, &crypto::ZiskCrypto::new())`.
4. `write_output`: writes the 43 bytes, once.

Around it, the file defines:

| Item | What it is |
|---|---|
| `mod heap` | the global allocator: ziskos's bump heap with a mark and a release |
| `halt` | `.word 0xFFFFFFFF`, which ZisK's transpiler turns into its halt |
| `mod guest_symbols` | the `guest_zisk_*` C symbols and the `guest_zkvmcall_*` thunks |
| test modes | features that replace `run` with a single-purpose guest (below) |

The library crates never name ziskos. Under the ZisK cfg they declare C symbols, and this crate
provides them at link time. Some are ziskos's own exports: the `zkvm_*` accelerators, raw
syscalls and zisklib's checked helpers. Others are the `guest_zisk_*` wrappers and
`guest_zkvmcall_*` thunks defined here. A missing symbol fails the link, so nothing falls back
silently.

The `guest_zisk_*` symbols:

| Symbol | Wraps | Used by |
|---|---|---|
| `guest_zisk_jump_dest` | `ziskos_jump_dest!`, refused on misaligned buffers | `evm::code` |
| `guest_zisk_bigint_div` | the `fcall_bigint_div` hint | `crypto::modexp_long` |
| `guest_zisk_bn254_fp2_inverse` | the `fcall_bn254_fp2_inv` hint | `crypto::bn254_final_exp` |
| `guest_zisk_bls12_381_fp2_inverse` | the `fcall_bls12_381_fp2_inv` hint | `crypto::bls12_381_tower` |
| `guest_zisk_bls12_381_fp_sqrt` | the `fcall_bls12_381_fp_sqrt` hint (*) | `crypto::bls12_g1` |
| `guest_zisk_bls12_381_fp2_sqrt` | the `fcall_bls12_381_fp2_sqrt` hint (*) | `crypto::bls12_twist` |
| `guest_zisk_secp256k1_glv_hint` | the `fcall_secp256k1_glv_decompose` hint | `crypto::secp256k1` |
| `guest_zisk_blake2b_rounds_chain` | `syscall_blake2b_rounds_chain` | `crypto::blake2b_round` |
| `guest_zisk_keccakf_cache_{set,get}_index` | the keccak-f cache hints | `crypto::keccakf_cache` |
| `guest_zisk_profile_{start,end,switch}` | profile tags | `crypto::profile` |

(*) The two square-root wrappers pass ziskos a copy of the operand padded to the 8 or 16 words
it reads.

The keccak-f cache symbols exist only with the `keccakf-cache` feature, and the profile symbols
only with `profiling`.

Every hint wrapper returns ziskos's answer unchecked, and the caller checks it before use.
[docs/hints.md](../../docs/hints.md) says what each hint answers and how it is checked.

The `guest_zkvmcall_*` thunks call ZisK 1.4.0's library assembly routines directly, rather than
ziskos's Rust exports of the same names. Each thunk is a naked `csrs` of the routine's zkvmcall
id followed by a `ret`. The transpiler turns the `csrs` into a tail jump into the routine, which
returns to the caller. All of them serve `crypto::zisk`:

- `guest_zkvmcall_bn254_g1_add` and `_mul` serve ECADD and ECMUL.
- `guest_zkvmcall_bls12_g1_add` and `_msm` serve G1ADD and G1MSM.
- `guest_zkvmcall_keccak256` serves keccak256 of 192 bytes or more.
- `guest_zkvmcall_sha256` serves every one-buffer SHA-256: the SHA256 precompile, the requests
  hash and the KZG versioned hash.

None of these routines asks for an fcall. The library's routines that end the run normally after
a failed hint check are not used: a failed check must halt, because only a halt makes a run
unprovable ([crates/crypto/README.md](../../crates/crypto/README.md)).

## Build

Building and running the ELF needs Linux x86-64 and ZisK `v1.4.0-alpha` with its Rust toolchain
`zisk-4.1.0`
([installation guide](https://0xpolygonhermez.github.io/zisk/getting_started/installation.html)):

```bash
curl -fsSL https://raw.githubusercontent.com/0xPolygonHermez/zisk/v1.4.0-alpha/ziskup/ziskup -o ziskup
bash ziskup -v 1.4.0-alpha --nokey --cpu -y   # use --provingkey to prove
export PATH="$HOME/.zisk/bin:$PATH"
cargo-zisk toolchain install --toolchain-version zisk-4.1.0
```

Build the release ELF. From ethrex's root, copy the workspace to a fixed path and build there:

```bash
B=/tmp/ethrex-guest-zisk-build
rsync -a --delete --exclude target/ crates/guest-program-v2/ "$B/"
cd "$B/bin/zisk"
RUSTFLAGS="-C target-feature=+unaligned-scalar-mem -C llvm-args=-enable-tail-merge=false \
  --remap-path-prefix=$B=/ethrex-guest \
  --remap-path-prefix=$(cd "${CARGO_HOME:-$HOME/.cargo}" && pwd -P)=/cargo \
  --remap-path-prefix=$(cd "${RUSTUP_HOME:-$HOME/.rustup}" && pwd -P)=/rustup" \
  cargo-zisk build --release
# ELF: target/elf/riscv64ima-zisk-zkvm-elf/release/guest-zisk
```

The first two flags are part of the intended build:

- `+unaligned-scalar-mem` lets a word load from a byte slice compile to one load.
- `-enable-tail-merge=false` keeps LLVM from folding the identical tails of the interpreter's
  opcode arms into shared blocks, which would cost an extra jump per opcode.

cargo-zisk also applies the LLVM settings in [`.cargo/config.toml`](../../.cargo/config.toml) for
the ZisK target.

The rest makes the build reproducible. The `--remap-path-prefix` flags strip machine paths from
the panic locations. The fixed path matters too: cargo derives each crate's symbol hashes from its
source path, and they decide the code layout. So with the same toolchain, one commit built at this
path gives the same ELF bytes on any machine. Building in place in `bin/zisk` also works and gives
the same outputs, but its bytes depend on where the checkout is.

## Run

ziskemu expects the input file framed with its length: a little-endian u64 length, then the
bytes, then zero padding to a multiple of 8.

```bash
python3 -c 'import sys
raw = open(sys.argv[1], "rb").read()
out = len(raw).to_bytes(8, "little") + raw
open(sys.argv[2], "wb").write(out + bytes(-len(out) % 8))' block.bin block.zisk
ziskemu -e target/elf/riscv64ima-zisk-zkvm-elf/release/guest-zisk -i block.zisk -o block.public
```

Two notes on ziskemu:

- For an input over 128 MiB, add `--max-input-mem 1073741824`.
- `-X` prints ZisK's cost breakdown.

ziskemu writes the output in 4-byte slots, so the output file can end in zero padding after the
43 bytes. If you pass a raw input without the frame, the guest reads its first SSZ bytes as a
length and the emulator panics.

### Example

The `valid-empty` vector in `crates/ssz/tests/data/ssz-vectors.tsv` is a 634-byte input generated
with the execution specs. Framed, it is 648 bytes: the length `7a 02 00 00 00 00 00 00` (634), the
input from `15 01 10 00 ...`, and six zero bytes. Under ziskemu the guest writes:

```text
9e34f6965c2ff53880623f940bed3c502614f25cc60c2347e8ac83f33e8e8948 00 0100000000000000 0115
```

That is the spec's output at `tests-zkevm@v21.0.7`: the request root, validity false (the witness
has no headers), chain id 1, and schema id `01 15`. The host gives the same bytes, and
`crates/stateless/tests/run.rs` (`outputs_match_the_spec`) holds the guest to them. A 3-byte
input `15 01 aa`, whose one-byte body does not decode, gives 43 zero bytes: the spec's sentinel.

## Features

These features replace `run` with a single-purpose guest. Enabling two of them together fails to
compile.

| Feature | What the guest does with each input |
|---|---|
| `crypto-test` | one `crypto::ops` call through the ZisK arm, to compare with the host arm |
| `evm-test` | one state test or bare frame through `evm::test_vector` |
| `payload-test` | a 0x1401 input's root and block-hash verdict (`stateless::check_payload`) |
| `keccak-bench` | keccak256 of a list of messages |
| `heap-test` | the allocator's own checks (below) |

Other features:

- `panic-test`: does not replace `run`. It makes `main` panic right after reading the input, to
  check that a panic halts, and it combines with any of the above.
- `profiling`: ziskos profile tags per component and per precompile. Such an ELF cannot be
  proved.
- `keccakf-cache`: ZisK's keccak-f cache hints instead of the software memo.
- `add256-inplace` (on by default): ADD and SUB on ZisK 1.4.0's inline zkvmcalls
  `zkvm_u256_le_add` and `_sub`, whose bodies run `add256`.
- `node-index-8`: 8-byte witness node slots instead of 4-byte ones.

The host-testable parts run with the library workspace: the allocator's arithmetic is
`primitives::heap` (`cargo test --release -p primitives`), and every library path is tested on
the host against models of the ZisK syscalls.

## Design

### The allocator

ziskos's feature `zisk-custom-alloc` lets this crate supply the global allocator (`mod heap`). It
is a bump allocator over ziskos's heap (`_heap_bottom` to `_heap_top`) with two additions:

- **A cursor that can move back.** `heap::mark()` takes the cursor and `heap::release(mark)`
  moves it back, so the next allocations reuse that memory. Only the `heap-test` guest compiles
  them.
- **The high-water mark stays visible.** `ZISK_BUMP_HEAP_POS` always holds the highest address
  ever handed out. ziskemu reads that symbol at the end of the run and reports it as
  `RAM USAGE`, so a release never hides the peak.

Released memory comes back dirty, while ziskos and the guest assume `alloc_zeroed` gives zeros.
So `alloc_zeroed` zeroes only the part of a block below the high-water mark, with a DMA `memset`.
Memory above the mark was never written, and the zkVM starts it zeroed. `realloc` always moves,
because a bump allocator cannot grow in place, and copies with a DMA `memcpy`. `dealloc` does
nothing.

Every allocator entry point ends in the out-of-memory panic when the heap is spent, never in a
null return. A null would go to `handle_alloc_error`, which aborts without running the panic
hook, and ZisK's abort path does not halt.

### The panic hook

ZisK's default panic path ends in `unimp`, which the transpiler does not treat as a halt, so
execution could fall through into whatever code follows. The exit code is not part of the proof
either. So the hook prints the panic message and executes `.word 0xFFFFFFFF`, which the
transpiler turns into ZisK's halt: the run ends "with error", with no output and no proof. The
hook allocates nothing that could panic again, and it ignores a failed print, since a nested
panic would abort without the halt.

### Why the wrappers exist

Some ziskos items are Rust functions or macros (the fcall hints, `ziskos_jump_dest!`), not C
symbols. The library crates cannot call them without linking ziskos, which would put ZisK's
dependency tree into the host build. So this crate wraps each one in a `#[no_mangle] extern "C"`
function with a narrow contract. `guest_zisk_jump_dest` also checks something the emulator only
debug-asserts: both buffers must be 8-aligned. Without that check, a misaligned run would pass
under ziskemu and then fail to prove.

### Trade-offs

- Supplying the allocator costs a few instructions per allocation over ziskos's own. In return,
  every entry point gets the out-of-memory halt, and the heap test gets its release check.
- A freeing allocator (a TLSF, for example) would cost more on every allocation and free than a
  bump, and fragmentation would make the peak depend on allocation order. The guest bounds memory
  per consumer instead ([docs/memory-and-errors.md](../../docs/memory-and-errors.md)).

## Invariants and soundness

- **A panic never yields an output.** The hook halts. The `panic-test` guest checks it under
  ziskemu.
- **Out of memory halts on every entry point.** The `heap-test` guest asks `alloc`,
  `alloc_zeroed` and `realloc` for 1 GiB, one per case, and each must end in the out-of-memory
  halt.
- **Released memory reads zero when zeroed, and the peak stays reported.** `heap-test`'s first
  case allocates 64 MiB, releases it, and checks that a zeroed allocation in the released range
  reads zero. ziskemu's `RAM USAGE` must still show the 64 MiB.
- **Nothing allocates after the output starts.** The 43 bytes are built on the stack and written
  once.
- **Hints are checked by their callers.** None of the wrappers checks an answer. Each caller in
  `crypto` does, and halts on a wrong one ([docs/hints.md](../../docs/hints.md)).
- **Only this crate links ziskos.** The library crates reach ZisK only through declared C
  symbols, so the host build never fetches ZisK's dependency tree.

## References

- ziskos at `v1.4.0-alpha`: the `entrypoint!` macro, `zisk-custom-alloc`, `ZISK_BUMP_HEAP_POS`,
  and the fcall wrappers in `zisklib`.
- The zkvm-standards IO interface (`zkvm-interface`: `read_input`, `write_output`), pinned in
  `Cargo.toml`.
- Docs: [docs/hints.md](../../docs/hints.md), [docs/memory-and-errors.md](../../docs/memory-and-errors.md),
  [docs/zisk-cost-model.md](../../docs/zisk-cost-model.md), [docs/README.md](../../docs/README.md).
