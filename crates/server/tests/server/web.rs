//! The web page: first start, statistics, settings, and who may use it.

use crate::common::{Home, Server, chunk, mode};
use http::{Method, Request};
use serde_json::{Value, json};
use std::sync::Arc;
use testkit::Connection;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

async fn state(server: &Server) -> Value {
    let request = Request::get("/api/state").header("host", "tower.local:9080");
    let (status, text) = server.web(request, "").await;
    assert_eq!(status, 200, "{text}");
    serde_json::from_str(&text).unwrap()
}

async fn save(server: &Server, settings: &Value) -> (u16, String) {
    post(server, "/api/settings", settings).await
}

async fn post(server: &Server, path: &str, body: &Value) -> (u16, String) {
    let request = Request::post(path)
        .header("host", "tower.local:9080")
        .header("origin", "http://tower.local:9080")
        .header("content-type", "application/json");
    let (status, text) = server.web(request, &body.to_string()).await;
    (status.as_u16(), text)
}

/// Fills in the keys that the page shows for this bucket.
async fn use_shown_keys(server: &mut Server, bucket: &str) {
    let state = state(server).await;
    let mut keys = state["keys"].as_array().unwrap().iter();
    let key = keys.find(|key| key["bucket"] == bucket).unwrap();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    server.client.access_key = text(&key["access_key"]);
    server.client.secret_key = text(&key["secret_key"]);
    server.fingerprint = text(&state["fingerprint"]);
}

#[tokio::test]
async fn the_first_start_creates_everything() {
    let home = Home::empty("");
    let mut server = home.start();
    use_shown_keys(&mut server, "pbs").await;
    let mut connection = server.connect().await;
    let reply = connection.put(&chunk(1), "data").await.unwrap();
    assert_eq!(reply.status, 200);
    // Later starts keep it.
    server.terminate();
    assert!(server.wait().success());
    let mut server = home.start();
    use_shown_keys(&mut server, "pbs").await;
    let mut connection = server.connect().await;
    assert_eq!(connection.get(&chunk(1)).await.body, "data");
}

#[tokio::test]
async fn starts_without_buckets() {
    let home = Home::empty("");
    let config = std::fs::read_to_string(home.path("config.toml")).unwrap();
    let config = config.replace("[\"pbs\"]", "[]");
    std::fs::write(home.path("config.toml"), config).unwrap();
    let mut server = home.start();
    assert_eq!(state(&server).await["keys"], json!([]));
    assert_eq!(mode(&home.path("config/credentials.toml")), 0o600);
    // Later starts too.
    server.terminate();
    assert!(server.wait().success());
    let mut server = home.start();

    let mut settings = state(&server).await["settings"].clone();
    settings["buckets"] = json!(["pbs"]);
    assert_eq!(save(&server, &settings).await, (200, String::new()));
    server.wait_until_started(2);
    use_shown_keys(&mut server, "pbs").await;
    let mut connection = server.connect().await;
    let reply = connection.put(&chunk(1), "data").await.unwrap();
    assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn shows_what_is_stored() {
    let home = Home::new("");
    let server = home.start();
    let mut connection = server.connect().await;
    connection.put(&chunk(1), "12345").await.unwrap();
    connection.put(&chunk(2), "123").await.unwrap();
    connection.put("/pbs/ds/vm/100/x", "12").await.unwrap();
    // An upload in parts, up to the first part.
    let query = [("uploads", "")];
    let reply = connection.send(Method::POST, "/pbs/x", &query, &[], "".into());
    let reply = reply.await.unwrap();
    let text = std::str::from_utf8(&reply.body).unwrap();
    let id = text.split("UploadId>").nth(1).unwrap();
    let query = [("partNumber", "1"), ("uploadId", id.trim_end_matches("</"))];
    let reply = connection.send(Method::PUT, "/pbs/x", &query, &[], "1234567".into());
    assert_eq!(reply.await.unwrap().status, 200);
    let state = state(&server).await;
    assert_eq!(
        state["port"],
        server
            .address
            .rsplit_once(':')
            .unwrap()
            .1
            .parse::<u16>()
            .unwrap()
    );
    assert_eq!(state["read_only"], false);
    assert!(state["free_bytes"].as_u64().unwrap() > 0);
    let expected = json!([{
        "name": "pbs", "objects": 3, "bytes": 10,
        "datastores": [{"name": "ds", "chunks": 2, "bytes": 8}],
    }]);
    assert_eq!(state["usage"], expected);
    assert_eq!(state["unfinished"], 7);
}

#[tokio::test]
async fn saving_settings_restarts_with_them() {
    let home = Home::new("header_timeout = 20");
    let mut server = home.start();
    let mut connection = server.connect().await;
    connection.put(&chunk(1), "data").await.unwrap();
    let pid = server.pid();

    let mut settings = state(&server).await["settings"].clone();
    assert_eq!(settings["header_timeout"], 20);
    assert_eq!(settings["upload_memory"], 128);
    settings["buckets"] = json!(["pbs", "second"]);
    settings["upload_memory"] = json!(32);
    settings["compaction"] = json!(false);
    assert_eq!(save(&server, &settings).await, (200, String::new()));
    server.wait_until_started(2);

    assert_eq!(server.pid(), pid);
    assert_eq!(state(&server).await["settings"], settings);
    let mut connection = server.connect().await;
    assert_eq!(connection.get(&chunk(1)).await.body, "data");
    let reply = connection.put("/second/file", "x").await.unwrap();
    assert_eq!(reply.status, 403);
    use_shown_keys(&mut server, "second").await;
    let mut connection = server.connect().await;
    let reply = connection.put("/second/file", "x").await.unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(connection.get(&chunk(1)).await.status, 403);
    // What the page does not show is kept.
    let text = std::fs::read_to_string(home.path("config.toml")).unwrap();
    assert!(text.contains("admin_port = 0"), "{text}");
    server.terminate();
    assert!(server.wait().success());
}

/// Uploads one part, and returns the upload's id and the part's entity tag.
async fn upload_part(connection: &mut Connection, path: &str) -> (String, String) {
    let reply = connection.send(Method::POST, path, &[("uploads", "")], &[], "".into());
    let reply = reply.await.unwrap();
    let text = std::str::from_utf8(&reply.body).unwrap();
    let id = text.split("UploadId>").nth(1).unwrap();
    let id = id.trim_end_matches("</").to_owned();
    let query = [("partNumber", "1"), ("uploadId", id.as_str())];
    let reply = connection.send(Method::PUT, path, &query, &[], "1234567".into());
    let reply = reply.await.unwrap();
    assert_eq!(reply.status, 200);
    let etag = reply.headers["etag"].to_str().unwrap().to_owned();
    (id, etag)
}

/// Two buckets, the first with an object of each kind and an unfinished upload.
async fn with_two_buckets(home: &Home) -> Server {
    let mut server = home.start();
    let mut settings = state(&server).await["settings"].clone();
    settings["buckets"] = json!(["pbs", "pbs2"]);
    assert_eq!(save(&server, &settings).await.0, 200);
    server.wait_until_started(2);
    let mut connection = server.connect().await;
    for n in 1..=3 {
        let reply = connection.put(&chunk(n), "data").await.unwrap();
        assert_eq!(reply.status, 200);
    }
    let (id, etag) = upload_part(&mut connection, "/pbs/large").await;
    let list = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{etag}</ETag></Part>\
         </CompleteMultipartUpload>"
    );
    let query = [("uploadId", id.as_str())];
    let reply = connection.send(Method::POST, "/pbs/large", &query, &[], list.into());
    assert_eq!(reply.await.unwrap().status, 200);
    upload_part(&mut connection, "/pbs/unfinished").await;
    use_shown_keys(&mut server, "pbs2").await;
    let mut connection = server.connect().await;
    let reply = connection.put("/pbs2/file", "x").await.unwrap();
    assert_eq!(reply.status, 200);
    let state = state(&server).await;
    assert_eq!(state["usage"].as_array().unwrap().len(), 2);
    assert_eq!(state["usage"][0]["objects"], 4);
    assert_eq!(state["unfinished"], 7);
    server
}

fn only_the_second_is_left(state: &Value) {
    let left = json!([{"name": "pbs2", "objects": 1, "bytes": 1, "datastores": []}]);
    assert_eq!(state["usage"], left);
    assert_eq!(state["unfinished"], 0);
}

#[tokio::test]
async fn removing_a_bucket_deletes_its_data_and_key() {
    let home = Home::new("");
    let mut server = with_two_buckets(&home).await;
    let before = state(&server).await;
    let mut settings = before["settings"].clone();
    settings["buckets"] = json!(["pbs2"]);
    // An outdated page does not know what it would delete.
    for delete in [json!([]), json!(["pbs2"]), json!(["pbs", "other"])] {
        settings["delete"] = delete;
        assert_eq!(save(&server, &settings).await.0, 400);
    }
    assert_eq!(state(&server).await["usage"], before["usage"]);
    settings["delete"] = json!(["pbs"]);
    assert_eq!(save(&server, &settings).await, (200, String::new()));
    server.wait_until_started(3);
    only_the_second_is_left(&state(&server).await);
    let config = std::fs::read_to_string(home.path("config.toml")).unwrap();
    assert!(!config.contains("deleted_buckets"), "{config}");
    let mut connection = server.connect().await;
    assert_eq!(connection.get("/pbs2/file").await.body, "x");

    // Added again, it is a new one.
    settings["buckets"] = json!(["pbs", "pbs2"]);
    settings["delete"] = json!([]);
    assert_eq!(save(&server, &settings).await.0, 200);
    server.wait_until_started(4);
    let after = state(&server).await;
    assert_ne!(after["keys"][0], before["keys"][0]);
    assert_eq!(after["keys"][1], before["keys"][1]);
    only_the_second_is_left(&after);
    assert_eq!(mode(&home.path("config/credentials.toml")), 0o600);
}

#[tokio::test]
async fn only_buckets_removed_on_the_page_are_deleted() {
    let home = Home::new("");
    let mut server = with_two_buckets(&home).await;
    let usage = state(&server).await["usage"].clone();
    let file = home.path("config.toml");
    let config = std::fs::read_to_string(&file).unwrap();
    let both = "buckets = [\"pbs\", \"pbs2\"]\n";
    assert!(config.contains(both), "{config}");
    for (lines, deleted) in [
        // Taken out by hand, or by restoring an older file.
        ("buckets = [\"pbs2\"]\n", false),
        // A bucket in use.
        (
            "buckets = [\"pbs\", \"pbs2\"]\ndeleted_buckets = [\"pbs\"]\n",
            false,
        ),
        // The start after a crash.
        ("buckets = [\"pbs2\"]\ndeleted_buckets = [\"pbs\"]\n", true),
    ] {
        server.terminate();
        assert!(server.wait().success());
        std::fs::write(&file, config.replace(both, lines)).unwrap();
        server = home.start();
        let state = state(&server).await;
        if deleted {
            only_the_second_is_left(&state);
        } else {
            assert_eq!(state["usage"], usage);
        }
    }
}

#[tokio::test]
async fn a_new_key_replaces_the_old_one() {
    let home = Home::new("");
    let mut server = home.start();
    let mut settings = state(&server).await["settings"].clone();
    settings["buckets"] = json!(["pbs", "second"]);
    assert_eq!(save(&server, &settings).await.0, 200);
    server.wait_until_started(2);
    let before = state(&server).await["keys"].clone();

    assert_eq!(post(&server, "/api/key", &json!("other")).await.0, 400);
    assert_eq!(state(&server).await["keys"], before);
    assert_eq!(post(&server, "/api/key", &json!("pbs")).await.0, 200);
    server.wait_until_started(3);

    let after = state(&server).await["keys"].clone();
    assert_ne!(after[0]["access_key"], before[0]["access_key"]);
    assert_ne!(after[0]["secret_key"], before[0]["secret_key"]);
    assert_eq!(after[1], before[1]);
    assert_eq!(mode(&home.path("config/credentials.toml")), 0o600);
    // The client still has the old key.
    let mut connection = server.connect().await;
    assert_eq!(connection.get(&chunk(1)).await.status, 403);
    use_shown_keys(&mut server, "pbs").await;
    let mut connection = server.connect().await;
    assert_eq!(connection.get(&chunk(1)).await.status, 404);
}

#[tokio::test]
async fn wrong_settings_change_nothing() {
    let home = Home::new("");
    let server = home.start();
    let before = std::fs::read(home.path("config.toml")).unwrap();
    let good = state(&server).await["settings"].clone();
    for (name, value) in [
        ("buckets", json!(["Not valid"])),
        ("region", json!("")),
        ("upload_memory", json!(0)),
        ("connections", json!(0)),
        ("idle", json!(-1)),
        ("other", json!(1)),
    ] {
        let mut settings = good.clone();
        settings[name] = value;
        let (status, text) = save(&server, &settings).await;
        assert_eq!(status, 400, "{name}: {text}");
        assert!(!text.is_empty());
    }
    assert_eq!(std::fs::read(home.path("config.toml")).unwrap(), before);
    assert_eq!(state(&server).await["settings"], good);
}

/// Connects like Home Assistant, which trusts a certificate file and checks the name.
async fn connects(server: &Server, pem: &str, name: &'static str) -> bool {
    let mut roots = RootCertStore::empty();
    let cert = CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
    roots.add(cert).unwrap();
    #[allow(deprecated, reason = "the server uses the same")]
    let provider = Arc::new(ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = TcpStream::connect(&server.address).await.unwrap();
    let name = ServerName::try_from(name).unwrap();
    let connector = TlsConnector::from(Arc::new(config));
    connector.connect(name, tcp).await.is_ok()
}

async fn certificate(server: &Server) -> String {
    let request = Request::get("/cert.pem").header("host", "tower");
    let (status, pem) = server.web(request, "").await;
    assert_eq!(status, 200);
    pem
}

#[tokio::test]
async fn a_new_certificate_is_valid_for_the_chosen_names() {
    let home = Home::new("");
    let mut server = home.start();
    let old = certificate(&server).await;
    assert!(connects(&server, &old, "packs3").await);
    assert!(!connects(&server, &old, "127.0.0.1").await);
    let before = state(&server).await;
    assert_eq!(before["certificate_fits"], false);
    let key = std::fs::read(home.path("config/key.pem")).unwrap();

    let names = json!(["127.0.0.1", "tower.local", "fd00::1"]);
    assert_eq!(post(&server, "/api/certificate", &names).await.0, 200);
    server.wait_until_started(2);

    let new = certificate(&server).await;
    for name in ["127.0.0.1", "tower.local", "fd00::1"] {
        assert!(connects(&server, &new, name).await, "{name}");
    }
    assert!(!connects(&server, &new, "127.0.0.2").await);
    assert!(!connects(&server, &old, "packs3").await);
    let after = state(&server).await;
    assert_eq!(after["certificate_fits"], true);
    assert_ne!(after["fingerprint"], before["fingerprint"]);
    assert_eq!(after["keys"], before["keys"]);
    assert_eq!(std::fs::read(home.path("config/key.pem")).unwrap(), key);
    // The page shows the fingerprint that PBS sees.
    use_shown_keys(&mut server, "pbs").await;
    server.connect().await;
}

#[tokio::test]
async fn wrong_names_keep_the_certificate() {
    let home = Home::new("");
    let server = home.start();
    let before = certificate(&server).await;
    let many = json!(vec!["a"; 33]);
    for names in [
        json!([]),
        json!([""]),
        json!(["https://tower"]),
        json!(["a b"]),
        json!(["10.0.0.1:9443"]),
        json!("tower"),
        many,
    ] {
        let (status, text) = post(&server, "/api/certificate", &names).await;
        assert_eq!(status, 400, "{names}: {text}");
    }
    let foreign = Request::post("/api/certificate")
        .header("host", "tower")
        .header("origin", "http://evil.example.com")
        .header("content-type", "application/json");
    assert_eq!(server.web(foreign, "[\"tower\"]").await.0, 403);
    assert_eq!(certificate(&server).await, before);
}

/// Without a login, a page on the internet must not reach this one through the user's browser.
#[tokio::test]
async fn other_websites_are_kept_out() {
    let home = Home::new("");
    let server = home.start();
    let settings = state(&server).await["settings"].to_string();
    for host in [
        "192.168.1.5:9080",
        "[fd00::1]:9080",
        "tower",
        "TOWER.local",
        "nas.lan",
        "tower.tail1234.ts.net:9080",
    ] {
        let request = Request::get("/api/state").header("host", host);
        assert_eq!(server.web(request, "").await.0, 200, "{host}");
    }
    // A name that its owner can point at this machine.
    for host in [
        "evil.example.com",
        "evil.example.com:9080",
        "192.168.1.5.example.com",
        "tower.ts.net.example.com",
        "evilts.net",
    ] {
        for path in ["/", "/api/state"] {
            let request = Request::get(path).header("host", host);
            assert_eq!(server.web(request, "").await.0, 403, "{host}");
        }
    }
    let post = || Request::post("/api/settings").header("host", "tower:9080");
    let json = |request: http::request::Builder| request.header("content-type", "application/json");
    for request in [
        json(post().header("origin", "http://evil.example.com")),
        json(post().header("origin", "null")),
        json(post()),
        post()
            .header("origin", "http://tower:9080")
            .header("content-type", "text/plain"),
    ] {
        assert_eq!(server.web(request, &settings).await.0, 403);
    }
    let large = json(post().header("origin", "http://tower:9080"));
    assert_eq!(server.web(large, &" ".repeat(100_000)).await.0, 400);
}

#[tokio::test]
async fn serves_the_page() {
    let home = Home::new("");
    let server = home.start();
    let request = Request::get("/").header("host", "tower");
    let (status, text) = server.web(request, "").await;
    assert_eq!(status, 200);
    assert!(text.starts_with("<!DOCTYPE html>"));
    // Only what is shown on request comes with the keys.
    assert!(!text.contains(&home.printed("Secret key:")));
    let request = Request::get("/icon.svg").header("host", "tower");
    let (status, text) = server.web(request, "").await;
    assert_eq!(status, 200);
    assert!(text.starts_with("<svg"));
    let request = Request::get("/other").header("host", "tower");
    assert_eq!(server.web(request, "").await.0, 404);
}
