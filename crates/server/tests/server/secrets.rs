//! I11: secrets never reach the log.

use crate::common::{Home, chunk};
use http::Method;

#[tokio::test]
async fn i11_no_secrets_in_the_log_at_trace_level() {
    let home = Home::new("");
    let mut server = home.start_logging("trace");
    let mut connection = server.connect().await;
    connection.put(&chunk(1), "data").await.unwrap();
    connection.get(&chunk(1)).await;
    connection.client.access_key = "wrong".into();
    let refused = connection.try_send(Method::GET, "/", &[], "").await;
    assert_eq!(refused.unwrap().status, 403);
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
