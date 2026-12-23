//! The configuration file and the secrets next to it.

use crate::init::{hex, random};
use anyhow::{Context, anyhow, bail, ensure};
use s3s::auth::SecretKey;
use s3s::region::Region;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const ADMIN_PORT: u16 = 9000;
const WEB_PORT: u16 = 9080;
/// More would not fit into memory.
const MAX_CONNECTIONS: usize = 100_000;
const DEFAULT: &str = include_str!("default.toml");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) data_dir: PathBuf,
    pub(crate) listen: SocketAddr,
    /// Address of the web page.
    #[serde(default = "web_listen")]
    pub(crate) web_listen: SocketAddr,
    /// Port on 127.0.0.1 for health and metrics.
    #[serde(default = "admin_port")]
    pub(crate) admin_port: u16,
    #[serde(default = "region")]
    pub(crate) region: String,
    pub(crate) buckets: Vec<String>,
    /// Removed on the web page. Their data is deleted at the next start.
    #[serde(default)]
    pub(crate) deleted_buckets: Vec<String>,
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

fn web_listen() -> SocketAddr {
    (Ipv4Addr::UNSPECIFIED, WEB_PORT).into()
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
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("the settings in {} are wrong", path.display()))
    }

    /// What a new installation starts with.
    pub(crate) fn new() -> anyhow::Result<Self> {
        Self::parse(DEFAULT)
    }

    fn parse(text: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(text)?;
        for bucket in &config.buckets {
            let valid = s3s::path::check_bucket_name(bucket);
            ensure!(valid, "{bucket:?} is not a valid bucket name");
        }
        let connections = config.limits.connections;
        ensure!(
            (1..=MAX_CONNECTIONS).contains(&connections),
            "connections must be 1 to {MAX_CONNECTIONS}"
        );
        config.region()?;
        Ok(config)
    }

    pub(crate) fn region(&self) -> anyhow::Result<Region> {
        let region = Region::new(self.region.as_str().into());
        region.map_err(|_| anyhow!("{:?} is not a valid region", self.region))
    }
}

/// What the web page can change. Sizes are in MiB, times in seconds.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    region: String,
    buckets: Vec<String>,
    /// The buckets that this change removes, and whose data is deleted. Named separately, so that
    /// an outdated page cannot delete a bucket that it does not know.
    #[serde(default, skip_serializing)]
    delete: Vec<String>,
    upload_memory: usize,
    download_memory: usize,
    connections: usize,
    header_timeout: u32,
    progress_timeout: u32,
    compaction: bool,
    rate: usize,
    idle: u32,
}

impl Settings {
    pub(crate) fn of(config: &Config) -> Self {
        // They were read as whole seconds that fit.
        let seconds = |time: Duration| u32::try_from(time.as_secs()).unwrap_or(u32::MAX);
        let (limits, compaction) = (&config.limits, &config.compaction);
        Self {
            region: config.region.clone(),
            buckets: config.buckets.clone(),
            delete: Vec::new(),
            upload_memory: limits.upload_memory >> 20,
            download_memory: limits.download_memory >> 20,
            connections: limits.connections,
            header_timeout: seconds(limits.header_timeout),
            progress_timeout: seconds(limits.progress_timeout),
            compaction: compaction.enabled,
            rate: compaction.rate >> 20,
            idle: seconds(compaction.idle),
        }
    }
}

/// Changes the settings in the configuration file and keeps the rest. Comments are lost.
pub(crate) fn save(path: &Path, settings: &Settings) -> anyhow::Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut config: toml::Table = text.parse()?;
    let before = Config::parse(&text)?;
    let is_kept = |name: &String| settings.buckets.contains(name);
    let (_, removed): (Vec<_>, Vec<_>) = before.buckets.into_iter().partition(is_kept);
    ensure!(
        removed.iter().all(|name| settings.delete.contains(name))
            && settings.delete.iter().all(|name| removed.contains(name)),
        "the buckets were changed elsewhere in the meantime, nothing was saved: reload the page"
    );
    let mut deleted = [before.deleted_buckets, removed].concat();
    // Added again before it was deleted.
    deleted.retain(|name| !is_kept(name));
    set_deleted(&mut config, deleted);
    let mib = |size: usize| toml::Value::from(format!("{size}MiB"));
    config.insert("region".into(), settings.region.clone().into());
    config.insert("buckets".into(), settings.buckets.clone().into());
    let limits = section(&mut config, "limits")?;
    limits.insert("upload_memory".into(), mib(settings.upload_memory));
    limits.insert("download_memory".into(), mib(settings.download_memory));
    let connections = i64::try_from(settings.connections)?;
    limits.insert("connections".into(), connections.into());
    limits.insert("header_timeout".into(), settings.header_timeout.into());
    limits.insert("progress_timeout".into(), settings.progress_timeout.into());
    let compaction = section(&mut config, "compaction")?;
    compaction.insert("enabled".into(), settings.compaction.into());
    compaction.insert("rate".into(), mib(settings.rate));
    compaction.insert("idle".into(), settings.idle.into());
    let text = config.to_string();
    // The next start must not fail because of a wrong setting.
    Config::parse(&text)?;
    write(path, &text, 0o644)
}

fn set_deleted(config: &mut toml::Table, buckets: Vec<String>) {
    if buckets.is_empty() {
        config.remove("deleted_buckets");
    } else {
        config.insert("deleted_buckets".into(), buckets.into());
    }
}

/// Notes that the data of removed buckets is deleted.
pub(crate) fn clear_deleted(path: &Path) -> anyhow::Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut config: toml::Table = text.parse()?;
    set_deleted(&mut config, Vec::new());
    write(path, &config.to_string(), 0o644)
}

fn section<'a>(config: &'a mut toml::Table, name: &str) -> anyhow::Result<&'a mut toml::Table> {
    let section = config
        .entry(name)
        .or_insert_with(|| toml::Table::new().into());
    section
        .as_table_mut()
        .with_context(|| format!("{name} is not a section"))
}

pub(crate) fn write_default(path: &Path) -> anyhow::Result<()> {
    write(path, DEFAULT, 0o644)
}

/// Replaces a file as a whole, so that a crash leaves the old or the new one.
pub(crate) fn write(path: &Path, text: &str, mode: u32) -> anyhow::Result<()> {
    let new = path.with_extension("new");
    let write = || {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(mode);
        let mut file = options.open(&new)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&new, path)?;
        path.parent()
            .map_or(Ok(()), |dir| File::open(dir)?.sync_all())
    };
    write().with_context(|| format!("cannot write {}", path.display()))
}

/// The key that opens one bucket.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Key {
    pub(crate) access_key: String,
    pub(crate) secret_key: SecretKey,
}

/// The keys by bucket. Buckets that were taken out of the file by hand keep theirs.
#[derive(Clone, Default, Deserialize)]
pub(crate) struct Credentials(BTreeMap<String, Key>);

impl Credentials {
    pub(crate) fn load(path: &Path) -> anyhow::Result<Self> {
        check_private(path)?;
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        // The parser's own message would quote the line with the secret.
        let Ok(credentials) = toml::from_str(&text) else {
            bail!(
                "{} is damaged: it needs a section for each bucket, with access_key and secret_key",
                path.display()
            );
        };
        Ok(credentials)
    }

    /// Creates keys for buckets that have none, and saves them.
    pub(crate) fn complete(&mut self, path: &Path, buckets: &[String]) -> anyhow::Result<()> {
        let before = self.0.len();
        for bucket in buckets {
            if !self.0.contains_key(bucket) {
                self.0.insert(bucket.clone(), new_key()?);
            }
        }
        if self.0.len() == before {
            return Ok(());
        }
        self.save(path)
    }

    /// Removes the keys of these buckets and saves the rest.
    pub(crate) fn remove(&mut self, path: &Path, buckets: &[String]) -> anyhow::Result<()> {
        self.0.retain(|bucket, _| !buckets.contains(bucket));
        self.save(path)
    }

    fn save(&self, path: &Path) -> anyhow::Result<()> {
        let table = self.0.iter().map(|(bucket, key)| {
            let mut section = toml::Table::new();
            section.insert("access_key".into(), key.access_key.clone().into());
            section.insert("secret_key".into(), key.secret_key.expose().into());
            (bucket.clone(), section.into())
        });
        write(path, &table.collect::<toml::Table>().to_string(), 0o600)
    }

    /// Gives a bucket a new key and saves it.
    pub(crate) fn replace(&mut self, path: &Path, bucket: String) -> anyhow::Result<()> {
        let old = self.0.remove(&bucket);
        ensure!(old.is_some(), "{bucket:?} has no key");
        self.complete(path, &[bucket])
    }

    /// The key of each of these buckets.
    pub(crate) fn of(&self, buckets: &[String]) -> Vec<s3api::Bucket> {
        let bucket = |name: &String| {
            let key = self.0.get(name)?.clone();
            Some(s3api::Bucket {
                name: name.clone(),
                access_key: key.access_key,
                secret_key: key.secret_key,
            })
        };
        buckets.iter().filter_map(bucket).collect()
    }
}

fn new_key() -> anyhow::Result<Key> {
    Ok(Key {
        access_key: hex(&random::<10>()?),
        secret_key: hex(&random::<32>()?).into(),
    })
}

/// Refuses a file with secrets that others can read.
pub(crate) fn check_private(path: &Path) -> anyhow::Result<()> {
    let metadata =
        std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mode = metadata.permissions().mode() & 0o777;
    ensure!(
        mode | 0o700 == 0o700,
        "{0} contains secrets, but other users can read it (mode {mode:04o}). Set its mode to \
         0600: chmod 600 {0}",
        path.display()
    );
    Ok(())
}
