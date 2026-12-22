//! Starts the program and talks to it over TLS.

use bytes::Bytes;
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1::{SendRequest, handshake};
use hyper_util::rt::TokioIo;
use rustix::process::{Pid, Signal, kill_process};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use testkit::S3Client;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{CryptoProvider, ring};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, ClientConfig, DigitallySignedStruct, SignatureScheme};

pub(crate) fn program() -> Command {
    Command::new(env!("CARGO_BIN_EXE_pbs-s3d"))
}

/// The directories and files of one installation.
pub(crate) struct Home {
    pub(crate) dir: TempDir,
}

impl Home {
    /// Not initialised yet. `limits` are lines for that section of the configuration.
    pub(crate) fn empty(limits: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        std::fs::create_dir(dir.path().join("config")).unwrap();
        let at = |name: &str| dir.path().join(name).display().to_string();
        let config = format!(
            "data_dir = \"{}\"\n\
             listen = \"127.0.0.1:0\"\n\
             admin_port = 0\n\
             buckets = [\"pbs\"]\n\
             credentials_file = \"{}\"\n\
             tls_cert = \"{}\"\n\
             tls_key = \"{}\"\n\
             [limits]\n{limits}\n",
            at("data"),
            at("config/credentials.toml"),
            at("config/cert.pem"),
            at("config/key.pem"),
        );
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        Self { dir }
    }

    pub(crate) fn new(limits: &str) -> Self {
        let home = Self::empty(limits);
        let output = home.run("init");
        assert!(output.status.success(), "{output:?}");
        std::fs::write(home.path("init.txt"), output.stdout).unwrap();
        home
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub(crate) fn run(&self, command: &str) -> Output {
        let mut program = program();
        program.arg(command).arg("--config");
        program.arg(self.path("config.toml")).output().unwrap()
    }

    /// What `init` printed after this label.
    pub(crate) fn printed(&self, label: &str) -> String {
        let text = std::fs::read_to_string(self.path("init.txt")).unwrap();
        let line = text.lines().find_map(|line| line.strip_prefix(label));
        line.unwrap().trim().to_owned()
    }

    pub(crate) fn start(&self) -> Server {
        self.start_logging("info")
    }

    pub(crate) fn start_logging(&self, level: &str) -> Server {
        let log = self.path("log.txt");
        let child = program()
            .args(["serve", "--log-level", level, "--config"])
            .arg(self.path("config.toml"))
            .stderr(std::fs::File::create(&log).unwrap())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Server {
            child,
            address: String::new(),
            admin: String::new(),
            fingerprint: self.printed("Fingerprint:"),
            client: S3Client {
                access_key: self.printed("Access key:"),
                secret_key: self.printed("Secret key:"),
                region: "us-west-1".into(),
                host: "unraid:9443".into(),
                announced_length: None,
            },
        };
        for _ in 0..1000 {
            let text = std::fs::read_to_string(&log).unwrap();
            if let Some((_, rest)) = text.split_once("listening address=")
                && let Some((line, _)) = rest.split_once('\n')
            {
                let (address, admin) = line.split_once(" admin=").unwrap();
                address.clone_into(&mut server.address);
                admin.clone_into(&mut server.admin);
                return server;
            }
            assert!(server.child.try_wait().unwrap().is_none(), "{text}");
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("did not start");
    }
}

pub(crate) struct Server {
    pub(crate) child: Child,
    pub(crate) address: String,
    pub(crate) admin: String,
    pub(crate) client: S3Client,
    fingerprint: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    pub(crate) async fn connect(&self) -> Connection {
        let tls = self.connect_tls(b"http/1.1").await.unwrap();
        let (sender, connection) = handshake(TokioIo::new(tls)).await.unwrap();
        tokio::spawn(connection);
        Connection {
            sender,
            client: self.client.clone(),
        }
    }

    pub(crate) async fn connect_tls(&self, alpn: &[u8]) -> std::io::Result<TlsStream<TcpStream>> {
        #[allow(deprecated, reason = "the server uses the same")]
        let provider = Arc::new(ring::default_provider());
        let verifier = Pinned {
            fingerprint: self.fingerprint.clone(),
            provider: Arc::clone(&provider),
        };
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        config.alpn_protocols = vec![alpn.to_vec()];
        let tcp = TcpStream::connect(&self.address).await?;
        let name = ServerName::try_from("unraid").unwrap();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        connector.connect(name, tcp).await
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Asks the program to stop.
    pub(crate) fn terminate(&self) {
        let pid = i32::try_from(self.pid()).unwrap();
        kill_process(Pid::from_raw(pid).unwrap(), Signal::TERM).unwrap();
    }

    pub(crate) fn wait(&mut self) -> ExitStatus {
        self.child.wait().unwrap()
    }

    /// A page of the admin endpoint.
    pub(crate) async fn admin(&self, path: &str) -> (StatusCode, String) {
        let tcp = TcpStream::connect(&self.admin).await.unwrap();
        let (mut sender, connection) = handshake(TokioIo::new(tcp)).await.unwrap();
        tokio::spawn(connection);
        let request = Request::get(path).header("host", "localhost");
        let request = request.body(Full::<Bytes>::default()).unwrap();
        let reply = finish(sender.send_request(request).await.unwrap()).await;
        let text = String::from_utf8(reply.unwrap().body.to_vec()).unwrap();
        (StatusCode::OK, text)
    }

    /// A value from `/proc/<pid>/<file>`.
    pub(crate) fn proc(&self, file: &str, name: &str) -> u64 {
        let text = std::fs::read_to_string(format!("/proc/{}/{file}", self.pid())).unwrap();
        let value = text.lines().find_map(|line| line.strip_prefix(name));
        let value = value.unwrap().trim_start_matches(':').trim();
        value.trim_end_matches(" kB").parse().unwrap()
    }
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

async fn finish(response: http::Response<hyper::body::Incoming>) -> hyper::Result<Reply> {
    let (head, body) = response.into_parts();
    Ok(Reply {
        status: head.status,
        headers: head.headers,
        body: body.collect().await?.to_bytes(),
    })
}

pub(crate) struct Connection {
    pub(crate) sender: SendRequest<Full<Bytes>>,
    pub(crate) client: S3Client,
}

impl Connection {
    pub(crate) async fn try_send(
        &mut self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: impl Into<Bytes>,
    ) -> hyper::Result<Reply> {
        let body = body.into();
        let request = self.client.request(method, path, &[], headers, &body);
        self.sender.ready().await?;
        finish(self.sender.send_request(request.map(Full::new)).await?).await
    }

    pub(crate) async fn put(&mut self, path: &str, body: impl Into<Bytes>) -> hyper::Result<Reply> {
        self.try_send(Method::PUT, path, &[("if-none-match", "*")], body)
            .await
    }

    pub(crate) async fn get(&mut self, path: &str) -> Reply {
        self.try_send(Method::GET, path, &[], "").await.unwrap()
    }
}

/// Accepts one certificate, by its fingerprint, as PBS does.
#[derive(Debug)]
struct Pinned {
    fingerprint: String,
    provider: Arc<CryptoProvider>,
}

pub(crate) fn fingerprint(der: &[u8]) -> String {
    let bytes = Sha256::digest(der);
    let bytes: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    bytes.join(":")
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        assert_eq!(fingerprint(cert), self.fingerprint);
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        unreachable!("only TLS 1.3")
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, signature, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let algorithms = &self.provider.signature_verification_algorithms;
        algorithms.supported_schemes()
    }
}

/// The path of a chunk.
pub(crate) fn chunk(n: u32) -> String {
    let digest = format!("{n:08x}").repeat(8);
    format!("/pbs/ds/.chunks/{}/{digest}", &digest[..4])
}

pub(crate) fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}
