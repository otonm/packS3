//! The web page: keys for PBS, statistics and settings. There is no login.

use crate::config::{self, Config, Settings};
use crate::init::fingerprint;
use anyhow::Context;
use bytes::Bytes;
use http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use serde_json::json;
use std::convert::Infallible;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use store::{Reader, RealFs};
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore};
use tokio::time::{sleep, timeout};
use tokio_rustls::rustls::pki_types::CertificateDer;
use tokio_rustls::rustls::pki_types::pem::PemObject;

const PAGE: &str = include_str!("web.html");
const CONNECTIONS: usize = 32;
/// Time for one request and its answer.
const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BODY: usize = 64 << 10;
/// Endings of names that only exist in a local network.
const LOCAL: [&str; 6] = [
    ".local",
    ".lan",
    ".home",
    ".home.arpa",
    ".internal",
    ".localdomain",
];

pub(crate) struct Web {
    config_file: PathBuf,
    settings: Settings,
    port: u16,
    buckets: Vec<s3api::Bucket>,
    fingerprint: String,
    started: Instant,
    reader: Reader<RealFs>,
    /// Tells the server to start again with new settings.
    pub(crate) restart: Notify,
}

impl Web {
    pub(crate) fn new(
        config_file: PathBuf,
        config: &Config,
        port: u16,
        buckets: Vec<s3api::Bucket>,
        reader: Reader<RealFs>,
    ) -> anyhow::Result<Self> {
        let cert = CertificateDer::from_pem_file(&config.tls_cert);
        let cert = cert.with_context(|| config.tls_cert.display().to_string())?;
        Ok(Self {
            config_file,
            settings: Settings::of(config),
            port,
            buckets,
            fingerprint: fingerprint(&cert),
            started: Instant::now(),
            reader,
            restart: Notify::new(),
        })
    }

    pub(crate) async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        connections: &GracefulShutdown,
    ) {
        let free = Arc::new(Semaphore::new(CONNECTIONS));
        while let Ok(permit) = Arc::clone(&free).acquire_owned().await {
            let Ok((stream, _)) = listener.accept().await else {
                sleep(Duration::from_millis(100)).await;
                continue;
            };
            let web = Arc::clone(&self);
            let service = service_fn(move |request| {
                let web = Arc::clone(&web);
                async move { Ok::<_, Infallible>(web.reply(request).await) }
            });
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service);
            // Watched, so that the answer to saving is sent before the restart.
            let connection = connections.watch(connection);
            tokio::spawn(async move {
                let _ = timeout(TIMEOUT, connection).await;
                drop(permit);
            });
        }
    }

    async fn reply(self: Arc<Self>, request: Request<Incoming>) -> Response<Full<Bytes>> {
        if !is_local(request.headers()) {
            let text = "Open this page with the IP address of the server.\n";
            return answer(StatusCode::FORBIDDEN, "text/plain", text);
        }
        match (request.method(), request.uri().path()) {
            (&Method::GET, "/") => answer(StatusCode::OK, "text/html; charset=utf-8", PAGE),
            (&Method::GET, "/api/state") => {
                // Counting takes some milliseconds if there are millions of chunks.
                match tokio::task::spawn_blocking(move || self.state()).await {
                    Ok(state) => answer(StatusCode::OK, "application/json", state),
                    Err(_) => answer(StatusCode::INTERNAL_SERVER_ERROR, "text/plain", ""),
                }
            }
            (&Method::POST, "/api/settings") => self.save(request).await,
            _ => answer(StatusCode::NOT_FOUND, "text/plain", ""),
        }
    }

    fn state(&self) -> String {
        let stats = self.reader.stats();
        let usage: Vec<_> = self.reader.usage().iter().map(|bucket| {
            let datastores: Vec<_> = bucket.datastores.iter().map(|datastore| {
                json!({"name": datastore.name, "chunks": datastore.chunks, "bytes": datastore.bytes})
            }).collect();
            json!({
                "name": bucket.name, "objects": bucket.objects, "bytes": bucket.bytes,
                "datastores": datastores,
            })
        }).collect();
        let keys = self.buckets.iter().map(|bucket| {
            json!({
                "bucket": bucket.name,
                "access_key": bucket.access_key,
                "secret_key": bucket.secret_key.expose(),
            })
        });
        json!({
            "port": self.port,
            "keys": keys.collect::<Vec<_>>(),
            "fingerprint": self.fingerprint,
            "uptime": self.started.elapsed().as_secs(),
            "read_only": self.reader.is_read_only(),
            "damaged_reads": self.reader.damaged_reads(),
            "files": stats.segments,
            "file_bytes": stats.segment_bytes,
            "live_bytes": stats.live_bytes,
            "free_bytes": self.reader.free_bytes().ok(),
            "usage": usage,
            "settings": self.settings,
        })
        .to_string()
    }

    async fn save(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
        if !is_own_page(request.headers()) {
            return answer(StatusCode::FORBIDDEN, "text/plain", "refused\n");
        }
        let refuse = |why: String| answer(StatusCode::BAD_REQUEST, "text/plain", why);
        let body = match Limited::new(request.into_body(), MAX_BODY).collect().await {
            Ok(body) => body.to_bytes(),
            Err(error) => return refuse(error.to_string()),
        };
        let settings: Settings = match serde_json::from_slice(&body) {
            Ok(settings) => settings,
            Err(error) => return refuse(error.to_string()),
        };
        if let Err(error) = config::save(&self.config_file, &settings) {
            return refuse(format!("{error:#}"));
        }
        tracing::info!("settings changed on the web page");
        self.restart.notify_one();
        answer(StatusCode::OK, "text/plain", "")
    }
}

fn answer(status: StatusCode, kind: &'static str, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(kind));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let policy = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; \
                  connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(policy));
    response
}

fn header(headers: &HeaderMap, name: http::HeaderName) -> &str {
    let value = headers.get(name).and_then(|value| value.to_str().ok());
    value.unwrap_or_default()
}

/// Whether the page was opened by address or by a local name. The owner of any other name could
/// point it at this machine, and then read the keys with a website of theirs.
fn is_local(headers: &HeaderMap) -> bool {
    let host = header(headers, HOST).to_ascii_lowercase();
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => &host,
    };
    let address = name
        .strip_prefix('[')
        .and_then(|name| name.strip_suffix(']'));
    address.unwrap_or(name).parse::<IpAddr>().is_ok()
        || (!name.is_empty() && !name.contains('.'))
        || LOCAL.iter().any(|ending| name.ends_with(ending))
}

/// Whether a change comes from this page and not from another website.
fn is_own_page(headers: &HeaderMap) -> bool {
    let origin = header(headers, ORIGIN);
    let host = origin.split_once("://").map(|(_, host)| host);
    host.is_some_and(|host| host.eq_ignore_ascii_case(header(headers, HOST)))
        && header(headers, CONTENT_TYPE) == "application/json"
}
