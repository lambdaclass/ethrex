//! Compare native quotes with the real contracts running in LEVM, then time both.
//! `cargo run --release -p ethrex-fork --example quote_check -- <STATE.json>` (offline)

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{
        AccountState, BlockHeader, ChainConfig, Code, CodeMetadata, GenericTransaction, TxKind,
    },
};
use ethrex_crypto::{Crypto, NativeCrypto, keccak::keccak_hash};
use ethrex_fork::predeploys::chain_config_for_hardfork;
use ethrex_quote::{
    AnyPool, Edge, V2Pool, V3Pool, route,
    v3::{Ticks, V3State},
};
use ethrex_vm::{Evm, EvmError, ExecutionResult, VmDatabase, backends::ExecutionGasCap};
use serde_json::Value;
use std::{collections::HashMap, hint::black_box, str::FromStr, sync::Arc, time::Instant};

const V2_PAIR: &str = "b4e16d0168e52d35cacd2c6185b44281ec28c9dc";
const WETH: &str = "c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
const USDC: &str = "a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
const V2_ROUTER: &str = "7a250d5630b4cf539739df2c5dacb4c659f2488d";
const V3_QUOTER: &str = "61ffe014ba17989e743c5f6cb21bf9697530b21e";

/// Test contract. Calldata: pool, `swap` call, `quoteExactInputSingle` call. It swaps on the pool,
/// paying in the callback, then returns: swap amounts, quoter result, `slot0` price and tick,
/// and `liquidity`, all after the swap.
const PAYER: &str = "2222222222222222222222222222222222222222";
const PAYER_CODE: &str = "5f3560e01c63fa461e33146100915760c460205f37604061040060c45f5f5f355af1156100fc5760a460e45f37608061044060a45f5f7361ffe014ba17989e743c5f6cb21bf9697530b21e5af1156100fc57633850c7bd60e01b5f5260406104c060045f5f5f355af1156100fc57631a68650260e01b5f52602061050060045f5f5f355af1156100fc57610120610400f35b63a9059cbb60e01b5f52336004525f600435136100d2576024356024525f5f60445f5f73c02aaa39b223fe8d0a0e5c4f27ead9083c756cc25af1156100fc57005b6004356024525f5f60445f5f73a0b86991c6218b36c1d19d4a2e9eb0ce3606eb485af1156100fc57005b5f5ffd";

struct Snapshot {
    accounts: HashMap<Address, AccountState>,
    codes: HashMap<H256, Code>,
    storage: HashMap<(Address, H256), U256>,
    config: ChainConfig,
    tokens: [Address; 2],
}

/// Fails on any slot the snapshot lacks, so a gap can never pass as a zero.
#[derive(Clone)]
struct SnapDb(Arc<Snapshot>);

impl VmDatabase for SnapDb {
    fn get_account_state(&self, a: Address) -> Result<Option<AccountState>, EvmError> {
        Ok(self.0.accounts.get(&a).copied())
    }
    fn get_storage_slot(&self, a: Address, k: H256) -> Result<Option<U256>, EvmError> {
        match self.0.storage.get(&(a, k)) {
            Some(v) => Ok(Some(*v)),
            // The payer's own token slots are the only ones the snapshot cannot know.
            None if self.0.tokens.contains(&a) => Ok(Some(U256::zero())),
            None => Err(EvmError::DB(format!("slot not in snapshot: {a:#x} {k:#x}"))),
        }
    }
    fn get_block_hash(&self, _: u64) -> Result<H256, EvmError> {
        Err(EvmError::DB("no block hashes in snapshot".into()))
    }
    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(self.0.config)
    }
    fn get_account_code(&self, h: H256) -> Result<Code, EvmError> {
        Ok(self.0.codes.get(&h).cloned().unwrap_or_default())
    }
    fn get_code_metadata(&self, h: H256) -> Result<CodeMetadata, EvmError> {
        Ok(CodeMetadata {
            length: self.get_account_code(h)?.len() as u64,
        })
    }
}

struct Levm {
    db: SnapDb,
    header: BlockHeader,
    crypto: Arc<dyn Crypto>,
}

impl Levm {
    fn call(&self, to: &str, data: Vec<u8>) -> Result<Bytes, String> {
        let tx = GenericTransaction {
            from: Address::repeat_byte(0x11),
            to: TxKind::Call(Address::from_str(to).map_err(|e| e.to_string())?),
            gas: Some(30_000_000),
            input: data.into(),
            ..Default::default()
        };
        let mut evm = Evm::new_for_l1_pooled(self.db.clone(), Arc::clone(&self.crypto));
        match evm.simulate_tx_from_generic(&tx, &self.header, ExecutionGasCap::Lifted) {
            Ok(ExecutionResult::Success { output, .. }) => Ok(output),
            Ok(other) => Err(format!("{other:?}")),
            Err(e) => Err(e.to_string()),
        }
    }
}

fn hexs(v: &Value) -> &str {
    let s = v.as_str().expect("string");
    s.strip_prefix("0x").unwrap_or(s)
}
fn u256(v: &Value) -> U256 {
    U256::from_str_radix(hexs(v), 16).expect("hex")
}
fn small(v: &Value) -> u64 {
    u64::try_from(u256(v)).expect("64 bits")
}

#[derive(Clone, Copy)]
enum Venue {
    V2,
    V3(u32),
}

/// Router or quoter calldata for an exact-input quote. USDC is token0 in all three pools.
fn calldata(venue: Venue, amount: u128, zero_for_one: bool) -> (&'static str, Vec<u8>) {
    let (a, b) = if zero_for_one {
        (USDC, WETH)
    } else {
        (WETH, USDC)
    };
    let (to, s) = match venue {
        Venue::V2 => (
            V2_ROUTER,
            format!("d06ca61f{amount:064x}{:064x}{:064x}{a:0>64}{b:0>64}", 64, 2),
        ),
        Venue::V3(fee) => (
            V3_QUOTER,
            format!("c6a5026a{a:0>64}{b:0>64}{amount:064x}{fee:064x}{:064x}", 0),
        ),
    };
    (to, hex::decode(s).expect("hex"))
}

fn levm_quote(levm: &Levm, venue: Venue, amount: u128, dir: bool) -> Result<U256, String> {
    let (to, data) = calldata(venue, amount, dir);
    let out = levm.call(to, data)?;
    let at = if matches!(venue, Venue::V2) { 96 } else { 0 };
    out.get(at..at + 32)
        .map(U256::from_big_endian)
        .ok_or("short output".into())
}

/// xorshift64*, so every run uses the same amounts.
struct Rng(u64);
impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Log-uniform in `[1, max]`: small and huge trades equally likely.
    fn amount(&mut self, max: u128) -> u128 {
        (((max as f64).ln() * self.unit()).exp() as u128).clamp(1, max)
    }
}

fn time_ns(amounts: &[u128], mut f: impl FnMut(u128)) -> f64 {
    let t = Instant::now();
    for a in amounts {
        f(*a);
    }
    t.elapsed().as_nanos() as f64 / amounts.len() as f64
}

fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: quote_check <STATE.json>");
    let j: Value = serde_json::from_slice(&std::fs::read(path).expect("read")).expect("json");
    let mut snap = Snapshot {
        accounts: HashMap::new(),
        codes: HashMap::new(),
        storage: HashMap::new(),
        config: chain_config_for_hardfork(1, "osaka").expect("config"),
        tokens: [WETH, USDC].map(|t| Address::from_str(t).expect("token")),
    };
    for a in j["accounts"].as_array().expect("accounts") {
        let code = Bytes::from(hex::decode(hexs(&a["code"])).expect("code"));
        let code_hash = H256(keccak_hash(&code));
        snap.codes
            .insert(code_hash, Code::from_bytecode_unchecked(code, code_hash));
        snap.accounts.insert(
            Address::from_str(hexs(&a["a"])).expect("address"),
            AccountState {
                nonce: small(&a["nonce"]),
                balance: u256(&a["balance"]),
                storage_root: H256::repeat_byte(1),
                code_hash,
            },
        );
    }
    for s in j["storage"].as_array().expect("storage") {
        let key = (
            Address::from_str(hexs(&s[0])).expect("a"),
            H256::from_str(hexs(&s[1])).expect("k"),
        );
        snap.storage.insert(key, u256(&s[2]));
    }
    let payer = Address::from_str(PAYER).expect("payer");
    let code = Bytes::from(hex::decode(PAYER_CODE).expect("payer code"));
    let code_hash = H256(keccak_hash(&code));
    snap.codes
        .insert(code_hash, Code::from_bytecode_unchecked(code, code_hash));
    snap.accounts.insert(
        payer,
        AccountState {
            nonce: 1,
            code_hash,
            ..Default::default()
        },
    );
    // Fund it: `balanceOf` is mapping 3 in WETH and 9 in USDC.
    for (token, mapping) in snap.tokens.into_iter().zip([3u64, 9]) {
        let mut key = [0u8; 64];
        key[12..32].copy_from_slice(payer.as_bytes());
        key[56..].copy_from_slice(&mapping.to_be_bytes());
        snap.storage
            .insert((token, H256(keccak_hash(key))), U256::one() << 100);
    }
    let slot = |a: &str, k: U256| -> U256 {
        snap.storage[&(
            Address::from_str(a.trim_start_matches("0x")).expect("a"),
            H256(k.to_big_endian()),
        )]
    };

    // Decode native pools from the same raw slots LEVM reads.
    let reserves = slot(V2_PAIR, U256::from(8));
    let mask112 = (U256::one() << 112) - 1;
    let v2 = V2Pool::new(
        (reserves & mask112).as_u128(),
        ((reserves >> 112) & mask112).as_u128(),
    );
    let state = |fee: u32| -> V3State {
        let p = &j["pools"][fee.to_string()];
        let addr = p["addr"].as_str().expect("addr");
        let slot0 = slot(addr, U256::zero());
        let int = |k: &str| p[k].as_i64().expect("int") as i32;
        let price = (slot0 & ((U256::one() << 160) - 1)).to_big_endian();
        V3State {
            sqrt_price: ruint::aliases::U256::from_be_bytes(price),
            tick: int("tick"),
            liquidity: slot(addr, U256::from(4)).low_u128(),
            fees: [fee; 2],
            ticks: Arc::new(Ticks {
                spacing: int("spacing"),
                lo: int("tick_lo"),
                hi: int("tick_hi"),
                list: p["ticks"]
                    .as_array()
                    .expect("ticks")
                    .iter()
                    .zip(p["tick_slots"].as_array().expect("slots"))
                    .map(|(t, s)| {
                        let net = (slot(addr, u256(s)) >> 128).as_u128() as i128;
                        (t.as_i64().expect("tick") as i32, net)
                    })
                    .collect(),
            }),
        }
    };
    let states = [state(500), state(3000)];
    let v3 = states.each_ref().map(|s| V3Pool::new(s).expect("pool"));

    let h = &j["header"];
    let levm = Levm {
        header: BlockHeader {
            number: j["block"].as_u64().expect("block"),
            timestamp: small(&h["timestamp"]),
            gas_limit: small(&h["gasLimit"]),
            base_fee_per_gas: Some(small(&h["baseFeePerGas"])),
            excess_blob_gas: Some(small(&h["excessBlobGas"])),
            ..Default::default()
        },
        db: SnapDb(Arc::new(snap)),
        crypto: Arc::new(NativeCrypto),
    };

    // 1. LEVM on the snapshot agrees with the public node at the same block.
    let refs = j["refs"].as_array().expect("refs");
    for r in refs {
        let got = levm
            .call(hexs(&r[0]), hex::decode(hexs(&r[1])).expect("d"))
            .expect("LEVM ref");
        assert_eq!(
            hex::encode(&got),
            hexs(&r[2]),
            "LEVM differs from the public node"
        );
    }
    println!(
        "block {}: LEVM matches the public node on {}/{} calls",
        j["block"],
        refs.len(),
        refs.len()
    );

    // 2. Native equals LEVM on random amounts.
    let native = |venue: Venue, a: u128, dir: bool| match venue {
        Venue::V2 => v2.quote(a, dir),
        Venue::V3(500) => v3[0].quote(a, dir),
        Venue::V3(_) => v3[1].quote(a, dir),
    };
    let max_in = |venue: Venue, dir: bool| match venue {
        Venue::V2 => {
            if dir {
                v2.reserve0 * 10
            } else {
                v2.reserve1 * 10
            }
        }
        Venue::V3(500) => v3[0].max_in(dir),
        Venue::V3(_) => v3[1].max_in(dir),
    };
    let cases = [
        ("V2 0.3%", Venue::V2),
        ("V3 0.05%", Venue::V3(500)),
        ("V3 0.3%", Venue::V3(3000)),
    ];
    let n = 20_000;
    println!("\nexactness, {n} random amounts per row");
    let mut bad = 0;
    for (name, venue) in cases {
        for dir in [true, false] {
            let max = max_in(venue, dir);
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
            let amounts: Vec<u128> = (0..n).map(|_| rng.amount(max)).collect();
            let fails: Vec<String> = std::thread::scope(|s| {
                let hs: Vec<_> = amounts
                    .chunks(n / 12 + 1)
                    .map(|c| {
                        let (levm, native) = (&levm, &native);
                        s.spawn(move || {
                            c.iter()
                                .filter_map(|a| {
                                    let (want, got) =
                                        (levm_quote(levm, venue, *a, dir), native(venue, *a, dir));
                                    (want.is_err()
                                        || want.as_ref().ok().copied() != got.map(U256::from))
                                    .then(|| format!("in {a}: LEVM {want:?}, native {got:?}"))
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                hs.into_iter()
                    .flat_map(|h| h.join().expect("thread"))
                    .collect()
            });
            bad += fails.len();
            println!(
                "{name:<9} {}  max in {max:>26}  mismatches {}",
                if dir { "USDC->WETH" } else { "WETH->USDC" },
                fails.len()
            );
            fails.iter().take(3).for_each(|f| println!("    {f}"));
        }
    }

    // 2b. A real swap on the pool, then a quote, all in LEVM, against `swap` then `quote`.
    let pools = [("V3 0.05%", 500u32, 0usize), ("V3 0.3%", 3000, 1)];
    let after_calldata = |fee: u32, a: u128, da: bool, b: u128, db: bool| {
        let pool = j["pools"][fee.to_string()]["addr"]
            .as_str()
            .expect("addr")
            .trim_start_matches("0x");
        let limit = if da {
            U256::from(4_295_128_740u64)
        } else {
            U256::from_dec_str("1461446703485210103287273052203988822378723970341").expect("limit")
        };
        let mut d = hex::decode(format!(
            "{pool:0>64}128acb08{PAYER:0>64}{:064x}{a:064x}{:0>64}{:064x}{:064x}",
            da as u8,
            hex::encode(limit.to_big_endian()),
            160,
            0
        ))
        .expect("hex");
        d.extend(calldata(Venue::V3(fee), b, db).1);
        d
    };
    println!("\nswap, then quote: {n} random pairs per row");
    for (name, fee, i) in pools {
        for (da, db) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut rng = Rng(0xdead_beef_cafe);
            let stops = v3[i].stop_costs(da);
            let pairs: Vec<(u128, u128)> = (0..n)
                .map(|k| {
                    // A third of the swaps end on a stop, or one unit either side of it.
                    let a = if k % 3 == 0 && !stops.is_empty() {
                        let c = stops[(rng.unit() * stops.len() as f64) as usize];
                        (c + (k as u128 / 3) % 3)
                            .saturating_sub(1)
                            .clamp(1, v3[i].max_in(da))
                    } else {
                        rng.amount(v3[i].max_in(da))
                    };
                    let (_, next) = v3[i].swap(a, da).expect("swap in range");
                    (a, rng.amount(next.max_in(db).max(1)))
                })
                .collect();
            let fails: Vec<String> = std::thread::scope(|s| {
                let hs: Vec<_> =
                    pairs
                        .chunks(n / 12 + 1)
                        .map(|c| {
                            let (levm, v3, after_calldata) = (&levm, &v3, &after_calldata);
                            s.spawn(move || {
                                c.iter()
                                    .filter_map(|(a, b)| {
                                        let got = v3[i].swap(*a, da).and_then(|(out, p)| {
                                            let price = U256::from_big_endian(
                                                &p.sqrt_price().to_be_bytes::<32>(),
                                            );
                                            Some([
                                                U256::from(out),
                                                U256::from(p.quote(*b, db)?),
                                                price,
                                                U256::from(p.liquidity()?),
                                            ])
                                        });
                                        let want = levm
                                            .call(PAYER, after_calldata(fee, *a, da, *b, db))
                                            .map(|o| {
                                                let w = |k: usize| {
                                                    U256::from_big_endian(&o[k * 32..k * 32 + 32])
                                                };
                                                let out = U256::zero()
                                                    .overflowing_sub(w(if da { 1 } else { 0 }))
                                                    .0;
                                                [out, w(2), w(6), w(8)]
                                            });
                                        (want.is_err() || want.as_ref().ok() != got.as_ref())
                            .then(|| format!("swap {a} then {b}: LEVM {want:?}, native {got:?}"))
                                    })
                                    .collect::<Vec<_>>()
                            })
                        })
                        .collect();
                hs.into_iter()
                    .flat_map(|h| h.join().expect("thread"))
                    .collect()
            });
            bad += fails.len();
            let d = |x: bool| if x { "sell USDC" } else { "sell WETH" };
            println!(
                "{name:<9} {} then {}  mismatches {}",
                d(da),
                d(db),
                fails.len()
            );
            fails.iter().take(3).for_each(|f| println!("    {f}"));
        }
    }

    println!("\nspeed after a pending 100 WETH sale, 1 thread, average ns");
    println!(
        "{:<9} {:<22} {:>9} {:>9} {:>13}",
        "pool", "quote 1 WETH worth", "LEVM", "rebuild", "swap + quote"
    );
    for (name, fee, i) in pools {
        for (label, b0, db) in [
            ("same direction", 10u128.pow(18), false),
            ("back the other way", 1_460_000_000, true),
        ] {
            let a0 = 100 * 10u128.pow(18);
            let ks: Vec<u128> = (0..100_000).collect();
            let evm = time_ns(&ks[..1500], |k| {
                black_box(
                    levm.call(PAYER, after_calldata(fee, a0 + k * 7919, false, b0 + k, db))
                        .expect("levm"),
                );
            });
            let rebuild = time_ns(&ks[..2000], |k| {
                black_box(
                    V3Pool::new(black_box(&states[i]))
                        .expect("pool")
                        .quote(b0 + k, db),
                );
            });
            let fast = time_ns(&ks, |k| {
                black_box(
                    v3[i]
                        .swap(black_box(a0 + k * 7919), false)
                        .expect("swap")
                        .1
                        .quote(b0 + k, db),
                );
            });
            println!("{name:<9} {label:<22} {evm:>9.0} {rebuild:>9.0} {fast:>13.0}");
        }
    }

    // 3. Speed, single thread.
    println!("\nspeed, 1 thread, WETH->USDC, average ns per quote");
    println!(
        "{:<9} {:>9} {:>10} {:>12} {:>12}",
        "pool", "WETH in", "LEVM", "native walk", "native"
    );
    for (name, venue, i) in [
        ("V2 0.3%", Venue::V2, 9),
        ("V3 0.05%", Venue::V3(500), 0),
        ("V3 0.3%", Venue::V3(3000), 1),
    ] {
        for eth in [1u128, 100, 1000] {
            // Vary the amount so nothing is constant-folded or predicted.
            let am: Vec<u128> = (0..200_000)
                .map(|k| eth * 10u128.pow(18) + k * 7919)
                .collect();
            if native(venue, am[0], false).is_none() {
                println!("{name:<9} {eth:>9}   past loaded ticks");
                continue;
            }
            let evm = time_ns(&am[..1500], |a| {
                black_box(levm_quote(&levm, venue, a, false).expect("levm"));
            });
            let (walk, fast) = if i == 9 {
                (
                    f64::NAN,
                    time_ns(&am, |a| {
                        black_box(v2.quote(black_box(a), false));
                    }),
                )
            } else {
                (
                    time_ns(&am[..20_000], |a| {
                        black_box(v3[i].quote_by_walking(black_box(a), false));
                    }),
                    time_ns(&am, |a| {
                        black_box(v3[i].quote(black_box(a), false));
                    }),
                )
            };
            println!("{name:<9} {eth:>9} {evm:>10.0} {walk:>12.0} {fast:>12.1}");
        }
    }

    println!("\nrebuild after a block changes the pool");
    for (name, s) in [("V3 0.05%", &states[0]), ("V3 0.3%", &states[1])] {
        let t = Instant::now();
        for _ in 0..2000 {
            black_box(V3Pool::new(black_box(s)));
        }
        println!(
            "{name:<9} {} ticks: {:.1} us",
            s.ticks.list.len(),
            t.elapsed().as_secs_f64() * 1e6 / 2000.0
        );
    }

    println!("\nthroughput, native V3 0.05%, 1-1000 WETH");
    let mut rng = Rng(42);
    let am: Vec<u128> = (0..4096)
        .map(|_| 10u128.pow(18) + rng.amount(999 * 10u128.pow(18)))
        .collect();
    let am: Vec<u128> = am
        .into_iter()
        .filter(|a| *a <= v3[0].max_in(false))
        .collect();
    for threads in [1usize, 8, 16] {
        let rounds = 500;
        let t = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    for _ in 0..rounds {
                        for a in &am {
                            black_box(v3[0].quote(black_box(*a), false));
                        }
                    }
                });
            }
        });
        println!(
            "{threads:>2} threads: {:.1} M quotes/s",
            (threads * rounds * am.len()) as f64 / t.elapsed().as_secs_f64() / 1e6
        );
    }

    // 4. Split one order over the three pools: give each of 100 parts to the best pool.
    println!("\nsplitting WETH->USDC over the 3 pools, 100 parts");
    for eth in [10u128, 100, 1000] {
        let total = eth * 10u128.pow(18);
        let q = |i: usize, a: u128| {
            if a == 0 {
                Some(0)
            } else {
                native(cases[i].1, a, false)
            }
        };
        let solve = || {
            let (mut used, mut got) = ([0u128; 3], [0u128; 3]);
            for _ in 0..100 {
                let best = (0..3)
                    .filter_map(|i| q(i, used[i] + total / 100).map(|o| (o - got[i], o, i)))
                    .max();
                let Some((_, o, i)) = best else {
                    return (used, 0);
                };
                used[i] += total / 100;
                got[i] = o;
            }
            (used, got.iter().sum::<u128>())
        };
        let (used, out) = solve();
        let single = (0..3).filter_map(|i| q(i, total)).max().unwrap_or(0);
        let t = Instant::now();
        for _ in 0..500 {
            black_box(solve());
        }
        let edges = [AnyPool::V2(&v2), AnyPool::V3(&v3[0]), AnyPool::V3(&v3[1])].map(|pool| Edge {
            pool,
            gas: 0,
            token0: 0,
            token1: 1,
        });
        let found = route(&edges, 1, 0, total, 0.0, &[]).expect("route");
        let t2 = Instant::now();
        for _ in 0..2000 {
            black_box(route(black_box(&edges), 1, 0, total, 0.0, &[]));
        }
        println!(
            "{eth:>5} WETH: rate search {:.2} USDC (+{:.2} bps), {:.2} us, {} legs",
            found.amount_out as f64 / 1e6,
            (found.amount_out as f64 / single as f64 - 1.0) * 1e4,
            t2.elapsed().as_secs_f64() * 1e6 / 2000.0,
            found.legs.len()
        );
        assert!(found.amount_out + 3 >= out, "worse than 100 parts");
        println!(
            "{eth:>5} WETH: best single {:.2}, split {:.2} USDC (+{:.2} bps) as {:?}%, {:.1} us",
            single as f64 / 1e6,
            out as f64 / 1e6,
            (out as f64 / single as f64 - 1.0) * 1e4,
            used.map(|u| u * 100 / total),
            t.elapsed().as_secs_f64() * 1e6 / 500.0
        );
    }
    assert_eq!(bad, 0, "native quotes differ from the contracts");
}
