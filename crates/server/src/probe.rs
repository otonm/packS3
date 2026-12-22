//! `pbs-s3d probe`: checks what the store assumes about a share.
//!
//! `write` creates records the way the store does and reports each one to a collector on another
//! machine once it should be durable. After the machine under test was stopped, `verify` looks
//! for reported records that did not survive.

use crate::say;
use anyhow::{Context, bail};
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use store::{RealFs, Vfs, VfsFile};

const MIB: usize = 1024 * 1024;
const MAGIC: &[u8; 8] = b"PBSPROBE";
const HEADER_LEN: usize = 32;
const PATTERN: Pattern = Pattern {
    record_len: MIB,
    per_file: 64,
};

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Run on another machine: log every record the writer reports as durable.
    Collect {
        /// Address to listen on, for example 0.0.0.0:9555.
        #[arg(long)]
        listen: String,
        /// File to append to.
        #[arg(long)]
        log: PathBuf,
    },
    /// Write records until stopped, reporting each to the collector.
    Write {
        #[arg(long)]
        dir: PathBuf,
        /// Address of the collector.
        #[arg(long)]
        collector: String,
    },
    /// Check that every logged record is intact.
    Verify {
        #[arg(long)]
        dir: PathBuf,
        /// The collector's log.
        #[arg(long)]
        log: PathBuf,
    },
    /// Check directory sync, file locks and reading deleted files.
    Caps {
        #[arg(long)]
        dir: PathBuf,
    },
    /// Measure throughput and sync latency.
    Bench {
        #[arg(long)]
        dir: PathBuf,
        /// Data to write per batch size, in MiB.
        #[arg(long, default_value_t = 1024)]
        mib: usize,
    },
    #[command(hide = true)]
    TryLock {
        #[arg(long)]
        dir: PathBuf,
    },
}

pub(crate) fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Collect { listen, log } => {
            let listener = TcpListener::bind(&listen).with_context(|| listen.clone())?;
            say(&format!(
                "listening on {listen}, logging to {}",
                log.display()
            ));
            Ok(collect(&listener, &log)?)
        }
        Command::Write { dir, collector } => run_write(&dir, &collector),
        Command::Verify { dir, log } => run_verify(&dir, &log),
        Command::Caps { dir } => run_caps(&dir),
        Command::Bench { dir, mib } => run_bench(&dir, mib),
        Command::TryLock { dir } => {
            let free = RealFs::new(&dir)
                .open_read(Path::new(LOCK_FILE))?
                .try_lock()?;
            say(if free { "free" } else { "held" });
            Ok(())
        }
    }
}

/// How records are laid out in files.
#[derive(Debug, Clone, Copy)]
struct Pattern {
    record_len: usize,
    per_file: u64,
}

impl Pattern {
    /// File number and byte offset of a record.
    fn position(self, number: u64) -> io::Result<(u64, u64)> {
        let too_large = || io::Error::from(ErrorKind::FileTooLarge);
        let file = number.checked_div(self.per_file).ok_or_else(too_large)?;
        let slot = number.checked_rem(self.per_file).ok_or_else(too_large)?;
        let len = u64::try_from(self.record_len).map_err(|_| too_large())?;
        Ok((file, slot.checked_mul(len).ok_or_else(too_large)?))
    }
}

/// A record the writer reported as durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ack {
    run: u64,
    number: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProblemKind {
    Missing,
    Damaged,
}

#[derive(Debug, PartialEq, Eq)]
struct Problem {
    ack: Ack,
    kind: ProblemKind,
}

fn file_name(run: u64, file: u64) -> String {
    format!("probe-{run}-{file:010}.bin")
}

/// Fills `buf` with data that does not compress, different for every seed.
fn fill_random(buf: &mut [u8], seed: u64) {
    let mut state = seed;
    for chunk in buf.chunks_mut(8) {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        for (to, from) in chunk.iter_mut().zip(z.to_le_bytes()) {
            *to = from;
        }
    }
}

/// Magic, run, number, checksum of everything else, padding, then random data.
fn record(ack: Ack, len: usize) -> Vec<u8> {
    let mut body = vec![0; len.saturating_sub(HEADER_LEN)];
    fill_random(&mut body, ack.run.rotate_left(32) ^ ack.number);
    let head = [*MAGIC, ack.run.to_le_bytes(), ack.number.to_le_bytes()].concat();
    let sum = crc32c::crc32c_append(crc32c::crc32c(&head), &body);
    [&head, &sum.to_le_bytes()[..], &[0; 4], &body].concat()
}

fn write_records(
    fs: &impl Vfs,
    pattern: Pattern,
    run: u64,
    limit: Option<u64>,
    report: &mut dyn FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    let mut open = None;
    for number in 0..limit.unwrap_or(u64::MAX) {
        let (file, offset) = pattern.position(number)?;
        let handle = match open.take() {
            Some(handle) if offset > 0 => handle,
            _ => {
                let handle = fs.create_new(Path::new(&file_name(run, file)))?;
                handle.sync_all()?;
                fs.sync_dir(Path::new(""))?;
                handle
            }
        };
        let data = record(Ack { run, number }, pattern.record_len);
        handle.write_all_vectored_at(&[&data], offset)?;
        handle.sync_all()?;
        report(number)?;
        open = Some(handle);
    }
    Ok(())
}

fn verify(fs: &impl Vfs, pattern: Pattern, acks: &[Ack]) -> io::Result<Vec<Problem>> {
    let mut problems = Vec::new();
    let mut found = vec![0; pattern.record_len];
    for &ack in acks {
        let (file, offset) = pattern.position(ack.number)?;
        let read = fs
            .open_read(Path::new(&file_name(ack.run, file)))
            .and_then(|f| f.read_exact_at(&mut found, offset));
        let kind = match read {
            Ok(()) if found == record(ack, pattern.record_len) => continue,
            Ok(()) => ProblemKind::Damaged,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::UnexpectedEof) => {
                ProblemKind::Missing
            }
            Err(e) => return Err(e),
        };
        problems.push(Problem { ack, kind });
    }
    Ok(problems)
}

/// Reads a collector log. A last line without a line break was cut off and is ignored.
fn parse_log(text: &str) -> anyhow::Result<Vec<Ack>> {
    let complete = text.rsplit_once('\n').map_or("", |(lines, _)| lines);
    let parse = |line: &str| {
        let (run, number) = line.split_once(' ')?;
        Some(Ack {
            run: run.parse().ok()?,
            number: number.parse().ok()?,
        })
    };
    complete
        .lines()
        .map(|line| parse(line).with_context(|| format!("not a log line: {line:?}")))
        .collect()
}

/// Accepts writers for ever and logs every complete line they send.
fn collect(listener: &TcpListener, log: &Path) -> io::Result<()> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;
    let log = Mutex::new(log);
    std::thread::scope(|scope| {
        for stream in listener.incoming() {
            let stream = stream?;
            let log = &log;
            scope.spawn(move || match collect_one(stream, log) {
                Ok(count) => say(&format!("writer disconnected after {count} records")),
                Err(e) => say(&format!("writer lost: {e}")),
            });
        }
        Ok(())
    })
}

fn collect_one(stream: TcpStream, log: &Mutex<std::fs::File>) -> io::Result<u64> {
    say(&format!("writer connected from {}", stream.peer_addr()?));
    let mut reader = BufReader::new(stream);
    let mut count = 0_u64;
    let mut line = String::new();
    while reader.read_line(&mut line)? > 0 && line.ends_with('\n') {
        parse_log(&line).map_err(io::Error::other)?;
        let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
        log.write_all(line.as_bytes())?;
        count = count.saturating_add(1);
        line.clear();
    }
    Ok(count)
}

fn run_write(dir: &Path, collector: &str) -> anyhow::Result<()> {
    let run = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let mut stream = TcpStream::connect(collector).with_context(|| collector.to_owned())?;
    stream.set_nodelay(true)?;
    say(&format!("run {run}: writing until stopped"));
    write_records(&RealFs::new(dir), PATTERN, run, None, &mut |number| {
        stream.write_all(format!("{run} {number}\n").as_bytes())
    })?;
    Ok(())
}

fn run_verify(dir: &Path, log: &Path) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(log).with_context(|| log.display().to_string())?;
    let acks = parse_log(&text)?;
    if acks.is_empty() {
        bail!("the log contains no records, so there is nothing to verify");
    }
    let problems = verify(&RealFs::new(dir), PATTERN, &acks)?;
    for Problem { ack, kind } in &problems {
        say(&format!("run {} record {}: {kind:?}", ack.run, ack.number));
    }
    let mut runs: Vec<_> = acks.iter().map(|ack| ack.run).collect();
    runs.sort_unstable();
    runs.dedup();
    say(&format!(
        "{} acknowledged records in {} runs, {} missing or damaged",
        acks.len(),
        runs.len(),
        problems.len()
    ));
    if !problems.is_empty() {
        bail!("FAILED: this share lost acknowledged data");
    }
    say("PASSED");
    Ok(())
}

const LOCK_FILE: &str = "probe-lock";

fn reads_unlinked_file(fs: &impl Vfs) -> io::Result<bool> {
    let path = Path::new("probe-unlinked");
    let file = fs.create_new(path)?;
    file.write_all_vectored_at(&[MAGIC], 0)?;
    file.sync_all()?;
    let reader = fs.open_read(path)?;
    fs.unlink(path)?;
    fs.sync_dir(Path::new(""))?;
    let mut found = [0; 8];
    Ok(reader.read_exact_at(&mut found, 0).is_ok() && found == *MAGIC)
}

/// Whether a second process is refused a lock that this one holds.
fn lock_excludes_other_process(dir: &Path) -> anyhow::Result<bool> {
    let fs = RealFs::new(dir);
    let path = Path::new(LOCK_FILE);
    let file = fs.create_new(path)?;
    let mine = file.try_lock();
    let other = std::process::Command::new(std::env::current_exe()?)
        .args(["probe", "try-lock", "--dir"])
        .arg(dir)
        .output();
    fs.unlink(path)?;
    let other = other?;
    if !other.status.success() {
        bail!("{}", String::from_utf8_lossy(&other.stderr).trim());
    }
    Ok(mine? && other.stdout == b"held\n")
}

fn run_caps(dir: &Path) -> anyhow::Result<()> {
    let fs = RealFs::new(dir);
    let checks = [
        (
            "directory sync",
            fs.sync_dir(Path::new(""))
                .map(|()| true)
                .map_err(Into::into),
        ),
        ("lock between processes", lock_excludes_other_process(dir)),
        (
            "reading a deleted file",
            reads_unlinked_file(&fs).map_err(Into::into),
        ),
    ];
    let mut failed = false;
    for (name, result) in checks {
        failed |= !matches!(result, Ok(true));
        say(&match result {
            Ok(true) => format!("{name}: works"),
            Ok(false) => format!("{name}: DOES NOT WORK"),
            Err(e) => format!("{name}: FAILED: {e}"),
        });
    }
    if failed {
        bail!("this share lacks something the store needs");
    }
    Ok(())
}

struct BenchResult {
    elapsed: Duration,
    syncs: Vec<Duration>,
}

/// Appends `count` batches to one file, syncing after each.
fn bench(fs: &impl Vfs, batch: usize, count: usize) -> io::Result<BenchResult> {
    let path = Path::new("probe-bench");
    let mut data = vec![0; batch];
    fill_random(&mut data, 1);
    let file = fs.create_new(path)?;
    fs.sync_dir(Path::new(""))?;
    let measure = || {
        let start = Instant::now();
        let mut syncs = Vec::with_capacity(count);
        let mut offset = 0_u64;
        for _ in 0..count {
            file.write_all_vectored_at(&[&data], offset)?;
            let sync = Instant::now();
            file.sync_all()?;
            syncs.push(sync.elapsed());
            offset = offset.saturating_add(u64::try_from(batch).map_err(io::Error::other)?);
        }
        Ok(BenchResult {
            elapsed: start.elapsed(),
            syncs,
        })
    };
    let result = measure();
    fs.unlink(path)?;
    result
}

fn run_bench(dir: &Path, mib: usize) -> anyhow::Result<()> {
    let fs = RealFs::new(dir);
    say("batch      MiB/s   sync median      p99      max (ms)");
    for batch in [1_usize, 4, 16, 32] {
        let count = mib.div_ceil(batch).max(1);
        let mut result = bench(&fs, batch.saturating_mul(MIB), count)?;
        result.syncs.sort_unstable();
        let percentile = |p: usize| {
            let last = count.saturating_sub(1);
            let index = last.saturating_mul(p).div_ceil(100);
            result.syncs.get(index).map_or(0, Duration::as_millis)
        };
        let millis = result.elapsed.as_millis().max(1);
        let written = u128::try_from(count.saturating_mul(batch))?;
        let speed = written.saturating_mul(1000).div_euclid(millis);
        say(&format!(
            "{batch:>2} MiB  {speed:>8}   {:>11} {:>8} {:>8}",
            percentile(50),
            percentile(99),
            percentile(100)
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
