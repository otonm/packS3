//! Secrets never reach the log.

use crate::common::{Home, chunk};
use http::Method;

#[tokio::test]
async fn no_secrets_in_the_log_at_trace_level() {
    let home = Home::new("");
    let mut server = home.start_logging("trace");
    let mut connection = server.connect().await;
    connection.put(&chunk(1), "data").await.unwrap();
    connection.get(&chunk(1)).await;
    connection.client.access_key = "wrong".into();
    let refused = connection.try_send(Method::GET, "/", &[], "").await;
    assert_eq!(refused.unwrap().status, 403);
    let page = http::Request::get("/api/state").header("host", "tower");
    assert!(
        server
            .web(page, "")
            .await
            .1
            .contains(&home.printed("Secret key:"))
    );
    server.terminate();
    server.wait();

    let log = std::fs::read_to_string(home.path("log.txt")).unwrap();
    assert!(log.contains("DEBUG"), "{log}");
    assert!(!log.contains(&home.printed("Secret key:")));
    let key = std::fs::read_to_string(home.path("config/key.pem")).unwrap();
    for line in key.lines().filter(|line| !line.starts_with("---")) {
        assert!(!log.contains(line));
    }
}

#[tokio::test]
async fn the_first_start_does_not_log_the_keys() {
    let home = Home::empty("");
    let mut server = home.start_logging("trace");
    server.terminate();
    server.wait();
    let log = std::fs::read_to_string(home.path("log.txt")).unwrap();
    let keys = std::fs::read_to_string(home.path("config/credentials.toml")).unwrap();
    let keys: Vec<_> = keys.split('"').filter(|part| part.len() >= 20).collect();
    assert_eq!(keys.len(), 2);
    assert!(!keys.iter().any(|key| log.contains(key)));
}
