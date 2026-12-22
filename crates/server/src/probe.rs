//! `pbs-s3d probe`: checks what the store assumes about a share.
#![allow(dead_code, unused_variables, reason = "stub")]
use std::io;
use std::net::TcpListener;
use std::path::Path;
use std::time::Duration;
use store::Vfs;

#[derive(clap::Subcommand)]
pub(crate) enum Command {}

pub(crate) fn run(command: Command) -> anyhow::Result<()> {
    match command {}
}

#[derive(Debug, Clone, Copy)]
struct Pattern {
    record_len: usize,
    per_file: u64,
}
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
struct BenchResult {
    elapsed: Duration,
    syncs: Vec<Duration>,
}
fn file_name(run: u64, file: u64) -> String {
    String::new()
}
fn write_records(
    fs: &impl Vfs,
    pattern: Pattern,
    run: u64,
    limit: Option<u64>,
    report: &mut dyn FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    Ok(())
}
fn verify(fs: &impl Vfs, pattern: Pattern, acks: &[Ack]) -> io::Result<Vec<Problem>> {
    Ok(Vec::new())
}
fn parse_log(text: &str) -> anyhow::Result<Vec<Ack>> {
    Ok(Vec::new())
}
fn collect(listener: &TcpListener, log: &Path) -> io::Result<()> {
    Ok(())
}
fn bench(fs: &impl Vfs, batch: usize, count: usize) -> io::Result<BenchResult> {
    Err(io::ErrorKind::Unsupported.into())
}
fn reads_unlinked_file(fs: &impl Vfs) -> io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
