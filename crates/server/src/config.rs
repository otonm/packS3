//! The configuration file and the secrets next to it.

use anyhow::{Context, bail, ensure};
use s3s::auth::SecretKey;
use serde::{Deserialize, Deserializer};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const ADMIN_PORT: u16 = 9000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) data_dir: PathBuf,
    pub(crate) listen: SocketAddr,
    /// Port on 127.0.0.1 for health and metrics.
    #[serde(default = "admin_port")]
    pub(crate) admin_port: u16,
    #[serde(default = "region")]
    pub(crate) region: String,
    pub(crate) buckets: Vec<String>,
    pub(crate) credentials_file: PathBuf,
    pub(crate) tls_cert: PathBuf,
    pub(crate) tls_key: PathBuf,
    #[serde(default)]
    pub(crate) limits: Limits,
    #[serde(default)]
    pub(crate) compaction: Compaction,
}

/// How space is taken back from old segments.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Compaction {
    pub(crate) enabled: bool,
    /// Bytes per second.
    #[serde(deserialize_with = "size")]
    pub(crate) rate: usize,
    /// Time without changes after which it starts.
    #[serde(deserialize_with = "seconds")]
    pub(crate) idle: Duration,
}

impl Default for Compaction {
    fn default() -> Self {
        Self {
            enabled: true,
            rate: 40 << 20,
            idle: Duration::from_mins(1),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Limits {
    #[serde(deserialize_with = "size")]
    pub(crate) upload_memory: usize,
    #[serde(deserialize_with = "size")]
    pub(crate) download_memory: usize,
    pub(crate) connections: usize,
    /// Time for the head of a request. Idle connections are closed after the same time.
    #[serde(deserialize_with = "seconds")]
    pub(crate) header_timeout: Duration,
    /// A client that transfers almost nothing for this long is disconnected.
    #[serde(deserialize_with = "seconds")]
    pub(crate) progress_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            upload_memory: 128 << 20,
            download_memory: 64 << 20,
            connections: 256,
            header_timeout: Duration::from_secs(30),
            progress_timeout: Duration::from_secs(60),
        }
    }
}

fn admin_port() -> u16 {
    ADMIN_PORT
}

/// What PBS uses if no region is set.
fn region() -> String {
    "us-west-1".into()
}

fn size<'de, D: Deserializer<'de>>(from: D) -> Result<usize, D::Error> {
    let text = String::deserialize(from)?;
    let mib = text.strip_suffix("MiB").and_then(|n| n.trim().parse().ok());
    let bytes = mib.and_then(|mib: usize| mib.checked_mul(1 << 20));
    bytes
        .filter(|bytes| *bytes > 0)
        .ok_or_else(|| serde::de::Error::custom("expected a size such as \"128MiB\""))
}

fn seconds<'de, D: Deserializer<'de>>(from: D) -> Result<Duration, D::Error> {
    let seconds = u32::deserialize(from)?;
    if seconds == 0 {
        return Err(serde::de::Error::custom("expected at least 1 second"));
    }
    Ok(Duration::from_secs(seconds.into()))
}

impl Config {
    pub(crate) fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
        let config: Self = toml::from_str(&text).with_context(|| path.display().to_string())?;
        ensure!(!config.buckets.is_empty(), "no buckets are configured");
        for bucket in &config.buckets {
            let valid = s3s::path::check_bucket_name(bucket);
            ensure!(valid, "{bucket:?} is not a valid bucket name");
        }
        ensure!(config.limits.connections > 0, "connections must not be 0");
        Ok(config)
    }
}

/// The only user.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Credentials {
    pub(crate) access_key: String,
    pub(crate) secret_key: SecretKey,
}

impl Credentials {
    pub(crate) fn load(path: &Path) -> anyhow::Result<Self> {
        check_private(path)?;
        let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
        // The parser's own message would quote the line with the secret.
        let Ok(credentials) = toml::from_str(&text) else {
            bail!("{} needs access_key and secret_key", path.display());
        };
        Ok(credentials)
    }
}

/// Refuses a file with secrets that others can read.
pub(crate) fn check_private(path: &Path) -> anyhow::Result<()> {
    let metadata = std::fs::metadata(path).with_context(|| path.display().to_string())?;
    let mode = metadata.permissions().mode() & 0o777;
    ensure!(
        mode | 0o700 == 0o700,
        "{} can be read by others (mode {mode:04o}); set it to 0600",
        path.display()
    );
    Ok(())
}
