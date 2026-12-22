//! Measures a running server with the requests of PBS: backup, restore and garbage collection.
//!
//! Works only below a prefix of its own and removes everything at the end.
#![allow(
    clippy::print_stdout,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::cast_precision_loss,
    clippy::indexing_slicing,
    reason = "a measuring tool for developers"
)]

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use clap::Parser;
use http::Method;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};
use testkit::{Connection, S3Client};

#[derive(Parser, Clone)]
struct Args {
    /// Address and port of the server.
    #[arg(long)]
    address: String,
    #[arg(long)]
    fingerprint: String,
    #[arg(long, env = "ACCESS_KEY")]
    access_key: String,
    #[arg(long, env = "SECRET_KEY")]
    secret_key: String,
    #[arg(long, default_value = "us-west-1")]
    region: String,
    #[arg(long, default_value = "pbs")]
    bucket: String,
    /// Numbers of parallel connections to try, one after the other.
    #[arg(long, value_delimiter = ',', default_value = "1,4,16")]
    connections: Vec<usize>,
    /// Seconds of uploading for each of them.
    #[arg(long, default_value_t = 15)]
    seconds: u64,
    /// Size of a chunk. The default is what PBS sends for a virtual disk.
    #[arg(long, default_value_t = (4 << 20) + 12)]
    size: usize,
}

struct Load {
    args: Args,
    /// Half random, half zeros. Every chunk gets its number in each block.
    pattern: Vec<u8>,
    prefix: String,
    next: AtomicU64,
}

impl Load {
    fn new(args: Args) -> Result<Self> {
        let seed = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
        let mut state = seed.as_secs() | 1;
        let mut pattern = vec![0; args.size];
        for part in pattern[..args.size / 2].chunks_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            part.copy_from_slice(&state.to_le_bytes()[..part.len()]);
        }
        Ok(Self {
            args,
            pattern,
            prefix: format!("pbs-load-{}/", seed.as_secs()),
            next: AtomicU64::new(0),
        })
    }

    async fn connect(&self) -> Result<Connection> {
        let client = S3Client {
            access_key: self.args.access_key.clone(),
            secret_key: self.args.secret_key.clone(),
            region: self.args.region.clone(),
            host: self.args.address.clone(),
            announced_length: None,
        };
        let connection = Connection::open(&self.args.address, &self.args.fingerprint, client);
        connection.await.context("cannot connect")
    }

    fn key(&self, n: u64) -> String {
        // Spread like real digests, but never the same for two numbers.
        let digest = format!("{:016x}", n.wrapping_mul(0x9e37_79b9_7f4a_7c15)).repeat(4);
        format!("{}.chunks/{}/{digest}", self.prefix, &digest[..4])
    }

    fn body(&self, n: u64) -> Bytes {
        let mut body = self.pattern.clone();
        for block in body.chunks_mut(4096) {
            let len = block.len().min(8);
            block[..len].copy_from_slice(&n.to_le_bytes()[..len]);
        }
        body.into()
    }

    fn path(&self, n: u64) -> String {
        format!("/{}/{}", self.args.bucket, self.key(n))
    }

    /// Uploads until the time is over. Returns the time of each request.
    async fn upload(self: Arc<Self>, end: Instant) -> Result<Vec<Duration>> {
        let mut connection = self.connect().await?;
        let mut times = Vec::new();
        while Instant::now() < end {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            let body = self.body(n);
            let start = Instant::now();
            let reply = connection.put(&self.path(n), body).await?;
            ensure!(reply.status == 200, "upload: {}", reply.status);
            times.push(start.elapsed());
        }
        Ok(times)
    }

    /// Downloads chunks and compares them.
    async fn download(
        self: Arc<Self>,
        next: Arc<AtomicU64>,
        end: Instant,
    ) -> Result<Vec<Duration>> {
        let mut connection = self.connect().await?;
        let mut times = Vec::new();
        loop {
            let n = next.fetch_add(1, Ordering::Relaxed);
            if n >= self.next.load(Ordering::Relaxed) || Instant::now() >= end {
                return Ok(times);
            }
            let start = Instant::now();
            let path = self.path(n);
            let reply = connection.try_send(Method::GET, &path, &[], "").await?;
            times.push(start.elapsed());
            ensure!(reply.status == 200, "download: {}", reply.status);
            ensure!(
                reply.body == self.body(n),
                "chunk {n} has the wrong content"
            );
        }
    }

    /// Lists everything below the prefix.
    async fn list(&self, connection: &mut Connection) -> Result<Vec<String>> {
        let path = format!("/{}/", self.args.bucket);
        let mut keys = Vec::new();
        let mut token = String::new();
        loop {
            let mut query = vec![("list-type", "2"), ("prefix", &*self.prefix)];
            if !token.is_empty() {
                query.push(("continuation-token", &token));
            }
            let reply = connection.send(Method::GET, &path, &query, &[], Bytes::new());
            let reply = reply.await?;
            ensure!(reply.status == 200, "listing: {}", reply.status);
            let text = std::str::from_utf8(&reply.body)?;
            keys.extend(values(text, "Key").map(ToOwned::to_owned));
            let next = values(text, "NextContinuationToken").next();
            match next {
                Some(next) => next.clone_into(&mut token),
                None => return Ok(keys),
            }
        }
    }

    async fn delete(&self, connection: &mut Connection, keys: &[String]) -> Result<()> {
        let path = format!("/{}/", self.args.bucket);
        for keys in keys.chunks(100) {
            let keys = keys.join("</Key></Object><Object><Key>");
            let body = format!("<Delete><Object><Key>{keys}</Key></Object></Delete>");
            let reply = connection.send(Method::POST, &path, &[("delete", "")], &[], body.into());
            let reply = reply.await?;
            ensure!(reply.status == 200, "deleting: {}", reply.status);
        }
        Ok(())
    }
}

fn values<'a>(text: &'a str, name: &str) -> impl Iterator<Item = &'a str> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let mut rest = text;
    std::iter::from_fn(move || {
        let (_, from) = rest.split_once(&open)?;
        let (value, after) = from.split_once(&close)?;
        rest = after;
        Some(value)
    })
}

fn report(what: &str, connections: usize, size: usize, start: Instant, mut times: Vec<Duration>) {
    let seconds = start.elapsed().as_secs_f64();
    times.sort_unstable();
    let at = |percent: usize| {
        let time = times.get(times.len() * percent / 100).or(times.last());
        time.map_or(0.0, |time| time.as_secs_f64() * 1000.0)
    };
    let count = times.len() as f64;
    let rate = count * size as f64 / seconds / 1e6;
    let (half, most, all) = (at(50), at(99), at(100));
    println!(
        "{what:<9} {connections:>3} connections  {rate:>7.1} MB/s  {:>7.0} chunks/s  \
         ms per chunk: half {half:.0}, 99 % {most:.0}, all {all:.0}",
        count / seconds
    );
}

async fn join(tasks: Vec<tokio::task::JoinHandle<Result<Vec<Duration>>>>) -> Result<Vec<Duration>> {
    let mut all = Vec::new();
    for task in tasks {
        all.extend(task.await??);
    }
    Ok(all)
}

async fn measure(load: &Arc<Load>) -> Result<()> {
    let time = Duration::from_secs(load.args.seconds);
    let size = load.args.size;
    for &count in &load.args.connections {
        let start = Instant::now();
        let tasks = (0..count).map(|_| tokio::spawn(Arc::clone(load).upload(start + time)));
        let times = join(tasks.collect()).await?;
        report("upload", count, size, start, times);
    }
    let next = Arc::new(AtomicU64::new(0));
    for &count in &load.args.connections {
        let start = Instant::now();
        let task = || Arc::clone(load).download(Arc::clone(&next), start + time);
        let tasks = (0..count).map(|_| tokio::spawn(task()));
        let times = join(tasks.collect()).await?;
        if times.is_empty() {
            println!("download: everything was read already, upload for longer");
            break;
        }
        report("download", count, size, start, times);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let load = Arc::new(Load::new(Args::parse())?);
    println!("objects are below {}", load.prefix);
    let result = measure(&load).await;
    // Also after an error, so that nothing stays behind.
    let mut connection = load.connect().await?;
    let start = Instant::now();
    let keys = load.list(&mut connection).await?;
    let listed = start.elapsed().as_secs_f64();
    println!("listed {} chunks in {listed:.2} s", keys.len());
    let start = Instant::now();
    load.delete(&mut connection, &keys).await?;
    let deleted = start.elapsed().as_secs_f64();
    println!("deleted them in {deleted:.2} s, 100 at a time");
    ensure!(
        load.list(&mut connection).await?.is_empty(),
        "not all were deleted"
    );
    result
}
