//! Keeps the pools of a `quotePools` subscription, and routes in them without asking the node.
//!
//! ```sh
//! echo '{"jsonrpc":"2.0","id":1,"method":"eth_subscribe","params":["quotePools"]}' |
//!   websocat -n -B 100000000 ws://127.0.0.1:8546 |
//!   cargo run --release -p ethrex-quote --example follow -- TOKEN_IN TOKEN_OUT AMOUNT_IN
//! ```

use ethrex_quote::stream::{Book, Update};
use serde::Deserialize;
use std::{
    error::Error,
    io::{BufRead, stdin},
    time::Instant,
};

#[derive(Deserialize)]
struct Message {
    /// Not there in the answer to the request.
    params: Option<Params>,
}

#[derive(Deserialize)]
struct Params {
    result: Update,
}

fn token(text: &str) -> Result<[u8; 20], Box<dyn Error>> {
    let digits = text.trim_start_matches("0x");
    let number = u128::from_str_radix(digits.get(8..).ok_or("short address")?, 16)?;
    let mut token = [0; 20];
    token[..4].copy_from_slice(&u32::from_str_radix(&digits[..8], 16)?.to_be_bytes());
    token[4..].copy_from_slice(&number.to_be_bytes());
    Ok(token)
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [token_in, token_out, amount] = &args[..] else {
        return Err("expected TOKEN_IN TOKEN_OUT AMOUNT_IN".into());
    };
    let (token_in, token_out) = (token(token_in)?, token(token_out)?);
    let amount: u128 = amount.parse()?;
    let mut book = Book::default();
    for line in stdin().lock().lines() {
        let line = line?;
        let started = Instant::now();
        let message: Message = serde_json::from_str(&line)?;
        let Some(params) = message.params else {
            println!("{line}");
            continue;
        };
        book.apply(params.result)?;
        let applied = started.elapsed();
        if !book.complete() {
            continue;
        }
        let started = Instant::now();
        let route = book.route(token_in, token_out, amount, 0.0);
        println!(
            "block {} pools {} bytes {} applied in {applied:?}, routed in {:?}: out {} in {} legs",
            book.block().map_or(0, |(number, _)| number),
            book.pools().len(),
            line.len(),
            started.elapsed(),
            route.as_ref().map_or(0, |route| route.amount_out),
            route.as_ref().map_or(0, |route| route.legs.len()),
        );
    }
    Ok(())
}
