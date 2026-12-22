//! Creates everything a new installation needs, at the first start or with `pbs-s3d init`.

use crate::config::{self, Config, Credentials};
use crate::say;
use anyhow::{Context, ensure};
use rustix::rand::{GetRandomFlags, getrandom};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use store::{RealFs, Vfs, create_store};
use tokio_rustls::rustls::pki_types::CertificateDer;
use tokio_rustls::rustls::pki_types::pem::PemObject;

const DIRS: [&str; 2] = ["segments", "deletes"];
const TEN_YEARS: Duration = Duration::from_hours(24 * 3652);

/// Loads the configuration for the server, and creates what a first start needs.
pub(crate) fn prepare(path: &Path) -> anyhow::Result<Config> {
    let found = path
        .try_exists()
        .with_context(|| path.display().to_string())?;
    if !found {
        ensure!(
            is_new(&Config::new()?)?,
            "{} is missing, but there are keys or data of an earlier installation",
            path.display()
        );
        config::write_default(path)?;
    }
    let config = Config::load(path)?;
    if is_new(&config)? {
        create(&config)?;
        tracing::info!("first start: created an empty store and new keys, see the web page");
    }
    Ok(config)
}

/// Whether there are neither data nor keys. If only one of them is missing, a disk may be too.
fn is_new(config: &Config) -> anyhow::Result<bool> {
    let data = &config.data_dir;
    let mut entries = std::fs::read_dir(data).with_context(|| data.display().to_string())?;
    let keys = [&config.credentials_file, &config.tls_cert, &config.tls_key];
    Ok(entries.next().is_none() && !keys.iter().any(|path| path.exists()))
}

pub(crate) fn run(config: &Config) -> anyhow::Result<()> {
    create(config)?;
    let credentials = Credentials::load(&config.credentials_file)?;
    let certificate = CertificateDer::from_pem_file(&config.tls_cert)?;
    say(&format!("Access key:  {}", credentials.access_key));
    say(&format!("Secret key:  {}", credentials.secret_key.expose()));
    say(&format!("Fingerprint: {}", fingerprint(&certificate)));
    Ok(())
}

/// The form in which PBS wants it.
pub(crate) fn fingerprint(certificate: &[u8]) -> String {
    let digest = Sha256::digest(certificate);
    let bytes: Vec<_> = digest.iter().map(|byte| hex(&[*byte])).collect();
    bytes.join(":")
}

fn create(config: &Config) -> anyhow::Result<()> {
    // Everything is checked before anything is written.
    let data = &config.data_dir;
    // A missing directory is not created, because it can mean that the array is not mounted.
    let mut entries = std::fs::read_dir(data).with_context(|| data.display().to_string())?;
    ensure!(entries.next().is_none(), "{} is not empty", data.display());
    for path in [&config.credentials_file, &config.tls_cert, &config.tls_key] {
        ensure!(!path.exists(), "{} exists already", path.display());
    }

    let result = create_files(config);
    if result.is_err() {
        // All of this is new, see above. Otherwise the next try would be refused.
        for path in [&config.credentials_file, &config.tls_cert, &config.tls_key] {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_file(data.join("STORE"));
        for name in DIRS {
            let _ = std::fs::remove_dir_all(data.join(name));
        }
    }
    result
}

fn create_files(config: &Config) -> anyhow::Result<()> {
    let data = &config.data_dir;
    for name in DIRS {
        let path = data.join(name);
        let created = DirBuilder::new().mode(0o700).create(&path);
        created.with_context(|| path.display().to_string())?;
    }

    let access_key = hex(&random::<10>()?);
    let secret_key = hex(&random::<32>()?);
    let credentials = format!("access_key = \"{access_key}\"\nsecret_key = \"{secret_key}\"\n");
    write_new(&config.credentials_file, &credentials, 0o600)?;

    let key = rcgen::KeyPair::generate()?;
    // PBS checks the fingerprint, not the name.
    let mut params = rcgen::CertificateParams::new(vec!["pbs-s3d".into()])?;
    let now = SystemTime::now();
    params.not_before = now.into();
    params.not_after = now.checked_add(TEN_YEARS).context("wrong clock")?.into();
    let certificate = params.self_signed(&key)?;
    write_new(&config.tls_key, &key.serialize_pem(), 0o600)?;
    write_new(&config.tls_cert, &certificate.pem(), 0o644)?;

    let fs = RealFs::new(data);
    fs.sync_dir(Path::new(""))?;
    let created = now.duration_since(UNIX_EPOCH)?.as_secs();
    create_store(&fs, random()?, created)?;
    Ok(())
}

fn write_new(path: &Path, text: &str, mode: u32) -> anyhow::Result<()> {
    let write = || {
        let mut options = OpenOptions::new();
        let mut file: File = options.write(true).create_new(true).mode(mode).open(path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    };
    write().with_context(|| path.display().to_string())
}

fn random<const N: usize>() -> anyhow::Result<[u8; N]> {
    let mut bytes = [0; N];
    // Up to 256 bytes always come at once.
    let len = getrandom(&mut bytes, GetRandomFlags::empty())?;
    ensure!(len == N, "the system returned too few random bytes");
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::new();
    for byte in bytes {
        // Writing to a string cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}
