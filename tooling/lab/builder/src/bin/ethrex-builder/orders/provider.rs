//! Local, read-only bridge for the pinned rbuilder backtest. One session per
//! parent. Unknown witness paths abort the comparison instead of reading zero.
use super::*;
use ethrex_common::{Address, U256, constants::EMPTY_KECCAK_HASH};
use ethrex_vm::{GuestProgramStateWrapper, VmDatabase};
use serde_json::{Value, json};
use std::{
    io::{BufReader, Write},
    os::unix::net::UnixListener,
    time::Duration,
};

fn describe(r: &Replay, t: &Tape) -> Result<Value> {
    let h = &r.block.header;
    let mut orders = vec![];
    for id in t.active(0) {
        let order = &t.orders[id];
        ensure!(
            !order.allow_reverts || order.indices.len() == 1,
            "unsupported bundle revert policy"
        );
        let mut txs = vec![];
        for &index in &order.indices {
            let tx = &r.block.body.transactions[index];
            ensure!(tx.blob_versioned_hashes().is_empty(), "missing sidecars");
            txs.push(alloy_primitives::hex::encode_prefixed(
                tx.encode_canonical_to_vec(),
            ));
        }
        orders.push((order.time, order.allow_reverts, txs));
    }
    let fraction = r
        .config
        .get_fork_blob_schedule(h.timestamp)
        .context("blob schedule")?
        .base_fee_update_fraction;
    Ok(json!({
        "number":h.number,"timestamp":h.timestamp,"base_fee":h.base_fee_per_gas,"gas_limit":h.gas_limit,
        "coinbase":h.coinbase,"parent":h.parent_hash,"beacon":h.parent_beacon_block_root,
        "randao":h.prev_randao,"excess":h.excess_blob_gas,"fraction":fraction,"orders":orders
    }))
}

fn ancestors(r: &Replay, directory: &std::path::Path) -> Result<HashMap<u64, H256>> {
    use ethrex_common::types::BlockHeader;
    let h = &r.block.header;
    let mut expected = h.parent_hash;
    let mut hashes = HashMap::new();
    for height in (h.number.saturating_sub(256)..h.number).rev() {
        let header: BlockHeader = serde_json::from_reader(
            std::fs::File::open(directory.join(format!("{height}.json")))
                .with_context(|| format!("missing header {height}"))?,
        )?;
        ensure!(
            header.number == height && header.hash() == expected,
            "bad ancestor {height}"
        );
        hashes.insert(height, expected);
        expected = header.parent_hash;
    }
    Ok(hashes)
}

fn query(
    r: &Replay,
    db: &GuestProgramStateWrapper,
    payout: &[Address; 2],
    history: &HashMap<u64, H256>,
    req: &Value,
) -> Result<Value> {
    let args = &req["params"];
    match req["method"].as_str().context("method")? {
        "rbuilder_getAccount" => {
            let a: Address = serde_json::from_value(args[0].clone())?;
            let parent = &r.block.header;
            ensure!(
                args[1]["blockHash"] == json!(parent.parent_hash)
                    || args[1] == format!("0x{:x}", parent.number - 1),
                "wrong block {:?}",
                args[1]
            );
            if payout.contains(&a) {
                return Ok(
                    json!({"nonce":"0x0","balance":"0xde0b6b3a7640000","code_hash":*EMPTY_KECCAK_HASH}),
                );
            }
            Ok(match db.get_account_state(a)? {
                Some(account) => {
                    json!({"balance":account.balance,"nonce":format!("0x{:x}",account.nonce),"code_hash":account.code_hash})
                }
                None => Value::Null,
            })
        }
        "eth_getStorageAt" => {
            let address = serde_json::from_value(args[0].clone())?;
            let key: U256 = serde_json::from_value(args[1].clone())?;
            let value = db.get_storage_slot(address, H256(key.to_big_endian()))?;
            Ok(json!(value.unwrap_or_default()))
        }
        "rbuilder_getCodeByHash" => {
            let hash = serde_json::from_value(args[0].clone())?;
            // Includes verified bytecode preimages supplied for REVM.
            let code = r.db.get_account_code(hash)?;
            ensure!(code.hash == hash, "code hash mismatch");
            Ok(json!(alloy_primitives::hex::encode_prefixed(
                code.code_bytes()
            )))
        }
        "rbuilder_getBlockHash" => {
            let n = args[0]
                .as_str()
                .and_then(|s| s.strip_prefix("0x"))
                .context("height")?;
            Ok(json!(
                history
                    .get(&u64::from_str_radix(n, 16)?)
                    .context("unknown ancestor")?
            ))
        }
        _ => anyhow::bail!("unsupported provider call {}", req["method"]),
    }
}

pub(super) fn serve(r: &Replay, t: &Tape, path: String, directory: String) -> Result<()> {
    let history = ancestors(r, std::path::Path::new(&directory))?;
    let db = r.base.fork(&r.block)?;
    let input = describe(r, t)?;
    let listener = UnixListener::bind(path)?;
    println!("{input}");
    std::io::stdout().flush()?;
    let (init, _) = listener.accept()?;
    init.set_read_timeout(Some(Duration::from_secs(30)))?;
    let payout: [Address; 2] = serde_json::from_reader(init)?;
    ensure!(
        payout[0] != payout[1]
            && !payout.contains(&r.block.header.coinbase)
            && r.senders.iter().all(|a| !payout.contains(a)),
        "payout collision"
    );
    let (mut conn, _) = listener.accept()?;
    conn.set_read_timeout(Some(Duration::from_secs(30)))?;
    let reader = BufReader::new(conn.try_clone()?);
    for request in serde_json::Deserializer::from_reader(reader).into_iter::<Value>() {
        let req = request?;
        let result = query(r, &db, &payout, &history, &req)
            .with_context(|| format!("provider request {req}"))?;
        let response = json!({"jsonrpc":"2.0","id":req["id"],"result":result});
        writeln!(conn, "{response}")?;
    }
    Ok(())
}
