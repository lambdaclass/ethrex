#![forbid(unsafe_code)]

use clap::Parser;

fn main() -> anyhow::Result<()> {
    ethrex_clone::CloneCommand::parse().run()
}
