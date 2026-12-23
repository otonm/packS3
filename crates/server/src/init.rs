//! Creates everything a new installation needs, at the first start or with `packs3 init`.

use crate::config::{self, Config, Credentials};
use crate::say;
use anyhow::{Context, bail, ensure};
use rustix::rand::{GetRandomFlags, getrandom};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, chown};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use store::{RealFs, Vfs, create_store};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};

/// Most names in a certificate.
const MAX_NAMES: usize = 32;
/// Most names listed in a message.
const MAX_SHOWN: usize = 5;
const DIRS: [&str; 2] = ["segments", "deletes"];
const ONE_DAY: Duration = Duration::from_hours(24);
const TEN_YEARS: Duration = Duration::from_hours(24 * 3652);

/// Loads the configuration for the server, and creates what a first start needs.
pub(crate) fn prepare(path: &Path) -> anyhow::Result<Config> {
    let found = path
        .try_exists()
        .with_context(|| format!("cannot access {}", path.display()))?;
    if !found {
        is_new(&Config::new()?, Some(path))?;
        config::write_default(path)?;
    }
    let config = Config::load(path)?;
    if is_new(&config, None)? {
        create(&config)?;
        tracing::info!("first start: created an empty store, add buckets on the web page");
    }
    Ok(config)
}

/// Gives the config and data folders to this user if Docker has just created them, which means that
/// they are empty and belong to root. All others are left alone.
pub(crate) fn hand_over(config_file: &Path, uid: u32, gid: u32) -> anyhow::Result<()> {
    // Root without further rights may not be able to read the file. Then the folder exists already.
    let config = Config::load(config_file).or_else(|_| Config::new())?;
    for dir in config_file.parent().into_iter().chain([&*config.data_dir]) {
        let is_roots = std::fs::metadata(dir).is_ok_and(|found| found.uid() == 0);
        if is_roots && names(dir)?.is_empty() {
            chown(dir, Some(uid), Some(gid)).with_context(|| {
                let dir = dir.display();
                format!("cannot give the folder {dir} to user {uid}:{gid}: the container needs the capability CHOWN")
            })?;
            say(&format!(
                "{} was new and belonged to root, it now belongs to user {uid}:{gid}",
                dir.display()
            ));
        }
    }
    Ok(())
}

/// Whether there are neither data nor keys. Fails if only a part is there, because a disk may be
/// missing then. `no_config` is the configuration file if that is missing.
fn is_new(config: &Config, no_config: Option<&Path>) -> anyhow::Result<bool> {
    let data = config.data_dir.display();
    let found = names(&config.data_dir)?;
    let keys = [&config.credentials_file, &config.tls_cert, &config.tls_key];
    let (keys, mut missing): (Vec<&Path>, Vec<&Path>) = keys
        .map(PathBuf::as_path)
        .iter()
        .partition(|path| path.exists());
    missing.extend(no_config);
    let is_store = found
        .iter()
        .any(|name| name == "STORE" || DIRS.iter().any(|dir| name == dir));

    if !is_store && !keys.is_empty() {
        bail!(
            "found the keys of an earlier installation ({}), but no store: the data folder {data} \
             has no STORE file and contains {}. Nothing was changed.\n\
             - If you have backups: the array may not be started, a disk may be missing, or the \
             container's \"Data\" path is wrong. Correct that and start again.\n\
             - For a new installation: move these key files away, and empty the data folder.",
            list(keys.iter().map(|path| path.display())),
            contents(&found),
        );
    }
    if !is_store && !found.is_empty() {
        bail!(
            "the data folder {data} must be empty at the first start, but it contains {}. \
             Nothing was changed.\n\
             Move these files away (hidden files count too), or choose an empty folder as the \
             container's \"Data\" path. Then start again.",
            contents(&found),
        );
    }
    if is_store && !missing.is_empty() {
        bail!(
            "the data folder {data} contains a store of an earlier installation, but its settings \
             or keys are missing: {}. Nothing was changed.\n\
             - To keep the backups: check the container's \"Config\" path, or restore these files \
             from a copy. Then start again.\n\
             - For a new installation: choose an empty folder as the \"Data\" path.",
            list(missing.iter().map(|path| path.display())),
        );
    }
    Ok(!is_store)
}

/// What a folder contains, in order. A missing folder is not created, because it can mean that
/// the array is not mounted.
fn names(dir: &Path) -> anyhow::Result<Vec<OsString>> {
    let read = || {
        let entries = std::fs::read_dir(dir)?.map(|entry| Ok(entry?.file_name()));
        entries.collect::<std::io::Result<Vec<_>>>()
    };
    let mut names = read().with_context(|| format!("cannot read the folder {}", dir.display()))?;
    names.sort_unstable();
    Ok(names)
}

/// The first few names, quoted because they can contain anything.
fn contents(names: &[OsString]) -> String {
    if names.is_empty() {
        return "nothing".into();
    }
    let shown = list(
        names
            .iter()
            .take(MAX_SHOWN)
            .map(|name| format!("{:?}", name.to_string_lossy())),
    );
    match names.len().saturating_sub(MAX_SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

fn list(items: impl Iterator<Item = impl ToString>) -> String {
    items
        .map(|item| item.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn run(config: &Config) -> anyhow::Result<()> {
    create(config)?;
    let credentials = Credentials::load(&config.credentials_file)?;
    for bucket in credentials.of(&config.buckets) {
        say(&format!("Bucket:      {}", bucket.name));
        say(&format!("Access key:  {}", bucket.access_key));
        say(&format!("Secret key:  {}", bucket.secret_key.expose()));
    }
    let certificate = CertificateDer::from_pem_file(&config.tls_cert)?;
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
    let found = names(data)?;
    ensure!(
        found.is_empty(),
        "the data folder {} must be empty, but it contains {}",
        data.display(),
        contents(&found)
    );
    for path in [&config.credentials_file, &config.tls_cert, &config.tls_key] {
        ensure!(
            !path.exists(),
            "{} exists already and is not replaced",
            path.display()
        );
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
        created.with_context(|| format!("cannot create the folder {}", path.display()))?;
    }

    // Also there without buckets, because a missing file means that a disk may be missing.
    write_new(&config.credentials_file, "", 0o600)?;
    Credentials::default().complete(&config.credentials_file, &config.buckets)?;

    let key = rcgen::KeyPair::generate()?;
    // PBS checks the fingerprint, not the name. The address is not known here.
    let certificate = certificate(vec!["packs3".into()], &key)?;
    write_new(&config.tls_key, &key.serialize_pem(), 0o600)?;
    write_new(&config.tls_cert, &certificate, 0o644)?;

    let fs = RealFs::new(data);
    fs.sync_dir(Path::new(""))?;
    let created = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    create_store(&fs, random()?, created)?;
    Ok(())
}

/// Issues a certificate for these names and addresses.
fn certificate(names: Vec<String>, key: &rcgen::KeyPair) -> anyhow::Result<String> {
    let mut params = rcgen::CertificateParams::new(names)?;
    let now = SystemTime::now();
    // The clock of a client can be behind.
    let (start, end) = (now.checked_sub(ONE_DAY), now.checked_add(TEN_YEARS));
    params.not_before = start.context("the system clock is wrong")?.into();
    params.not_after = end.context("the system clock is wrong")?.into();
    Ok(params.self_signed(key)?.pem())
}

/// Replaces the certificate. The private key stays, so that the two files always fit together.
pub(crate) fn replace_certificate(
    cert: &Path,
    key: &Path,
    names: Vec<String>,
) -> anyhow::Result<()> {
    ensure!(
        (1..=MAX_NAMES).contains(&names.len()),
        "enter 1 to {MAX_NAMES} names or addresses"
    );
    for name in &names {
        let valid = ServerName::try_from(name.as_str()).is_ok();
        ensure!(valid, "{name:?} is not a valid name or address");
    }
    let key = std::fs::read_to_string(key)
        .with_context(|| format!("cannot read the private key {}", key.display()))?;
    let key = rcgen::KeyPair::from_pem(&key)?;
    config::write(cert, &certificate(names, &key)?, 0o644)
}

fn write_new(path: &Path, text: &str, mode: u32) -> anyhow::Result<()> {
    let write = || {
        let mut options = OpenOptions::new();
        let mut file: File = options.write(true).create_new(true).mode(mode).open(path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    };
    write().with_context(|| format!("cannot write {}", path.display()))
}

pub(crate) fn random<const N: usize>() -> anyhow::Result<[u8; N]> {
    let mut bytes = [0; N];
    // Up to 256 bytes always come at once.
    let len = getrandom(&mut bytes, GetRandomFlags::empty())?;
    ensure!(len == N, "the system returned too few random bytes");
    Ok(bytes)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::new();
    for byte in bytes {
        // Writing to a string cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}
