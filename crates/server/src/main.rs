//! `packs3`: an S3 server for Proxmox Backup Server and Home Assistant.

mod admin;
mod config;
mod init;
mod progress;
mod serve;
mod web;

use anyhow::Context;
use clap::{Parser, Subcommand};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Parser)]
#[command(name = "packs3", version, about)]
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
    /// Run the server. The first start creates everything that is missing.
    Serve {
        #[arg(long)]
        config: PathBuf,
        /// Start although segments or the delete log are missing. The missing data is given up
        /// for good, even if its disk comes back later.
        #[arg(long)]
        accept_missing_segments: bool,
        /// off, error, warn, info, debug or trace.
        #[arg(long, env = "PACKS3_LOG_LEVEL", default_value_t = LevelFilter::INFO)]
        log_level: LevelFilter,
    },
    /// Read everything in a store that is not in use, and list what is damaged. Changes nothing.
    Fsck {
        #[arg(long)]
        config: PathBuf,
    },
    /// Ask a running server whether it works.
    Healthcheck {
        /// Takes the port from this file.
        #[arg(long, conflicts_with = "port")]
        config: Option<PathBuf>,
        /// Its `admin_port`.
        #[arg(long, default_value_t = config::ADMIN_PORT)]
        port: u16,
    },
}

fn main() -> anyhow::Result<()> {
    let command = Cli::parse().command;
    // Set in the container image.
    if let Ok(user) = std::env::var("PACKS3_USER")
        && std::fs::metadata("/proc/self")?.uid() == 0
    {
        return drop_root(&command, &user);
    }
    match command {
        Command::Init { config } => init::run(&config::Config::load(&config)?),
        Command::Serve {
            config,
            accept_missing_segments,
            log_level,
        } => {
            start_logging(log_level);
            match serve::run(&config, accept_missing_segments).map_err(explain)? {
                serve::End::Stop => Ok(()),
                serve::End::Restart => restart(),
            }
        }
        Command::Fsck { config } => fsck(&config::Config::load(&config)?),
        Command::Healthcheck { config, port } => {
            let config = config.map(|path| config::Config::load(&path)).transpose()?;
            admin::healthcheck(config.map_or(port, |config| config.admin_port))
        }
    }
}

/// Goes on as another user, given as `<uid>:<gid>`. Docker creates missing folders for root, so
/// the server gives them to that user first.
fn drop_root(command: &Command, user: &str) -> anyhow::Result<()> {
    let ids = user.split_once(':');
    let ids = ids.and_then(|(uid, gid)| Some((uid.parse().ok()?, gid.parse().ok()?)));
    // Going on as root would end up here again.
    let (uid, gid): (u32, u32) = ids.filter(|(uid, _)| *uid != 0).with_context(|| {
        format!("PACKS3_USER must be <uid>:<gid> and not root, but is {user:?}")
    })?;
    if let Command::Serve { config, .. } = command {
        init::hand_over(config, uid, gid)?;
    }
    let error = std::process::Command::new(std::env::current_exe()?)
        .args(std::env::args_os().skip(1))
        .uid(uid)
        .gid(gid)
        .exec();
    Err(error).with_context(|| {
        format!(
            "cannot switch to user {user}: the container needs the capabilities SETUID and SETGID"
        )
    })
}

/// Says who needs access if a file or folder cannot be used.
fn explain(error: anyhow::Error) -> anyhow::Error {
    let denied = error.chain().any(|cause| {
        let cause = cause.downcast_ref::<std::io::Error>();
        cause.is_some_and(|cause| cause.kind() == std::io::ErrorKind::PermissionDenied)
    });
    match std::fs::metadata("/proc/self") {
        Ok(process) if denied => error.context(format!(
            "access denied: this program runs as user {}:{}, which must be able to read and write \
             the data and config folders and everything in them",
            process.uid(),
            process.gid()
        )),
        _ => error,
    }
}

/// Replaces this process by a new one with the same arguments. A container keeps running.
fn restart() -> anyhow::Result<()> {
    let error = std::process::Command::new(std::env::current_exe()?)
        .args(std::env::args_os().skip(1))
        .exec();
    Err(error).context("cannot start again")
}

fn fsck(config: &config::Config) -> anyhow::Result<()> {
    let mut problems = 0_u64;
    let objects = store::fsck(
        store::RealFs::new(&config.data_dir),
        &mut |finding| match finding {
            store::Finding::Problem(text) => {
                problems = problems.saturating_add(1);
                say(&text);
            }
            store::Finding::Unfinished(text) => {
                say(&format!("{text} (normal after a crash, otherwise damage)"));
            }
        },
    )?;
    say(&format!("{objects} objects, {problems} problems"));
    anyhow::ensure!(
        problems == 0,
        "the store is damaged, see the {problems} problems above"
    );
    Ok(())
}

fn start_logging(level: LevelFilter) {
    // s3s reports every refused request as an error, which would let anybody fill the log.
    let s3s = if level >= LevelFilter::DEBUG {
        level
    } else {
        LevelFilter::OFF
    };
    let filter = Targets::new().with_default(level).with_target("s3s", s3s);
    let log = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false);
    tracing_subscriber::registry()
        .with(log.with_filter(filter))
        .init();
}

/// The only place that writes to standard output.
#[allow(clippy::print_stdout, reason = "command line output")]
fn say(line: &str) {
    println!("{line}");
}
