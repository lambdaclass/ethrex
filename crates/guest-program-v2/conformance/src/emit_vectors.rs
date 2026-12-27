//! `conformance emit-vectors opcodes --out <dir>`: bare frames for the `evm-test` ZisK guest,
//! each `<name>.bin` with the host's output as `<name>.out`, and a `manifest.tsv` with each
//! vector's role, opcode, baseline, repetitions and `plus` terms.
//!
//! `conformance emit-vectors deep-call --out <dir>` writes state tests whose transaction nests
//! frames as deep as its gas allows: a contract that calls itself, the same with one wei a
//! level, one that delegate-calls itself, and a creation transaction whose initcode creates a
//! copy of itself. The 63/64 rule stops each well before depth 1,024; the frame stack lives on
//! the heap, so under ZisK's 4 MiB stack the guest must still match the host.
//!
//! Two roles. A `check` vector exercises a path whose ZisK arm differs from the host's (the
//! `arith256`, `arith256_mod` and division syscalls on every operand of
//! `crates/primitives/tests/data/u256.json`, the `jump_dest` syscall on code that hides
//! JUMPDESTs in immediates, every kind of halt, random programs, and the threaded interpreter's
//! hand-offs on loops of over a million opcodes and on the deep-call vectors' nested frames), so
//! the guest's output must equal the host's byte for byte. A `measure` vector and its
//! `baseline` differ only in the measured opcode: the opcode repeated `reps` times, or `reps`
//! groups that push its operands, run it and pop its result, against the same groups with POPs
//! in its place. Then
//!
//!   cost(opcode) = (cost(measure) - cost(baseline)) / reps + the costs `plus` lists
//!
//! where `plus` adds back the opcodes the baseline ran in its place (`POP:1`), each measured by
//! its own pair. Both vectors of a pair have the same code length (the shorter is padded with
//! zeros after its last opcode, which it stops on), so copying the code and its JUMPDEST
//! analysis cost the same in both.
//!
//! `conformance emit-vectors bpo2-payloads --set <name> --random N --seed S --out <dir>` writes
//! the `payload-test` guest's vectors: each payload of the set (`payloadtest::read_payload`) and
//! N random Electra/Fulu requests, every one a full schema-prefixed 0x1401 input with an empty
//! witness, so each field sits at its production offset, with the host's
//! `stateless::check_payload` output, the root and the block-hash verdict. Half the random
//! payloads carry the hash of the header they imply, so both verdicts run under ZisK.

use std::io::Write;
use std::path::Path;

use crypto::HostCrypto;
use evm::test_vector::{self, Fork, PreAccount};
use primitives::{Address, U256, hex};
use ssz::PayloadFork;
use ssz::encode::Input;

use crate::payloadtest;

const GAS: u64 = 10_000_000;
/// Repetitions of an opcode that only pushes, one stack's worth.
const FILL: usize = 1024;
/// Repetitions of a group that pushes, runs and pops.
const GROUPS: usize = 256;

const U256_VECTORS: &str = include_str!("../../crates/primitives/tests/data/u256.json");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vector {
    pub name: String,
    pub role: &'static str,
    pub opcode: String,
    pub baseline: String,
    pub reps: usize,
    /// `OPCODE:count` pairs, comma-separated.
    pub plus: String,
    /// The frame's gas; 0 means [`GAS`].
    pub gas: u64,
    pub code: Vec<u8>,
    /// A state test's whole `.bin`, which replaces the bare frame of `code`.
    pub input: Option<Vec<u8>>,
}

/// Writes the vectors of `kind` into `out`, replacing the `.bin`, `.out` and `manifest.tsv`
/// files already there, and returns how many it wrote.
pub fn emit(kind: &str, out: &Path) -> Result<usize, String> {
    let vectors = match kind {
        "opcodes" => opcode_vectors(),
        "deep-call" => deep_call_vectors(),
        _ => {
            return Err(format!(
                "emit-vectors knows opcodes, deep-call, bpo2-payloads, bpo2-stateless and \
                 heap-test, not {kind}"
            ));
        }
    };
    clear(out)?;
    let mut manifest = String::from("name\trole\topcode\tbaseline\treps\tplus\tbin_len\n");
    for vector in &vectors {
        let input = match &vector.input {
            Some(input) => input.clone(),
            None => encode(vector),
        };
        let output = test_vector::run(&input, &HostCrypto).encode();
        write_pair(out, &vector.name, &input, &output)?;
        manifest.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            vector.name,
            vector.role,
            vector.opcode,
            vector.baseline,
            vector.reps,
            vector.plus,
            input.len()
        ));
    }
    write_manifest(out, &manifest)?;
    Ok(vectors.len())
}

/// The `bpo2-payloads` vectors: one per payload of `set` (none without it), then `random`
/// random ones drawn from `seed`. Returns how many it wrote.
pub fn emit_bpo2_payloads(
    set: Option<&Path>,
    random: usize,
    seed: u64,
    out: &Path,
) -> Result<usize, String> {
    let mut inputs: Vec<(String, &str, Vec<u8>)> = Vec::new();
    if let Some(set) = set {
        for name in payloadtest::payload_names(set)? {
            let bytes = std::fs::read(set.join(format!("{name}.bin")))
                .map_err(|error| format!("cannot read {name}.bin: {error}"))?;
            let values =
                payloadtest::read_payload(&bytes).map_err(|error| format!("{name}: {error}"))?;
            inputs.push((
                format!("fixture-{name}"),
                "fixture",
                payloadtest::bpo2_input(&values),
            ));
        }
    }
    let mut rng = Rng(seed);
    for index in 0..random {
        let values = random_payload(&mut rng, index % 2 == 0);
        inputs.push((
            format!("random-{index:04}"),
            "random",
            payloadtest::bpo2_input(&values),
        ));
    }
    clear(out)?;
    let mut manifest = String::from("name\tsource\tverdict\tbin_len\n");
    for (name, source, input) in &inputs {
        let output = stateless::check_payload(input, &HostCrypto);
        write_pair(out, name, input, &output)?;
        let verdict = output.last().copied().unwrap_or_default();
        manifest.push_str(&format!("{name}\t{source}\t{verdict}\t{}\n", input.len()));
    }
    write_manifest(out, &manifest)?;
    Ok(inputs.len())
}

/// splitmix64: the same vectors for the same seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound.max(1) as u64) as usize
    }

    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        out.iter_mut().for_each(|byte| *byte = self.next() as u8);
        out
    }

    fn vec(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// A list length, often one at a progressive level's edge (1, 4 and 16 leaves).
    fn count(&mut self, most: usize) -> usize {
        const EDGES: [usize; 7] = [0, 1, 4, 5, 20, 21, 22];
        match self.below(3) {
            0 => EDGES[self.below(EDGES.len())].min(most),
            _ => self.below(most + 1),
        }
    }

    fn items<const N: usize>(&mut self, most: usize) -> Vec<[u8; N]> {
        let count = self.count(most);
        (0..count).map(|_| self.bytes()).collect()
    }
}

/// A random Electra/Fulu request with an empty witness; with `sealed`, its block hash is the
/// hash of the header it implies.
fn random_payload(rng: &mut Rng, sealed: bool) -> Input {
    let mut input = Input::empty(PayloadFork::ElectraFulu);
    input.chain_id = rng.next();
    let payload = &mut input.payload;
    payload.parent_hash = rng.bytes();
    payload.fee_recipient = rng.bytes();
    payload.state_root = rng.bytes();
    payload.receipts_root = rng.bytes();
    payload.logs_bloom = rng.bytes();
    payload.prev_randao = rng.bytes();
    payload.block_number = rng.next();
    payload.gas_limit = rng.next();
    payload.gas_used = rng.next();
    payload.timestamp = rng.next();
    payload.extra_data = {
        let len = rng.below(33);
        rng.vec(len)
    };
    payload.base_fee_per_gas = rng.bytes();
    payload.block_hash = rng.bytes();
    payload.transactions = (0..rng.count(22))
        .map(|_| {
            let len = 1 + rng.below(300);
            rng.vec(len)
        })
        .collect();
    payload.withdrawals = rng.items(22);
    payload.blob_gas_used = rng.next();
    payload.excess_blob_gas = rng.next();
    input.versioned_hashes = rng.items(22);
    input.parent_beacon_block_root = rng.bytes();
    input.requests.deposits = rng.items(22);
    input.requests.withdrawals = rng.items(22);
    input.requests.consolidations = rng.items(22);
    if sealed {
        let body = input.body();
        let header = ssz::decode_stateless_input_as(&body, PayloadFork::ElectraFulu)
            .ok()
            .and_then(|decoded| {
                stateless::block::rebuild_header(&decoded.new_payload_request, &HostCrypto)
            });
        if let Some(header) = header {
            input.payload.block_hash = crypto::Crypto::keccak256(&HostCrypto, &header).0;
        }
    }
    input
}

/// Creates `out` and removes the `.bin`, `.out` and `manifest.tsv` files already there.
pub(crate) fn clear(out: &Path) -> Result<(), String> {
    std::fs::create_dir_all(out)
        .map_err(|error| format!("cannot create {}: {error}", out.display()))?;
    let entries = std::fs::read_dir(out)
        .map_err(|error| format!("cannot read {}: {error}", out.display()))?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let stale = matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("bin" | "out")
        ) || path.file_name().is_some_and(|name| name == "manifest.tsv");
        if stale {
            std::fs::remove_file(&path)
                .map_err(|error| format!("cannot remove {}: {error}", path.display()))?;
        }
    }
    Ok(())
}

pub(crate) fn write_pair(
    out: &Path,
    name: &str,
    input: &[u8],
    output: &[u8],
) -> Result<(), String> {
    for (extension, bytes) in [("bin", input), ("out", output)] {
        let path = out.join(format!("{name}.{extension}"));
        std::fs::write(&path, bytes)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    }
    Ok(())
}

pub(crate) fn write_manifest(out: &Path, manifest: &str) -> Result<(), String> {
    let path = out.join("manifest.tsv");
    std::fs::File::create(&path)
        .and_then(|mut file| file.write_all(manifest.as_bytes()))
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn encode(vector: &Vector) -> Vec<u8> {
    let gas = if vector.gas == 0 { GAS } else { vector.gas };
    test_vector::encode_frame(Fork::Amsterdam, gas, &vector.code, &[])
}

/// The `measure` and `baseline` vectors, then the `check` vectors.
pub fn opcode_vectors() -> Vec<Vector> {
    let mut vectors = Vec::new();
    cost_vectors(&mut vectors);
    check_vectors(&mut vectors);
    long_loop_vectors(&mut vectors);
    vectors.extend(deep_call_vectors());
    vectors
}

fn push32(code: &mut Vec<u8>, value: &[u64; 4]) {
    code.push(0x7f);
    code.extend(U256(*value).to_be_bytes());
}

fn push2(code: &mut Vec<u8>, value: usize) {
    code.push(0x61);
    code.extend((value as u16).to_be_bytes());
}

fn repeat(op: &[u8], times: usize) -> Vec<u8> {
    op.repeat(times)
}

/// A measured opcode, its group (given the code offset the group starts at) and the
/// baseline's group, after a common prefix.
struct Pair<'a> {
    opcode: &'a str,
    prefix: Vec<u8>,
    reps: usize,
    plus: &'a str,
    group: &'a dyn Fn(usize) -> Vec<u8>,
    baseline: &'a dyn Fn(usize) -> Vec<u8>,
}

fn add_pair(vectors: &mut Vec<Vector>, pair: Pair<'_>) {
    let build = |group: &dyn Fn(usize) -> Vec<u8>| {
        let mut code = pair.prefix.clone();
        for _ in 0..pair.reps {
            let at = code.len();
            code.extend(group(at));
        }
        code
    };
    let mut measured = build(pair.group);
    let mut baseline = build(pair.baseline);
    let len = measured.len().max(baseline.len());
    measured.resize(len, 0);
    baseline.resize(len, 0);
    let name = pair.opcode.to_lowercase();
    vectors.push(Vector {
        name: format!("measure-{name}"),
        role: "measure",
        opcode: pair.opcode.to_string(),
        baseline: format!("baseline-{name}"),
        reps: pair.reps,
        plus: pair.plus.to_string(),
        gas: 0,
        code: measured,
        input: None,
    });
    vectors.push(Vector {
        name: format!("baseline-{name}"),
        role: "baseline",
        opcode: pair.opcode.to_string(),
        baseline: String::new(),
        reps: pair.reps,
        plus: String::new(),
        gas: 0,
        code: baseline,
        input: None,
    });
}

/// Operands for the measured arithmetic: full 256-bit values, except where the opcode reads a
/// small one (a shift, a byte index) or where small values take its longest path (a
/// comparison of values with equal high limbs compares all four).
fn operands(opcode: &str) -> Vec<[u64; 4]> {
    const A: [u64; 4] = [
        0x0123_4567_89ab_cdef,
        0xfedc_ba98_7654_3210,
        0x0f1e_2d3c_4b5a_6978,
        0x8796_a5b4_c3d2_e1f0,
    ];
    const B: [u64; 4] = [
        0x1357_9bdf_0246_8ace,
        0xeca8_6420_fdb9_7531,
        0x1122_3344_5566_7788,
        0x7766_5544_3322_1100,
    ];
    const M: [u64; 4] = [
        0xffff_ffff_0000_0001,
        0x0000_0000_ffff_ffff,
        0xffff_fffe_ffff_ffff,
        0xc000_0000_0000_0000,
    ];
    // Operands in stack order: the first is popped first.
    match opcode {
        "LT" | "GT" | "SLT" | "SGT" | "EQ" => vec![[0x1234, 0, 0, 0], [0x5678, 0, 0, 0]],
        "SHL" | "SHR" | "SAR" => vec![[100, 0, 0, 0], A],
        "BYTE" => vec![[10, 0, 0, 0], A],
        "SIGNEXTEND" => vec![[15, 0, 0, 0], A],
        "DIV" | "MOD" | "SDIV" | "SMOD" => vec![A, [B[0], B[1], 0, 0]],
        "EXP" => vec![A, [0x01_0001, 0, 0, 0]],
        "ADDMOD" | "MULMOD" => vec![A, B, M],
        "ISZERO" | "NOT" | "CLZ" => vec![[0, 0, 0x8000, 0]],
        _ => vec![A, B],
    }
}

fn opcode_byte(opcode: &str) -> u8 {
    match opcode {
        "ADD" => 0x01,
        "MUL" => 0x02,
        "SUB" => 0x03,
        "DIV" => 0x04,
        "SDIV" => 0x05,
        "MOD" => 0x06,
        "SMOD" => 0x07,
        "ADDMOD" => 0x08,
        "MULMOD" => 0x09,
        "EXP" => 0x0a,
        "SIGNEXTEND" => 0x0b,
        "LT" => 0x10,
        "GT" => 0x11,
        "SLT" => 0x12,
        "SGT" => 0x13,
        "EQ" => 0x14,
        "ISZERO" => 0x15,
        "AND" => 0x16,
        "OR" => 0x17,
        "XOR" => 0x18,
        "NOT" => 0x19,
        "BYTE" => 0x1a,
        "SHL" => 0x1b,
        "SHR" => 0x1c,
        "SAR" => 0x1d,
        "CLZ" => 0x1e,
        _ => panic!("no opcode byte for {opcode}"),
    }
}

/// Opcodes that pop their operands and push one result, measured on [`operands`].
const ARITHMETIC: [&str; 26] = [
    "ADD",
    "SUB",
    "MUL",
    "DIV",
    "SDIV",
    "MOD",
    "SMOD",
    "ADDMOD",
    "MULMOD",
    "EXP",
    "SIGNEXTEND",
    "LT",
    "GT",
    "SLT",
    "SGT",
    "EQ",
    "ISZERO",
    "AND",
    "OR",
    "XOR",
    "NOT",
    "BYTE",
    "SHL",
    "SHR",
    "SAR",
    "CLZ",
];

fn cost_vectors(vectors: &mut Vec<Vector>) {
    let empty = |_: usize| Vec::new();
    // Opcodes that push one item: a stack's worth of them.
    for (opcode, bytes) in [
        ("PUSH0", vec![0x5f]),
        ("PUSH1", vec![0x60, 0x42]),
        ("PUSH2", vec![0x61, 0x12, 0x34]),
        ("PUSH4", vec![0x63, 0x12, 0x34, 0x56, 0x78]),
        ("PUSH20", [vec![0x73], vec![0xab; 20]].concat()),
        ("PUSH32", [vec![0x7f], vec![0xcd; 32]].concat()),
        ("GAS", vec![0x5a]),
        ("PC", vec![0x58]),
        ("MSIZE", vec![0x59]),
    ] {
        add_pair(
            vectors,
            Pair {
                opcode,
                prefix: Vec::new(),
                reps: FILL,
                plus: "",
                group: &|_| bytes.clone(),
                baseline: &empty,
            },
        );
    }
    for (opcode, depth) in [("DUP1", 1usize), ("DUP16", 16)] {
        let op = 0x7f + depth as u8;
        add_pair(
            vectors,
            Pair {
                opcode,
                prefix: repeat(&[0x60, 0x07], depth),
                reps: FILL - depth,
                plus: "",
                group: &|_| vec![op],
                baseline: &empty,
            },
        );
    }
    for (opcode, depth) in [("SWAP1", 1usize), ("SWAP16", 16)] {
        let op = 0x8f + depth as u8;
        add_pair(
            vectors,
            Pair {
                opcode,
                prefix: repeat(&[0x60, 0x07], depth + 1),
                reps: FILL,
                plus: "",
                group: &|_| vec![op],
                baseline: &empty,
            },
        );
    }
    add_pair(
        vectors,
        Pair {
            opcode: "POP",
            prefix: repeat(&[0x60, 0x07], FILL),
            reps: FILL,
            plus: "",
            group: &|_| vec![0x50],
            baseline: &empty,
        },
    );
    add_pair(
        vectors,
        Pair {
            opcode: "JUMPDEST",
            prefix: Vec::new(),
            reps: FILL,
            plus: "",
            group: &|_| vec![0x5b],
            baseline: &empty,
        },
    );
    // JUMP lands on the JUMPDEST that ends its group and continues past it; the baseline pops
    // the destination and runs that JUMPDEST.
    let jump = |at: usize| {
        let mut code = Vec::new();
        push2(&mut code, at + 4);
        code.extend([0x56, 0x5b]);
        code
    };
    let jump_baseline = |at: usize| {
        let mut code = Vec::new();
        push2(&mut code, at + 4);
        code.extend([0x50, 0x5b]);
        code
    };
    add_pair(
        vectors,
        Pair {
            opcode: "JUMP",
            prefix: Vec::new(),
            reps: GROUPS,
            plus: "POP:1,JUMPDEST:1",
            group: &jump,
            baseline: &jump_baseline,
        },
    );
    for (opcode, condition) in [("JUMPI", 1u8), ("JUMPI-NOT-TAKEN", 0)] {
        let taken = condition != 0;
        let jumpi = move |at: usize| {
            let mut code = vec![0x60, condition];
            push2(&mut code, at + 6);
            code.extend([0x57, 0x5b]);
            code
        };
        let jumpi_baseline = move |at: usize| {
            let mut code = vec![0x60, condition];
            push2(&mut code, at + 6);
            code.extend([0x50, 0x50, 0x5b]);
            code
        };
        add_pair(
            vectors,
            Pair {
                opcode,
                prefix: Vec::new(),
                reps: GROUPS,
                // A taken JUMPI lands on the group's JUMPDEST; an untaken one runs it.
                plus: if taken { "POP:2,JUMPDEST:1" } else { "POP:2" },
                group: &jumpi,
                baseline: &jumpi_baseline,
            },
        );
    }
    for opcode in ARITHMETIC {
        let operands = operands(opcode);
        let op = opcode_byte(opcode);
        let mut pushes = Vec::new();
        for operand in operands.iter().rev() {
            push32(&mut pushes, operand);
        }
        let group = |_: usize| [pushes.clone(), vec![op, 0x50]].concat();
        let baseline = |_: usize| [pushes.clone(), repeat(&[0x50], operands.len())].concat();
        let plus = match operands.len() {
            1 => String::new(),
            n => format!("POP:{}", n - 1),
        };
        add_pair(
            vectors,
            Pair {
                opcode,
                prefix: Vec::new(),
                reps: GROUPS,
                plus: &plus,
                group: &group,
                baseline: &baseline,
            },
        );
    }
    // Memory: the prefix expands it to 128 bytes first, so no measured access expands it.
    let expanded = vec![0x5f, 0x60, 0x60, 0x52];
    for (opcode, offset) in [("MLOAD", 0x20u8), ("MLOAD-UNALIGNED", 0x21)] {
        add_pair(
            vectors,
            Pair {
                opcode,
                prefix: expanded.clone(),
                reps: GROUPS,
                plus: "",
                group: &|_| vec![0x60, offset, 0x51, 0x50],
                baseline: &|_| vec![0x60, offset, 0x50],
            },
        );
    }
    let mut value = Vec::new();
    push32(&mut value, &operands("ADD")[0]);
    for (opcode, op, offset) in [
        ("MSTORE", 0x52u8, 0x20u8),
        ("MSTORE-UNALIGNED", 0x52, 0x21),
        ("MSTORE8", 0x53, 0x21),
    ] {
        let group = |_: usize| [value.clone(), vec![0x60, offset, op]].concat();
        let baseline = |_: usize| [value.clone(), vec![0x60, offset, 0x50, 0x50]].concat();
        add_pair(
            vectors,
            Pair {
                opcode,
                prefix: expanded.clone(),
                reps: GROUPS,
                plus: "POP:2",
                group: &group,
                baseline: &baseline,
            },
        );
    }
    add_pair(
        vectors,
        Pair {
            opcode: "MCOPY",
            prefix: expanded.clone(),
            reps: GROUPS,
            plus: "POP:3",
            group: &|_| vec![0x60, 0x20, 0x60, 0x00, 0x60, 0x40, 0x5e],
            baseline: &|_| vec![0x60, 0x20, 0x60, 0x00, 0x60, 0x40, 0x50, 0x50, 0x50],
        },
    );
    // EIP-8024 on 18 items: DUPN 17 pushes (and is popped), SWAPN 17 and EXCHANGE (1, 16)
    // leave the height as it is.
    let items = repeat(&[0x60, 0x07], 18);
    for (opcode, group, plus) in [
        ("DUPN", vec![0xe6, 0x80, 0x50], "POP:-1"),
        ("SWAPN", vec![0xe7, 0x80], ""),
        ("EXCHANGE", vec![0xe8, 0x80], ""),
    ] {
        add_pair(
            vectors,
            Pair {
                opcode,
                prefix: items.clone(),
                reps: GROUPS,
                plus,
                group: &|_| group.clone(),
                baseline: &empty,
            },
        );
    }
}

fn check(vectors: &mut Vec<Vector>, name: String, opcode: &str, gas: u64, code: Vec<u8>) {
    vectors.push(Vector {
        name,
        role: "check",
        opcode: opcode.to_string(),
        baseline: String::new(),
        reps: 0,
        plus: String::new(),
        gas,
        code,
        input: None,
    });
}

/// RETURNs memory `[0, len)`.
fn return_memory(code: &mut Vec<u8>, len: usize) {
    push2(code, len);
    code.extend([0x5f, 0xf3]);
}

fn check_vectors(vectors: &mut Vec<Vector>) {
    // Every u256.json vector, one frame per operation, each result stored and all returned.
    let mut by_op: Vec<(String, Vec<Vec<[u64; 4]>>)> = Vec::new();
    for line in U256_VECTORS
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("[\""))
    {
        let fields: Vec<&str> = line
            .trim_end_matches(',')
            .trim_start_matches('[')
            .trim_end_matches(']')
            .split(", ")
            .map(|field| field.trim_matches('"'))
            .collect();
        let Some((name, values)) = fields.split_first() else {
            continue;
        };
        let Some((_, operands)) = values.split_last() else {
            continue;
        };
        let operands: Vec<[u64; 4]> = operands
            .iter()
            .map(|value| {
                let padded = format!("{value:0>64}");
                let bytes: [u8; 32] = hex::decode(&padded)
                    .and_then(|bytes| bytes.try_into().ok())
                    .unwrap_or([0; 32]);
                U256::from_be_bytes(&bytes).0
            })
            .collect();
        match by_op.iter_mut().find(|(op, _)| op == name) {
            Some((_, cases)) => cases.push(operands),
            None => by_op.push((name.to_string(), vec![operands])),
        }
    }
    for (name, cases) in by_op {
        let opcode = name.to_uppercase();
        let op = opcode_byte(&opcode);
        let mut code = Vec::new();
        for (index, operands) in cases.iter().enumerate() {
            for operand in operands.iter().rev() {
                push32(&mut code, operand);
            }
            code.push(op);
            push2(&mut code, 32 * index);
            code.push(0x52);
        }
        return_memory(&mut code, 32 * cases.len());
        check(vectors, format!("check-arith-{name}"), &opcode, 0, code);
    }

    // JUMPDESTs among PUSH32 immediates full of 0x5B, 39-byte blocks so they sit at every
    // alignment across several bitmap words. Block `i` is a JUMPDEST, a PUSH32 and its POP,
    // then a jump to block `i - 1`; the entry jumps to the last block and block 0 to the exit.
    const BLOCKS: usize = 12;
    const BLOCK: usize = 39;
    let entry = 4;
    let exit = entry + BLOCKS * BLOCK;
    let block_at = |index: usize| entry + index * BLOCK;
    let mut code = Vec::new();
    push2(&mut code, block_at(BLOCKS - 1));
    code.push(0x56);
    for index in 0..BLOCKS {
        code.push(0x5b);
        code.push(0x7f);
        code.extend([0x5b; 31]);
        code.push(index as u8);
        code.push(0x50);
        push2(
            &mut code,
            if index == 0 {
                exit
            } else {
                block_at(index - 1)
            },
        );
        code.push(0x56);
    }
    code.extend([0x5b, 0x61, 0x12, 0x34, 0x5f, 0x52]);
    return_memory(&mut code, 32);
    check(
        vectors,
        "check-jumpdest-blocks".to_string(),
        "JUMP",
        0,
        code.clone(),
    );
    // Into the immediate of the last block's PUSH32.
    let mut into_push = code;
    into_push[1..3].copy_from_slice(&((block_at(BLOCKS - 1) + 5) as u16).to_be_bytes());
    check(
        vectors,
        "check-jumpdest-push-data".to_string(),
        "JUMP",
        0,
        into_push,
    );
    // A DUPN immediate of 0x5B is a JUMPDEST (`get_valid_jump_destinations` skips only PUSH
    // data): jump onto it, then PC.
    check(
        vectors,
        "check-jumpdest-dupn-immediate".to_string(),
        "JUMP",
        0,
        vec![0x61, 0x00, 0x05, 0x56, 0xe6, 0x5b, 0x58],
    );

    // Stack opcodes: 20 items shuffled by DUPs, SWAPs and EIP-8024's opcodes, then stored.
    let mut code = Vec::new();
    for value in 1..=20u8 {
        code.extend([0x60, value]);
    }
    code.extend([
        0x8f, 0x9f, 0x81, 0x95, 0xe6, 0x80, 0xe7, 0x81, 0xe8, 0x00, 0xe8, 0xff,
    ]);
    code.extend([0x50, 0x50]);
    for index in 0..20usize {
        push2(&mut code, 32 * index);
        code.push(0x52);
    }
    return_memory(&mut code, 32 * 20);
    check(vectors, "check-stack".to_string(), "STACK", 0, code);

    // Memory: unaligned stores, MSTORE8, overlapping MCOPYs, MSIZE.
    let mut code = Vec::new();
    push32(&mut code, &operands("ADD")[0]);
    code.extend([0x60, 0x03, 0x52]);
    code.extend([0x61, 0x12, 0x34, 0x60, 0x40, 0x53]);
    code.extend([0x60, 0x30, 0x60, 0x01, 0x60, 0x11, 0x5e]);
    code.extend([0x60, 0x30, 0x60, 0x11, 0x60, 0x02, 0x5e]);
    code.extend([0x60, 0x05, 0x51, 0x59, 0x60, 0x60, 0x52, 0x60, 0x80, 0x52]);
    return_memory(&mut code, 0xa0);
    check(vectors, "check-memory".to_string(), "MEMORY", 0, code);

    // Every kind of ending; the out-of-gas one loops until its 100,000 gas run out.
    let halts: [(&str, Vec<u8>); 10] = [
        (
            "revert",
            vec![0x60, 0x2a, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xfd],
        ),
        ("underflow", vec![0x60, 0x01, 0x01]),
        ("overflow", repeat(&[0x5f], 1025)),
        ("out-of-gas", vec![0x5b, 0x60, 0x00, 0x56]),
        ("invalid-opcode", vec![0x60, 0x01, 0xfe]),
        ("invalid-jump", vec![0x60, 0x03, 0x56, 0x00]),
        ("invalid-parameter", vec![0x5f, 0xe6, 0x5b]),
        ("unsupported", vec![0x60, 0x01, 0x54]),
        (
            "memory-overflow",
            vec![0x5f, 0x68, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0x52],
        ),
        ("empty", Vec::new()),
    ];
    for (name, code) in halts {
        check(vectors, format!("check-halt-{name}"), "HALT", 100_000, code);
    }

    // Random programs, mostly the opcodes this interpreter runs.
    let mut state = 0x5eed_0007_u64;
    for index in 0..64 {
        let length = 8 + (next(&mut state) % 120) as usize;
        let code: Vec<u8> = (0..length)
            .map(|_| match next(&mut state) % 8 {
                0 => 0x60,
                1 => 0x5b,
                2 => [0x56, 0x57, 0x51, 0x52, 0x53, 0x5e, 0xf3, 0xfd]
                    [(next(&mut state) % 8) as usize],
                3 => (next(&mut state) % 0x20) as u8,
                4 => 0x80 + (next(&mut state) % 0x20) as u8,
                _ => next(&mut state) as u8,
            })
            .collect();
        check(
            vectors,
            format!("check-random-{index:02}"),
            "RANDOM",
            100_000,
            code,
        );
    }
}

/// Rounds of each long loop: with its 64-opcode body and the loop's own 8 opcodes, 1.44 million
/// opcodes a vector.
const LOOP_ROUNDS: u32 = 20_000;
/// A long loop's gas, above what the dearest body takes in `LOOP_ROUNDS` rounds.
const LOOP_GAS: u64 = 30_000_000;

/// A loop that runs `body` `LOOP_ROUNDS` times on an accumulator, then stores the accumulator
/// and returns it. The accumulator starts at 1 and the body sees it on top, the round counter
/// below it; the body must leave them so. Its code starts at `LOOP_BODY`.
fn long_loop(body: &[u8]) -> Vec<u8> {
    let mut code = vec![0x60, 0x01, 0x62];
    code.extend(&LOOP_ROUNDS.to_be_bytes()[1..]);
    // 6: JUMPDEST; SWAP1, so the accumulator is on top.
    code.extend([0x5b, 0x90]);
    code.extend(body);
    // SWAP1; PUSH1 1; SWAP1; SUB; DUP1; PUSH2 6; JUMPI: count down, back while not zero.
    code.extend([0x90, 0x60, 0x01, 0x90, 0x03, 0x80, 0x61, 0x00, 0x06, 0x57]);
    code.extend([0x50, 0x5f, 0x52]);
    return_memory(&mut code, 32);
    code
}

/// Where [`long_loop`] puts the body.
const LOOP_BODY: usize = 8;

/// Loops of over a million opcodes each, for the threaded interpreter's hand-offs under ZisK. A
/// hand-off that were a call instead of a jump would take a stack frame per opcode and run out of
/// ZisK's 4 MiB stack long before the loop ends, so the run would fail instead of matching the
/// host's output. The bodies cover runs of one opcode, common opcode pairs, calls out of a handler
/// (DIV and MOD's syscalls, EXP and MSTORE8's out-of-line handlers) and jumps; the last loop spins
/// until its gas runs out.
fn long_loop_vectors(vectors: &mut Vec<Vector>) {
    // acc += 48: PUSH1 POP, POP PUSH1, PUSH1 ADD and ADD PUSH1.
    let push_pop = repeat(&[0x60, 0x2a, 0x50, 0x60, 0x03, 0x01], 16);
    // acc *= 33: runs of DUP1 and of ADD.
    let mut runs = repeat(&[0x80], 32);
    runs.extend(repeat(&[0x01], 32));
    // acc += acc % 7, then acc ^= acc * 7, a handful of times.
    let mut arith = repeat(&[0x80, 0x60, 0x07, 0x90, 0x06, 0x01], 6);
    arith.extend(repeat(&[0x80, 0x60, 0x07, 0x02, 0x18], 6));
    // acc += acc ** 3, and the accumulator's low byte stored at 0x40.
    let cold = repeat(&[0x60, 0x03, 0x81, 0x0a, 0x01, 0x80, 0x60, 0x40, 0x53], 7);
    // acc += 1 after a jump to the next JUMPDEST, which the jump continues past.
    let mut jumps = Vec::new();
    for _ in 0..16 {
        let landing = LOOP_BODY + jumps.len() + 4;
        push2(&mut jumps, landing);
        jumps.extend([0x56, 0x5b, 0x60, 0x01, 0x01]);
    }
    for (name, opcode, body) in [
        ("push-pop", "PUSH1", push_pop),
        ("runs", "DUP1", runs),
        ("arith", "MOD", arith),
        ("cold", "EXP", cold),
        ("jumps", "JUMP", jumps),
    ] {
        check(
            vectors,
            format!("check-loop-{name}"),
            opcode,
            LOOP_GAS,
            long_loop(&body),
        );
    }
    // JUMPDEST; PUSH1 0; JUMP: 12 gas and two opcodes a round, two million opcodes.
    check(
        vectors,
        "check-loop-out-of-gas".to_string(),
        "JUMP",
        12_000_000,
        vec![0x5b, 0x60, 0x00, 0x56],
    );
}

/// The environment of a deep-call vector: chain id 1, a 60,000,000 gas limit, block 1, a base
/// fee of 7, and Amsterdam's blob schedule.
fn deep_call_env() -> [[u8; 32]; 12] {
    let words = [
        1u64, 60_000_000, 1, 1_000, 0, 0, 7, 0, 1, 14, 21, 11_684_671,
    ];
    words.map(|value| U256::from_u64(value).to_be_bytes())
}

/// The x coordinate of secp256k1's generator, a valid `r` for any message.
const GENERATOR_X: [u8; 32] = [
    0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87, 0x0b, 0x07,
    0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16, 0xf8, 0x17, 0x98,
];

/// A type-2 transaction from whoever its signature recovers to: `r` is the generator's x and
/// `s` is 1, which recover to some key for any signing hash, so the sender needs no secret key,
/// only its funds in the pre-state. Returns the encoded transaction and its sender.
fn deep_call_transaction(
    to: Option<&Address>,
    gas: u64,
    value: u64,
    data: &[u8],
) -> (Vec<u8>, Address) {
    use primitives::rlp;
    for parity in [0u64, 1] {
        let mut payload = Vec::new();
        for number in [1u64, 0, 0, 7, gas] {
            rlp::write_u64(&mut payload, number);
        }
        rlp::write_bytes(&mut payload, to.map_or(&[][..], |to| &to.0));
        rlp::write_u64(&mut payload, value);
        rlp::write_bytes(&mut payload, data);
        rlp::write_list_header(&mut payload, 0);
        rlp::write_u64(&mut payload, parity);
        rlp::write_u256(&mut payload, &U256::from_be_bytes(&GENERATOR_X));
        rlp::write_u64(&mut payload, 1);
        let mut raw = vec![0x02];
        rlp::write_list_header(&mut raw, payload.len());
        raw.extend_from_slice(&payload);
        let sender = evm::transaction::decode_transaction(&raw)
            .ok()
            .and_then(|tx| evm::transaction::recover_sender(&tx, &HostCrypto));
        if let Some(sender) = sender {
            return (raw, sender);
        }
    }
    (Vec::new(), Address::ZERO)
}

/// A state test of the transaction `raw` from `sender`, funded, with `contracts` in the
/// pre-state.
fn deep_call_vector(
    name: &str,
    raw: &[u8],
    sender: &Address,
    contracts: &[(Address, Vec<u8>)],
) -> Vector {
    let funds = U256::from_u64(u64::MAX);
    let mut accounts: Vec<PreAccount<'_>> = contracts
        .iter()
        .map(|(address, code)| PreAccount {
            address: *address,
            nonce: U256::ONE,
            balance: U256::from_u64(1_000_000),
            code,
            storage: &[],
        })
        .collect();
    accounts.push(PreAccount {
        address: *sender,
        nonce: U256::ZERO,
        balance: funds,
        code: &[],
        storage: &[],
    });
    accounts.sort_by_key(|account| account.address);
    let coinbase = Address([0xcb; 20]);
    let input = test_vector::encode_state_test(
        Fork::Amsterdam,
        &coinbase,
        &deep_call_env(),
        &accounts,
        raw,
    );
    Vector {
        name: name.to_string(),
        role: "check",
        opcode: "CALL".to_string(),
        baseline: String::new(),
        reps: 0,
        plus: String::new(),
        gas: 0,
        code: Vec::new(),
        input: Some(input),
    }
}

/// The deep-call vectors (the module documentation).
pub fn deep_call_vectors() -> Vec<Vector> {
    // Counts its depth in transient storage, keeps its own depth on the stack, calls itself
    // with all its gas (and one wei for `value`), and at depth 1 stores the deepest count.
    let self_caller = |op: u8, value: bool| {
        let mut code = vec![0x5f, 0x5c, 0x60, 0x01, 0x01, 0x80, 0x5f, 0x5d];
        code.extend([0x5f, 0x5f, 0x5f, 0x5f]);
        if op == 0xf1 {
            code.extend(if value { vec![0x60, 0x01] } else { vec![0x5f] });
        }
        code.extend([0x30, 0x5a, op, 0x50, 0x60, 0x01, 0x14]);
        let store = code.len() as u8 + 4;
        code.extend([0x60, store, 0x57, 0x00, 0x5b, 0x5f, 0x5c, 0x5f, 0x55, 0x00]);
        code
    };
    let contract = Address([0xc0; 20]);
    // 2^24 of execution gas and a state-gas reservoir for the slot each level stores.
    let gas = (1 << 24) + 4_000_000;
    let mut vectors = Vec::new();
    for (name, op, value) in [
        ("deep-call-self", 0xf1, false),
        ("deep-call-value", 0xf1, true),
        ("deep-call-delegate", 0xf4, false),
    ] {
        let (raw, sender) = deep_call_transaction(Some(&contract), gas, 0, &[]);
        vectors.push(deep_call_vector(
            name,
            &raw,
            &sender,
            &[(contract, self_caller(op, value))],
        ));
    }
    // CODECOPY itself to memory, CREATE a copy with it, then deploy nothing; each new account
    // needs 183,600 state gas, so the reservoir is larger.
    let init_code = [0x38, 0x5f, 0x5f, 0x39, 0x38, 0x5f, 0x5f, 0xf0, 0x50, 0x00];
    let (raw, sender) = deep_call_transaction(None, 50_000_000, 0, &init_code);
    vectors.push(deep_call_vector("deep-create", &raw, &sender, &[]));
    vectors
}

/// splitmix64, so the vectors are the same on every run.
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm::test_vector::{FrameOutput, FrameResult, Outcome};

    fn frame(code: &[u8]) -> Outcome {
        test_vector::run(
            &test_vector::encode_frame(Fork::Amsterdam, GAS, code, &[]),
            &HostCrypto,
        )
    }

    fn outcome_of(vector: &Vector) -> Outcome {
        let input = vector.input.clone().unwrap_or_else(|| encode(vector));
        test_vector::run(&input, &HostCrypto)
    }

    fn gas_used(code: &[u8]) -> u64 {
        match frame(code) {
            Outcome::Frame(FrameOutput {
                result: FrameResult::Success,
                gas_left,
                ..
            }) => GAS - gas_left,
            other => panic!("not a successful frame: {other:?}"),
        }
    }

    /// The static gas each measured opcode is charged, per `vm/gas.py:GasCosts`; a JUMP or
    /// JUMPI that lands counts the JUMPDEST it continues past.
    fn spec_gas(opcode: &str) -> i64 {
        match opcode {
            "PUSH0" | "GAS" | "PC" | "MSIZE" | "POP" => 2,
            "JUMPDEST" => 1,
            "JUMP" => 8 + 1,
            "JUMPI" => 10 + 1,
            "JUMPI-NOT-TAKEN" => 10,
            "MUL" | "DIV" | "SDIV" | "MOD" | "SMOD" | "SIGNEXTEND" | "CLZ" => 5,
            "ADDMOD" | "MULMOD" => 8,
            // A 3-byte exponent.
            "EXP" => 10 + 50 * 3,
            // 3 plus one word of copy.
            "MCOPY" => 6,
            _ => 3,
        }
    }

    #[test]
    fn each_pair_measures_the_gas_of_its_opcode() {
        let vectors = opcode_vectors();
        let measures: Vec<&Vector> = vectors.iter().filter(|v| v.role == "measure").collect();
        assert!(measures.len() >= 45, "{}", measures.len());
        let gas_of = |name: &str| -> i64 {
            let vector = vectors.iter().find(|v| v.name == name).unwrap();
            gas_used(&vector.code) as i64
        };
        for measure in &measures {
            let baseline = vectors.iter().find(|v| v.name == measure.baseline).unwrap();
            assert_eq!(baseline.code.len(), measure.code.len(), "{}", measure.name);
            let delta = gas_of(&measure.name) - gas_of(&baseline.name);
            assert_eq!(delta % measure.reps as i64, 0, "{}", measure.name);
            let mut gas = delta / measure.reps as i64;
            for term in measure.plus.split(',').filter(|term| !term.is_empty()) {
                let (opcode, count) = term.split_once(':').unwrap();
                gas += count.parse::<i64>().unwrap() * spec_gas(opcode);
            }
            assert_eq!(gas, spec_gas(&measure.opcode), "{}", measure.opcode);
        }
    }

    #[test]
    fn check_vectors_reach_what_they_are_named_for() {
        let vectors = opcode_vectors();
        let outcome = |name: &str| outcome_of(vectors.iter().find(|v| v.name == name).unwrap());
        // Every arithmetic operation of u256.json, run in full.
        for name in [
            "add", "div", "sdiv", "mod", "smod", "addmod", "mulmod", "exp", "clz",
        ] {
            let Outcome::Frame(output) = outcome(&format!("check-arith-{name}")) else {
                panic!("{name}");
            };
            assert_eq!(output.result, FrameResult::Success, "{name}");
            // At least the 12 edge values and 32 random cases of each operation.
            assert!(output.output_len >= 32 * 44, "{name}");
        }
        // The blocks visit every JUMPDEST and return the exit's marker.
        let Outcome::Frame(blocks) = outcome("check-jumpdest-blocks") else {
            panic!("blocks");
        };
        assert_eq!(
            (blocks.result, blocks.output_len),
            (FrameResult::Success, 32)
        );
        for (name, result) in [
            ("check-jumpdest-push-data", FrameResult::Halt),
            ("check-jumpdest-dupn-immediate", FrameResult::Success),
            ("check-stack", FrameResult::Success),
            ("check-memory", FrameResult::Success),
            ("check-halt-revert", FrameResult::Revert),
            ("check-halt-underflow", FrameResult::Halt),
            ("check-halt-overflow", FrameResult::Halt),
            ("check-halt-out-of-gas", FrameResult::Halt),
            ("check-halt-invalid-opcode", FrameResult::Halt),
            ("check-halt-invalid-jump", FrameResult::Halt),
            ("check-halt-invalid-parameter", FrameResult::Halt),
            ("check-halt-memory-overflow", FrameResult::Halt),
            ("check-halt-empty", FrameResult::Success),
        ] {
            match outcome(name) {
                Outcome::Frame(output) => assert_eq!(output.result, result, "{name}"),
                other => panic!("{name}: {other:?}"),
            }
        }
        assert!(matches!(
            outcome("check-halt-unsupported"),
            Outcome::Blocked { .. }
        ));
    }

    /// Each long loop returns its accumulator after every round; the push-pop loop's is
    /// 1 + 48 per round. Every body is 64 opcodes or close, so each loop runs over a million.
    #[test]
    fn long_loops_run_every_round() {
        let mut vectors = Vec::new();
        long_loop_vectors(&mut vectors);
        assert_eq!(vectors.len(), 6);
        for vector in &vectors[..5] {
            let body = vector.code.len() - long_loop(&[]).len();
            assert!(body >= 54, "{}: {body} bytes", vector.name);
            let Outcome::Frame(output) = outcome_of(vector) else {
                panic!("{}: {:?}", vector.name, outcome_of(vector));
            };
            assert_eq!(output.result, FrameResult::Success, "{}", vector.name);
            assert_eq!(output.output_len, 32, "{}", vector.name);
        }
        let Outcome::Frame(output) = outcome_of(&vectors[0]) else {
            panic!("push-pop");
        };
        let acc = U256::from_u64(1 + 48 * u64::from(LOOP_ROUNDS)).to_be_bytes();
        assert_eq!(
            output.output_hash,
            crypto::Crypto::keccak256(&HostCrypto, &acc)
        );
        let Outcome::Frame(output) = outcome_of(&vectors[5]) else {
            panic!("out of gas");
        };
        assert_eq!(output.result, FrameResult::Halt);
    }

    #[test]
    fn deep_call_vectors_execute_and_nest() {
        let vectors = deep_call_vectors();
        assert_eq!(vectors.len(), 4);
        for vector in &vectors {
            let Outcome::State(output) = outcome_of(vector) else {
                panic!("{}: {:?}", vector.name, outcome_of(vector));
            };
            assert!(!output.rejected, "{}", vector.name);
        }
    }

    #[test]
    fn emitting_writes_every_vector_and_the_manifest() {
        let dir = std::env::temp_dir().join(format!("emit-vectors-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stale.bin"), [1]).unwrap();
        let count = emit("opcodes", &dir).unwrap();
        assert!(!dir.join("stale.bin").exists());
        let manifest = std::fs::read_to_string(dir.join("manifest.tsv")).unwrap();
        assert_eq!(manifest.lines().count(), count + 1);
        let first = manifest.lines().nth(1).unwrap();
        let name = first.split('\t').next().unwrap();
        let input = std::fs::read(dir.join(format!("{name}.bin"))).unwrap();
        let output = std::fs::read(dir.join(format!("{name}.out"))).unwrap();
        assert_eq!(test_vector::run(&input, &HostCrypto).encode(), output);
        assert!(emit("nothing", &dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bpo2_payload_vectors_are_0x1401_inputs_with_both_verdicts() {
        let dir = std::env::temp_dir().join(format!("emit-bpo2-{}", std::process::id()));
        assert_eq!(emit_bpo2_payloads(None, 20, 1, &dir), Ok(20));
        let manifest = std::fs::read_to_string(dir.join("manifest.tsv")).unwrap();
        let mut verdicts = Vec::new();
        for line in manifest.lines().skip(1) {
            let name = line.split('\t').next().unwrap();
            let input = std::fs::read(dir.join(format!("{name}.bin"))).unwrap();
            let output = std::fs::read(dir.join(format!("{name}.out"))).unwrap();
            assert_eq!(input[..2], [0x14, 0x01], "{name}");
            assert_eq!(
                output,
                stateless::check_payload(&input, &HostCrypto),
                "{name}"
            );
            let decoded =
                ssz::decode_stateless_input_as(&input[2..], PayloadFork::ElectraFulu).unwrap();
            assert!(decoded.witness.headers.is_empty() && decoded.witness.state.is_empty());
            verdicts.push(output[32]);
        }
        // Every sealed payload matches and no unsealed one does.
        let expected: Vec<u8> = (0..20).map(|index| u8::from(index % 2 == 0)).collect();
        assert_eq!(verdicts, expected);
        // The same seed gives the same vectors.
        let first = std::fs::read(dir.join("random-0003.bin")).unwrap();
        assert_eq!(emit_bpo2_payloads(None, 4, 1, &dir), Ok(4));
        assert_eq!(std::fs::read(dir.join("random-0003.bin")).unwrap(), first);
        assert!(!dir.join("random-0004.bin").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
