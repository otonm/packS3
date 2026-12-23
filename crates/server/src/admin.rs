//! Health and metrics, on 127.0.0.1 only.

use anyhow::{Context, ensure};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;
use store::{Reader, RealFs};
use tokio::net::TcpListener;

const TIMEOUT: Duration = Duration::from_secs(5);

/// Counts replies by method and status.
#[derive(Default)]
pub(crate) struct Requests(Mutex<BTreeMap<(&'static str, u16), u64>>);

impl Requests {
    pub(crate) fn count(&self, method: &Method, status: StatusCode) {
        // Anybody can invent methods.
        let method = match method.as_str() {
            "GET" => "GET",
            "HEAD" => "HEAD",
            "PUT" => "PUT",
            "POST" => "POST",
            "DELETE" => "DELETE",
            _ => "other",
        };
        let mut counts = self.0.lock();
        let count = counts.entry((method, status.as_u16()));
        let count = count.or_default();
        *count = count.saturating_add(1);
    }
}

pub(crate) async fn serve(
    listener: TcpListener,
    reader: Reader<RealFs>,
    requests: Arc<Requests>,
) -> Infallible {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let (reader, requests) = (reader.clone(), Arc::clone(&requests));
        let service = service_fn(move |request| {
            let reply = reply(&request, &reader, &requests);
            async move { Ok::<_, Infallible>(reply) }
        });
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .serve_connection(TokioIo::new(stream), service);
        tokio::spawn(connection);
    }
}

fn reply<B>(
    request: &Request<B>,
    reader: &Reader<RealFs>,
    requests: &Requests,
) -> Response<Full<Bytes>> {
    let (status, text) = match request.uri().path() {
        "/healthz" if reader.is_read_only() => {
            let text = "the store is read-only, see the log\n";
            (StatusCode::SERVICE_UNAVAILABLE, text.to_owned())
        }
        "/healthz" => (StatusCode::OK, "ok\n".to_owned()),
        "/metrics" => (StatusCode::OK, metrics(reader, requests)),
        _ => (StatusCode::NOT_FOUND, String::new()),
    };
    let mut response = Response::new(Full::from(text));
    *response.status_mut() = status;
    response
}

fn metrics(reader: &Reader<RealFs>, requests: &Requests) -> String {
    let stats = reader.stats();
    let mut out = String::from("# TYPE packs3_requests_total counter\n");
    for ((method, status), count) in &*requests.0.lock() {
        let labels = format!("method=\"{method}\",status=\"{status}\"");
        // Writing to a string cannot fail.
        let _ = writeln!(out, "packs3_requests_total{{{labels}}} {count}");
    }
    let mut add = |name: &str, kind: &str, value: &dyn std::fmt::Display| {
        let _ = writeln!(out, "# TYPE packs3_{name} {kind}\npacks3_{name} {value}");
    };
    let read_only = u8::from(reader.is_read_only());
    add("batches_total", "counter", &stats.batches);
    add("operations_total", "counter", &stats.operations);
    let commit = stats.commit_time.as_secs_f64();
    add("commit_seconds_total", "counter", &commit);
    let sync = stats.sync_time.as_secs_f64();
    add("sync_seconds_total", "counter", &sync);
    add("compactions_total", "counter", &stats.compactions);
    add("objects", "gauge", &reader.object_count());
    add("segments", "gauge", &stats.segments);
    add("segment_bytes", "gauge", &stats.segment_bytes);
    add("live_bytes", "gauge", &stats.live_bytes);
    add("damaged_reads_total", "counter", &reader.damaged_reads());
    add("read_only", "gauge", &read_only);
    out
}

/// Fails unless a server on this machine says that it works.
pub(crate) fn healthcheck(port: u16) -> anyhow::Result<()> {
    let address = (Ipv4Addr::LOCALHOST, port).into();
    let mut stream =
        std::net::TcpStream::connect_timeout(&address, TIMEOUT).with_context(|| {
            format!("no server answers on {address}: it is not running or still starting")
        })?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    let last = reply.lines().last().unwrap_or_default();
    ensure!(
        reply.starts_with("HTTP/1.1 200 "),
        "the server is running, but reports: {last}"
    );
    Ok(())
}
