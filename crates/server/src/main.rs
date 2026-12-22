//! `pbs-s3d`: an S3 server for Proxmox Backup Server.

mod admin;
mod config;
mod init;
mod probe;
mod progress;
mod serve;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tracing::level_filters::LevelFilter;

/// The allocator of musl is slow with several threads.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "pbs-s3d", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create an empty store, credentials and a certificate.
    Init {
        #[arg(long)]
        config: PathBuf,
    },
    /// Run the server.
    Serve {
        #[arg(long)]
        config: PathBuf,
        /// Start although segments or the delete log are missing. The missing data is given up
        /// for good, even if its disk comes back later.
        #[arg(long)]
        accept_missing_segments: bool,
        /// off, error, warn, info, debug or trace.
        #[arg(long, default_value_t = LevelFilter::INFO)]
        log_level: LevelFilter,
    },
    /// Ask a running server whether it works.
    Healthcheck {
        /// Its `admin_port`.
        #[arg(long, default_value_t = config::ADMIN_PORT)]
        port: u16,
    },
    /// Test whether a share is safe and fast enough to hold a store.
    #[command(subcommand)]
    Probe(probe::Command),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Init { config } => init::run(&config::Config::load(&config)?),
        Command::Serve {
            config,
            accept_missing_segments,
            log_level,
        } => {
            tracing_subscriber::fmt()
                .with_max_level(log_level)
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .init();
            serve::run(&config::Config::load(&config)?, accept_missing_segments)
        }
        Command::Healthcheck { port } => admin::healthcheck(port),
        Command::Probe(command) => probe::run(command),
    }
}

/// The only place that writes to standard output.
#[allow(clippy::print_stdout, reason = "command line output")]
fn say(line: &str) {
    println!("{line}");
}
