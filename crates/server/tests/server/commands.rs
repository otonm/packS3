//! `init`, `serve`, `healthcheck` and the admin endpoint.

use crate::common::{Home, chunk, mode, program};
use http::Method;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

#[test]
fn init_creates_store_credentials_and_certificate() {
    let home = Home::new("");
    assert!(home.path("data/STORE").exists());
    for name in ["credentials.toml", "key.pem"] {
        assert_eq!(mode(&home.path("config").join(name)), 0o600);
    }
    assert!(home.printed("Access key:").len() >= 16);
    assert!(home.printed("Secret key:").len() >= 40);
    // 32 bytes with colons, as PBS wants it.
    assert_eq!(home.printed("Fingerprint:").len(), 95);
    let other = Home::new("");
    assert_ne!(home.printed("Secret key:"), other.printed("Secret key:"));
}

#[test]
fn init_refuses_to_replace_anything() {
    let home = Home::new("");
    let credentials = std::fs::read(home.path("config/credentials.toml")).unwrap();
    assert!(!home.run("init").status.success());
    let after = std::fs::read(home.path("config/credentials.toml")).unwrap();
    assert_eq!(after, credentials);

    let home = Home::empty("");
    std::fs::write(home.path("data/other"), "x").unwrap();
    assert!(!home.run("init").status.success());
    assert_eq!(std::fs::read_dir(home.path("data")).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(home.path("config")).unwrap().count(), 0);

    // A missing directory can mean that the array is not mounted.
    let home = Home::empty("");
    std::fs::remove_dir(home.path("data")).unwrap();
    assert!(!home.run("init").status.success());
    assert!(!home.path("data").exists());
}

/// A wrong owner is likely at the first try. The second one must work.
#[test]
fn init_leaves_nothing_behind_when_it_fails() {
    for name in ["data", "config"] {
        let home = Home::empty("");
        let set = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(home.path(name), mode).unwrap();
        };
        set(0o500);
        let output = home.run("init");
        assert!(!output.status.success());
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(text.contains(home.path(name).to_str().unwrap()), "{text}");
        set(0o700);
        assert!(home.run("init").status.success());
        for dir in ["data/segments", "data/deletes"] {
            assert_eq!(mode(&home.path(dir)), 0o700);
        }
    }
}

#[test]
fn serve_refuses_unsafe_or_wrong_setups() {
    let refused = |home: &Home, why: &str| {
        let output = home.run("serve");
        assert!(!output.status.success());
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(text.contains(why), "{text}");
    };
    for name in ["config/credentials.toml", "config/key.pem"] {
        let home = Home::new("");
        let open = std::fs::Permissions::from_mode(0o640);
        std::fs::set_permissions(home.path(name), open).unwrap();
        refused(&home, "0600");
    }
    refused(&Home::empty("typo = 1"), "typo");
    refused(&Home::empty("upload_memory = \"much\""), "upload_memory");
    refused(&Home::empty("[compaction]\nrate = \"0MiB\""), "rate");
    // Keys without a store: the disk with the data is probably missing.
    let home = Home::new("");
    std::fs::rename(home.path("data"), home.path("away")).unwrap();
    std::fs::create_dir(home.path("data")).unwrap();
    refused(&home, "STORE");
    assert_eq!(std::fs::read_dir(home.path("data")).unwrap().count(), 0);
    // Data without keys.
    let home = Home::empty("");
    std::fs::write(home.path("data/other"), "x").unwrap();
    refused(
        &home,
        "must be empty at the first start, but it contains \"other\"",
    );
    assert_eq!(std::fs::read_dir(home.path("data")).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(home.path("config")).unwrap().count(), 0);
    // A store without its keys.
    let home = Home::new("");
    std::fs::remove_file(home.path("config/credentials.toml")).unwrap();
    refused(&home, "credentials.toml");
    refused(&home, "settings or keys are missing");
    // A folder with the wrong owner.
    let home = Home::empty("");
    let locked = std::fs::Permissions::from_mode(0o500);
    std::fs::set_permissions(home.path("data"), locked).unwrap();
    refused(&home, "access denied: this program runs as user");
    refused(&Home::empty("connections = 99999999999"), "connections");
}

#[tokio::test]
async fn objects_survive_a_clean_restart() {
    let home = Home::new("");
    let mut server = home.start();
    let mut connection = server.connect().await;
    let reply = connection.put(&chunk(1), "data").await.unwrap();
    assert_eq!(reply.status, 200);
    assert!(reply.headers.contains_key("etag"));
    server.terminate();
    assert!(server.wait().success());
    // Sealed, so that the next start need not scan it: header, data, footer, trailer.
    let segment = std::fs::metadata(home.path("data/segments/0000000001.seg"));
    assert_eq!(segment.unwrap().len(), 4 * 4096);

    let server = home.start();
    let mut connection = server.connect().await;
    assert_eq!(connection.get(&chunk(1)).await.body, "data");
}

#[tokio::test]
async fn shutdown_finishes_running_requests() {
    let home = Home::new("");
    let mut server = home.start();
    let mut busy = server.connect().await;
    let _idle = server.connect().await;
    let upload = tokio::spawn(async move { busy.put(&chunk(1), vec![1; 50 << 20]).await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    server.terminate();
    assert_eq!(upload.await.unwrap().unwrap().status, 200);
    assert!(server.wait().success());
    let server = home.start();
    let mut connection = server.connect().await;
    assert_eq!(connection.get(&chunk(1)).await.body.len(), 50 << 20);
}

#[tokio::test]
async fn only_http_1_is_offered() {
    let home = Home::new("");
    let server = home.start();
    assert!(server.connect_tls(b"h2").await.is_err());
    assert!(server.connect_tls(b"http/1.1").await.is_ok());
}

#[tokio::test]
async fn health_and_metrics() {
    let home = Home::new("");
    let mut server = home.start();
    let port = server.admin.strip_prefix("127.0.0.1:").unwrap().to_owned();
    let healthy = || {
        let mut command = program();
        command.args(["healthcheck", "--port", &port]);
        command.output().unwrap().status.success()
    };
    assert!(healthy());
    // The configuration names the port that the system chose.
    let config = std::fs::read_to_string(home.path("config.toml")).unwrap();
    let config = config.replace("admin_port = 0", &format!("admin_port = {port}"));
    std::fs::write(home.path("config.toml"), config).unwrap();
    assert!(home.run("healthcheck").status.success());
    let mut connection = server.connect().await;
    connection.put(&chunk(1), vec![1; 5000]).await.unwrap();
    connection.put(&chunk(1), vec![1; 5000]).await.unwrap();
    assert_eq!(server.admin("/healthz").await.1, "ok\n");
    let metrics = server.admin("/metrics").await.1;
    for line in [
        "packs3_requests_total{method=\"PUT\",status=\"200\"} 1",
        "packs3_requests_total{method=\"PUT\",status=\"412\"} 1",
        "packs3_objects 1",
        "packs3_segments 1",
        "packs3_batches_total 1",
        "packs3_operations_total 1",
        "packs3_damaged_reads_total 0",
        "packs3_compactions_total 0",
        "packs3_read_only 0",
    ] {
        assert!(metrics.lines().any(|l| l == line), "{line}: {metrics}");
    }
    for name in [
        "packs3_commit_seconds_total",
        "packs3_sync_seconds_total",
        "packs3_live_bytes",
        "packs3_segment_bytes",
    ] {
        assert!(metrics.contains(&format!("\n{name} ")), "{name}");
    }
    server.terminate();
    server.wait();
    assert!(!healthy());
    assert!(!home.run("healthcheck").status.success());
}

#[tokio::test]
async fn small_segments_are_merged_unless_switched_off() {
    for enabled in [false, true] {
        let lines = format!("[compaction]\nenabled = {enabled}\nrate = \"1MiB\"\nidle = 1");
        let home = Home::new(&lines);
        for n in 1..=2 {
            let mut server = home.start();
            let mut connection = server.connect().await;
            connection.put(&chunk(n), "data").await.unwrap();
            server.terminate();
            assert!(server.wait().success());
        }
        let server = home.start();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let metrics = server.admin("/metrics").await.1;
        let line = format!("packs3_compactions_total {}", u8::from(enabled));
        assert!(metrics.lines().any(|l| l == line), "{line}: {metrics}");
        let segments = std::fs::read_dir(home.path("data/segments")).unwrap();
        assert_eq!(segments.count(), if enabled { 1 } else { 2 });
        let mut connection = server.connect().await;
        for n in 1..=2 {
            assert_eq!(connection.get(&chunk(n)).await.body, "data");
        }
    }
}

#[tokio::test]
async fn fsck_finds_damage() {
    let home = Home::new("");
    let mut server = home.start();
    let mut connection = server.connect().await;
    connection.put(&chunk(1), vec![1; 5000]).await.unwrap();
    assert!(!home.run("fsck").status.success(), "in use");
    server.terminate();
    server.wait();
    let output = home.run("fsck");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("1 objects"), "{text}");
    let path = home.path("data/segments/0000000001.seg");
    let mut segment = std::fs::read(&path).unwrap();
    segment[4096 + 2000] ^= 1;
    std::fs::write(&path, segment).unwrap();
    let output = home.run("fsck");
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains(chunk(1).trim_start_matches("/pbs/")),
        "{text}"
    );
}

/// An idle server lets the disks sleep.
#[tokio::test]
async fn no_disk_access_when_idle() {
    let home = Home::new("[compaction]\nidle = 1");
    let server = home.start();
    let mut connection = server.connect().await;
    connection.put(&chunk(1), "data").await.unwrap();
    connection.get(&chunk(1)).await;
    // Long enough to look for something to compact, and to find nothing.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let names = [
        "rchar",
        "wchar",
        "syscr",
        "syscw",
        "read_bytes",
        "write_bytes",
    ];
    let io = || names.map(|name| server.proc("io", name));
    let before = io();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(io(), before);
}

/// The template of Unraid sets the variable.
#[test]
fn the_log_level_comes_from_the_environment() {
    for (level, shown) in [("info", false), ("debug", true)] {
        let home = Home::new("");
        // The start fails after the first messages.
        std::fs::remove_file(home.path("data/STORE")).unwrap();
        let mut program = program();
        program.env("PACKS3_LOG_LEVEL", level).arg("serve");
        let output = program.arg("--config").arg(home.path("config.toml"));
        let text = String::from_utf8(output.output().unwrap().stderr).unwrap();
        assert_eq!(text.contains("DEBUG"), shown, "{text}");
    }
}

#[tokio::test]
async fn wrong_credentials_are_refused_and_logged() {
    let home = Home::new("");
    let server = home.start();
    let mut connection = server.connect().await;
    connection.client.secret_key = "wrong".into();
    for _ in 0..50 {
        let reply = connection.try_send(Method::GET, "/", &[], "").await;
        assert_eq!(reply.unwrap().status, 403);
    }
    let log = std::fs::read_to_string(home.path("log.txt")).unwrap();
    assert!(
        log.contains("refused") && log.contains("127.0.0.1"),
        "{log}"
    );
    // Nobody can fill the disk with these.
    assert!(log.lines().count() < 10, "{log}");
}

#[tokio::test]
async fn usual_replies_are_not_logged_but_disk_errors_are() {
    let home = Home::new("");
    let server = home.start();
    let mut connection = server.connect().await;
    let log = || std::fs::read_to_string(home.path("log.txt")).unwrap();
    connection.put(&chunk(1), "data").await.unwrap();
    let before = log();
    let again = connection.put(&chunk(1), "data").await.unwrap();
    assert_eq!(again.status, 412);
    assert_eq!(connection.get(&chunk(2)).await.status, 404);
    assert_eq!(log(), before);
    let segment = home.path("data/segments/0000000001.seg");
    let segment = std::fs::File::options().write(true).open(segment);
    segment.unwrap().set_len(4096).unwrap();
    assert_eq!(connection.get(&chunk(1)).await.status, 500);
    assert!(log().contains("ERROR s3api"), "{}", log());
}
