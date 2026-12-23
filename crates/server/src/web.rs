//! The web page: keys, certificate, statistics and settings. There is no login.

use crate::config::{self, Config, Credentials, Settings};
use crate::init::{fingerprint, replace_certificate};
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
use parking_lot::Mutex;
use s3api::Objects;
use serde::de::DeserializeOwned;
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
use tokio_rustls::rustls::client::verify_server_name;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::server::ParsedCertificate;

const PAGE: &str = include_str!("web.html");
const ICON: &str = include_str!("icon.svg");
const CONNECTIONS: usize = 32;
/// Time for one request and its answer.
const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BODY: usize = 64 << 10;
/// Endings of names that only exist in a local network, or in a Tailscale network. Nobody can point
/// a name under `ts.net` at an address of their choice.
const LOCAL: [&str; 7] = [
    ".local",
    ".lan",
    ".home",
    ".home.arpa",
    ".internal",
    ".localdomain",
    ".ts.net",
];

pub(crate) struct Web {
    config_file: PathBuf,
    credentials_file: PathBuf,
    settings: Settings,
    port: u16,
    buckets: Vec<s3api::Bucket>,
    /// Paths of the certificate and its private key.
    tls: (PathBuf, PathBuf),
    certificate: CertificateDer<'static>,
    started: Instant,
    reader: Reader<RealFs>,
    objects: Arc<Objects<RealFs>>,
    /// Held while a file is changed. Two changes at once would mix their contents.
    changing: Mutex<()>,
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
        objects: Arc<Objects<RealFs>>,
    ) -> anyhow::Result<Self> {
        let cert = CertificateDer::from_pem_file(&config.tls_cert);
        let cert = cert.with_context(|| {
            format!("cannot read the certificate {}", config.tls_cert.display())
        })?;
        Ok(Self {
            config_file,
            credentials_file: config.credentials_file.clone(),
            settings: Settings::of(config),
            port,
            buckets,
            tls: (config.tls_cert.clone(), config.tls_key.clone()),
            certificate: cert,
            started: Instant::now(),
            reader,
            objects,
            changing: Mutex::new(()),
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
            let text = "Open this page with the IP address, the local name or the Tailscale name of the server.\n";
            return answer(StatusCode::FORBIDDEN, "text/plain", text);
        }
        match (request.method(), request.uri().path()) {
            (&Method::GET, "/") => answer(StatusCode::OK, "text/html; charset=utf-8", PAGE),
            (&Method::GET, "/icon.svg") => answer(StatusCode::OK, "image/svg+xml", ICON),
            (&Method::GET, "/api/state") => {
                // Counting takes some milliseconds if there are millions of chunks.
                let host = host_name(request.headers());
                let state = tokio::task::spawn_blocking(move || self.state(&host)).await;
                if let Ok(state) = state {
                    answer(StatusCode::OK, "application/json", state)
                } else {
                    let text = "Reading the statistics failed. Look at the container's log.\n";
                    answer(StatusCode::INTERNAL_SERVER_ERROR, "text/plain", text)
                }
            }
            (&Method::GET, "/cert.pem") => match std::fs::read(&self.tls.0) {
                Ok(pem) => answer(StatusCode::OK, "application/x-pem-file", pem),
                Err(error) => {
                    let text = format!("The certificate cannot be read: {error}\n");
                    answer(StatusCode::INTERNAL_SERVER_ERROR, "text/plain", text)
                }
            },
            (&Method::POST, "/api/settings") => {
                let save = |settings: Settings| config::save(&self.config_file, &settings);
                self.change(request, save).await
            }
            (&Method::POST, "/api/certificate") => {
                let (cert, key) = &self.tls;
                let replace = |names| replace_certificate(cert, key, names);
                self.change(request, replace).await
            }
            (&Method::POST, "/api/key") => {
                let path = &self.credentials_file;
                let replace = |bucket| Credentials::load(path)?.replace(path, bucket);
                self.change(request, replace).await
            }
            _ => answer(StatusCode::NOT_FOUND, "text/plain", ""),
        }
    }

    /// Whether a client that checks the certificate can connect to this name or address.
    fn certificate_fits(&self, host: &str) -> bool {
        let Ok(cert) = ParsedCertificate::try_from(&self.certificate) else {
            return false;
        };
        ServerName::try_from(host).is_ok_and(|name| verify_server_name(&cert, &name).is_ok())
    }

    fn state(&self, host: &str) -> String {
        let stats = self.reader.stats();
        let (usage, unfinished) = self.objects.usage();
        let usage: Vec<_> = usage.iter().map(|bucket| {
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
            "fingerprint": fingerprint(&self.certificate),
            "certificate_fits": self.certificate_fits(host),
            "uptime": self.started.elapsed().as_secs(),
            "read_only": self.reader.is_read_only(),
            "damaged_reads": self.reader.damaged_reads(),
            "files": stats.segments,
            "file_bytes": stats.segment_bytes,
            "live_bytes": stats.live_bytes,
            "free_bytes": self.reader.free_bytes().ok(),
            "usage": usage,
            "unfinished": unfinished,
            "settings": self.settings,
        })
        .to_string()
    }

    /// Changes a file as the request says, then starts the server again.
    async fn change<T: DeserializeOwned>(
        &self,
        request: Request<Incoming>,
        change: impl FnOnce(T) -> anyhow::Result<()>,
    ) -> Response<Full<Bytes>> {
        if !is_own_page(request.headers()) {
            return answer(
                StatusCode::FORBIDDEN,
                "text/plain",
                "Refused, because this did not come from the server's own page. Reload the page and try again.\n",
            );
        }
        let refuse = |why: String| answer(StatusCode::BAD_REQUEST, "text/plain", why);
        let body = match Limited::new(request.into_body(), MAX_BODY).collect().await {
            Ok(body) => body.to_bytes(),
            Err(error) => return refuse(error.to_string()),
        };
        let wanted = match serde_json::from_slice(&body) {
            Ok(wanted) => wanted,
            Err(error) => return refuse(error.to_string()),
        };
        let changed = {
            let _alone = self.changing.lock();
            change(wanted)
        };
        if let Err(error) = changed {
            return refuse(format!("{error:#}"));
        }
        tracing::info!("settings, a key or the certificate changed on the web page");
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
                  connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(policy));
    response
}

fn header(headers: &HeaderMap, name: http::HeaderName) -> &str {
    let value = headers.get(name).and_then(|value| value.to_str().ok());
    value.unwrap_or_default()
}

/// The name or address that the page was opened with.
fn host_name(headers: &HeaderMap) -> String {
    let host = header(headers, HOST).to_ascii_lowercase();
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => &host,
    };
    let address = name
        .strip_prefix('[')
        .and_then(|name| name.strip_suffix(']'));
    address.unwrap_or(name).to_owned()
}

/// Whether the page was opened by address or by a local name. The owner of any other name could
/// point it at this machine, and then read the keys with a website of theirs.
fn is_local(headers: &HeaderMap) -> bool {
    let name = host_name(headers);
    name.parse::<IpAddr>().is_ok()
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
