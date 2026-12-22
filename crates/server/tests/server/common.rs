//! Starts the program and talks to it over TLS.

use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::Full;
use hyper::client::conn::http1::handshake;
use hyper_util::rt::TokioIo;
use rustix::process::{Pid, Signal, kill_process};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::Duration;
use tempfile::TempDir;
use testkit::Connection;
use testkit::{S3Client, finish};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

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
             web_listen = \"127.0.0.1:0\"\n\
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
        // Nothing was printed if the first start created everything.
        let Ok(text) = std::fs::read_to_string(self.path("init.txt")) else {
            return String::new();
        };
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
            web: String::new(),
            admin: String::new(),
            log: log.clone(),
            fingerprint: self.printed("Fingerprint:"),
            client: S3Client {
                access_key: self.printed("Access key:"),
                secret_key: self.printed("Secret key:"),
                region: "us-west-1".into(),
                host: "unraid:9443".into(),
                announced_length: None,
            },
        };
        server.wait_until_started(1);
        server
    }
}

pub(crate) struct Server {
    pub(crate) child: Child,
    pub(crate) address: String,
    pub(crate) web: String,
    pub(crate) admin: String,
    pub(crate) client: S3Client,
    pub(crate) fingerprint: String,
    log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// Waits until the program listens for the `count`th time.
    pub(crate) fn wait_until_started(&mut self, count: usize) {
        for _ in 0..1000 {
            let text = std::fs::read_to_string(&self.log).unwrap();
            if let Some(rest) = text.split("listening address=").nth(count)
                && let Some((line, _)) = rest.split_once('\n')
            {
                let (address, line) = line.split_once(" web=").unwrap();
                let (web, admin) = line.split_once(" admin=").unwrap();
                address.clone_into(&mut self.address);
                web.clone_into(&mut self.web);
                admin.clone_into(&mut self.admin);
                return;
            }
            assert!(self.child.try_wait().unwrap().is_none(), "{text}");
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("did not start");
    }

    pub(crate) async fn connect(&self) -> Connection {
        let client = self.client.clone();
        let connection = Connection::open(&self.address, &self.fingerprint, client).await;
        connection.unwrap()
    }

    pub(crate) async fn connect_tls(&self, alpn: &[u8]) -> std::io::Result<TlsStream<TcpStream>> {
        testkit::connect_tls(&self.address, &self.fingerprint, alpn).await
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
        let request = Request::get(path).header("host", "localhost");
        plain_http(&self.admin, request.body(Full::default()).unwrap()).await
    }

    /// A request to the web page.
    pub(crate) async fn web(
        &self,
        request: http::request::Builder,
        body: &str,
    ) -> (StatusCode, String) {
        let body = Full::from(body.to_owned());
        plain_http(&self.web, request.body(body).unwrap()).await
    }

    /// A value from `/proc/<pid>/<file>`.
    pub(crate) fn proc(&self, file: &str, name: &str) -> u64 {
        let text = std::fs::read_to_string(format!("/proc/{}/{file}", self.pid())).unwrap();
        let value = text.lines().find_map(|line| line.strip_prefix(name));
        let value = value.unwrap().trim_start_matches(':').trim();
        value.trim_end_matches(" kB").parse().unwrap()
    }
}

async fn plain_http(address: &str, request: Request<Full<Bytes>>) -> (StatusCode, String) {
    let tcp = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = handshake(TokioIo::new(tcp)).await.unwrap();
    tokio::spawn(connection);
    let reply = finish(sender.send_request(request).await.unwrap()).await;
    let reply = reply.unwrap();
    let text = String::from_utf8(reply.body.to_vec()).unwrap();
    (reply.status, text)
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
