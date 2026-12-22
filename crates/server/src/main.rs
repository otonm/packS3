//! `pbs-s3d`: an S3 server for Proxmox Backup Server.

mod probe;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "pbs-s3d", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Test whether a share is safe and fast enough to hold a store.
    #[command(subcommand)]
    Probe(probe::Command),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Probe(command) => probe::run(command),
    }
}

/// The only place that writes to standard output.
#[allow(clippy::print_stdout, reason = "command line output")]
fn say(line: &str) {
    println!("{line}");
}
