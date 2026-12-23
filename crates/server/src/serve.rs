//! `packs3 serve`: accepts connections and hands requests to the S3 layer.

use crate::admin::{self, Requests};
use crate::config::{self, Config, Credentials, check_private};
use crate::init;
use crate::progress::{Connection, Polite, Upload};
use crate::web::Web;
use anyhow::Context;
use http::{Request, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use parking_lot::Mutex;
use s3api::Objects;
use s3s::service::S3Service;
use s3s::{Body, HttpResponse};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use store::{RealFs, Store};
use tokio::net::{TcpListener, TcpStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{ServerConfig, crypto, version};

/// Threads that read from the disks.
const READERS: usize = 8;
/// Most bytes read ahead for each connection. They do not count towards `upload_memory`.
const READ_BUFFER: usize = 64 << 10;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Time for running requests to finish at shutdown.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
/// Files that were not read for this long are closed.
const IDLE_FILES: Duration = Duration::from_mins(1);
/// Time between two searches for unfinished uploads.
const CLEAN_UP: Duration = Duration::from_hours(1);
/// Least time between two log lines about refused requests.
const REFUSAL_INTERVAL: Duration = Duration::from_secs(1);

/// Why the server ended.
pub(crate) enum End {
    Stop,
    /// The settings were changed.
    Restart,
}

pub(crate) fn run(config_file: &Path, accept_missing: bool) -> anyhow::Result<End> {
    let config = &init::prepare(config_file)?;
    tracing::debug!(version = env!("CARGO_PKG_VERSION"), ?config, "starting");
    let mut credentials = Credentials::load(&config.credentials_file)?;
    credentials.complete(&config.credentials_file, &config.buckets)?;
    let buckets = credentials.of(&config.buckets);
    let tls = TlsAcceptor::from(Arc::new(tls_config(config)?));

    let options = store::Options {
        accept_missing,
        compaction: config.compaction.enabled,
        compaction_idle: config.compaction.idle,
        compaction_rate: u64::try_from(config.compaction.rate)?,
        ..store::Options::default()
    };
    let store = Store::open(RealFs::new(&config.data_dir), options)
        .with_context(|| format!("cannot open the store in {}", config.data_dir.display()))?;
    let store = Arc::new(store);
    let options = s3api::Options {
        region: config.region()?,
        buckets: buckets.clone(),
        upload_memory: config.limits.upload_memory,
        download_memory: config.limits.download_memory,
    };
    let (s3, objects) = s3api::service(Arc::clone(&store), options);
    let server = Arc::new(Server {
        s3,
        tls,
        requests: Arc::default(),
        last_refusal: Mutex::new(None),
        header_timeout: config.limits.header_timeout,
        progress_timeout: config.limits.progress_timeout,
    });

    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cores.min(4))
        .max_blocking_threads(READERS)
        .enable_all()
        .build()?;
    runtime.block_on(delete_removed(
        &objects,
        config_file,
        config,
        &mut credentials,
    ));
    let result = runtime.block_on(accept(
        &server,
        &store,
        objects,
        config_file,
        config,
        buckets,
    ));
    // Reads that are still running are not waited for. They cannot do any harm.
    runtime.shutdown_background();
    store.shutdown();
    tracing::info!("stopped");
    result
}

fn tls_config(config: &Config) -> anyhow::Result<ServerConfig> {
    let (cert, key) = (&config.tls_cert, &config.tls_key);
    check_private(key)?;
    let certs = CertificateDer::pem_file_iter(cert).and_then(Iterator::collect);
    let certs: Vec<_> =
        certs.with_context(|| format!("cannot read the certificate {}", cert.display()))?;
    let key = PrivateKeyDer::from_pem_file(key)
        .with_context(|| format!("cannot read the private key {}", key.display()))?;
    #[allow(
        deprecated,
        reason = "only lacks post-quantum key exchange, and needs no C++ or CMake"
    )]
    let provider = crypto::ring::default_provider();
    let mut tls = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tls)
}

struct Server {
    s3: S3Service,
    tls: TlsAcceptor,
    requests: Arc<Requests>,
    last_refusal: Mutex<Option<Instant>>,
    header_timeout: Duration,
    progress_timeout: Duration,
}

/// Deletes the data and keys of buckets that were removed on the web page. Nobody can use them
/// any more. If this is interrupted, the next start continues.
async fn delete_removed(
    objects: &Arc<Objects<RealFs>>,
    config_file: &Path,
    config: &Config,
    credentials: &mut Credentials,
) {
    let mut removed = config.deleted_buckets.clone();
    // Whatever the file says, a bucket in use is never deleted.
    removed.retain(|bucket| !config.buckets.contains(bucket));
    if removed.is_empty() {
        return;
    }
    for bucket in &removed {
        tracing::info!(bucket, "deleting the data of a removed bucket");
        if let Err(error) = objects.remove_bucket(bucket).await {
            tracing::error!(bucket, %error, "cannot delete all data of a removed bucket, trying again at the next start");
            return;
        }
    }
    let saved = credentials
        .remove(&config.credentials_file, &removed)
        .and_then(|()| config::clear_deleted(config_file));
    if let Err(error) = saved {
        tracing::error!(
            error = format!("{error:#}"),
            "the data of removed buckets is deleted, but this could not be noted, trying again at the next start"
        );
    }
}

/// Serves until a signal arrives and running requests are finished.
async fn accept(
    server: &Arc<Server>,
    store: &Arc<Store<RealFs>>,
    objects: Arc<Objects<RealFs>>,
    config_file: &Path,
    config: &Config,
    buckets: Vec<s3api::Bucket>,
) -> anyhow::Result<End> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let listener = TcpListener::bind(config.listen).await;
    let listener =
        listener.with_context(|| format!("cannot open the S3 port {}", config.listen))?;
    let admin_address = SocketAddr::from((Ipv4Addr::LOCALHOST, config.admin_port));
    let admin = TcpListener::bind(admin_address).await;
    let admin =
        admin.with_context(|| format!("cannot open the health check port {admin_address}"))?;
    let web_listener = TcpListener::bind(config.web_listen).await;
    let web_listener = web_listener
        .with_context(|| format!("cannot open the port of the web page {}", config.web_listen))?;
    let (address, admin_address) = (listener.local_addr()?, admin.local_addr()?);
    let web_address = web_listener.local_addr()?;
    tracing::info!(%address, web = %web_address, admin = %admin_address, "listening");

    let requests = Arc::clone(&server.requests);
    tokio::spawn(admin::serve(admin, store.reader().clone(), requests));
    tokio::spawn(close_idle_files(Arc::clone(store)));
    tokio::spawn(clean_up(Arc::clone(&objects)));

    let free = Arc::new(Semaphore::new(config.limits.connections));
    let connections = GracefulShutdown::new();
    let (file, reader) = (config_file.to_path_buf(), store.reader().clone());
    let web = Arc::new(Web::new(
        file,
        config,
        address.port(),
        buckets,
        reader,
        objects,
    )?);
    let serve = async {
        // Clients over the limit wait in the listener's queue.
        while let Ok(permit) = Arc::clone(&free).acquire_owned().await {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    tracing::warn!(%error, "cannot accept a connection");
                    sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let (server, watcher) = (Arc::clone(server), connections.watcher());
            tokio::spawn(async move {
                let serve = async |stream| {
                    let service = {
                        let server = Arc::clone(&server);
                        service_fn(move |request| Arc::clone(&server).reply(request, peer.ip()))
                    };
                    let connection = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(server.header_timeout)
                        .max_buf_size(READ_BUFFER)
                        .serve_connection(TokioIo::new(stream), service);
                    watcher.watch(connection).await
                };
                match server.handshake(stream).await {
                    Ok(stream) => {
                        if let Err(error) = serve(stream).await {
                            tracing::debug!(%peer, %error, "connection ended");
                        }
                    }
                    Err(error) => tracing::debug!(%peer, %error, "no TLS connection"),
                }
                drop(permit);
            });
        }
    };
    let end = tokio::select! {
        () = serve => End::Stop,
        () = Arc::clone(&web).serve(web_listener, &connections) => End::Stop,
        _ = terminate.recv() => End::Stop,
        _ = interrupt.recv() => End::Stop,
        () = web.restart.notified() => End::Restart,
    };
    tracing::info!("stopping");
    drop(listener);
    if timeout(SHUTDOWN_TIMEOUT, connections.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("some requests did not finish in time and were interrupted");
    }
    Ok(end)
}

impl Server {
    async fn handshake(&self, stream: TcpStream) -> std::io::Result<Polite> {
        stream.set_nodelay(true)?;
        let stream = Connection::new(stream, self.progress_timeout);
        let stream = timeout(HANDSHAKE_TIMEOUT, self.tls.accept(stream)).await??;
        Ok(Polite(stream))
    }

    async fn reply(
        self: Arc<Self>,
        request: Request<Incoming>,
        peer: IpAddr,
    ) -> Result<HttpResponse, s3s::StdError> {
        let (method, path) = (request.method().clone(), request.uri().path().to_owned());
        let limit = self.progress_timeout;
        let request = request.map(|body| Body::http_body_unsync(Upload::new(body, limit)));
        let response = self.s3.call(request).await;
        let response = response.map_err(s3s::HttpError::into_std_error)?;
        self.requests.count(&method, response.status());
        tracing::debug!(%peer, %method, path, status = response.status().as_u16(), "request");
        if response.status() == StatusCode::FORBIDDEN {
            self.log_refusal(peer);
        }
        Ok(response)
    }

    fn log_refusal(&self, peer: IpAddr) {
        let mut last = self.last_refusal.lock();
        if last.is_none_or(|last| last.elapsed() >= REFUSAL_INTERVAL) {
            *last = Some(Instant::now());
            tracing::warn!(%peer, "refused a request: the keys are wrong, missing or for another bucket, or the client's clock is wrong");
        }
    }
}

/// Removes uploads in parts that were given up.
async fn clean_up(objects: Arc<Objects<RealFs>>) {
    loop {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.map_or(0, |now| now.as_secs());
        if let Err(error) = objects.clean_up(now).await {
            tracing::warn!(%error, "cannot remove unfinished uploads, trying again in an hour");
        }
        sleep(CLEAN_UP).await;
    }
}

/// Lets the disks sleep when nothing is read.
async fn close_idle_files(store: Arc<Store<RealFs>>) {
    loop {
        sleep(IDLE_FILES).await;
        let _open = store.reader().close_idle_files(IDLE_FILES);
    }
}
