//! I9: limits on memory, connections and slow clients.

use crate::common::{Home, Server, chunk};
use bytes::Bytes;
use http::Method;
use std::fmt::Write;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{sleep, timeout};

const SECOND: Duration = Duration::from_secs(1);

/// Head of a request as text, for clients that misbehave below HTTP.
fn head(server: &Server, method: Method, path: &str, body: &Bytes) -> String {
    let request = server.client.request(method, path, &[], &[], body);
    let mut text = format!("{} {} HTTP/1.1\r\n", request.method(), request.uri());
    for (name, value) in request.headers() {
        write!(text, "{name}: {}\r\n", value.to_str().unwrap()).unwrap();
    }
    text + "\r\n"
}

#[tokio::test(flavor = "multi_thread")]
async fn i9_200_parallel_uploads_stay_within_the_memory_limit() {
    let home = Home::new("upload_memory = \"16MiB\"");
    let server = Arc::new(home.start());
    let start = server.proc("status", "VmHWM") / 1024;
    let mut uploads = Vec::new();
    for n in 0..200 {
        let mut connection = server.connect().await;
        uploads.push(tokio::spawn(async move {
            connection.put(&chunk(n), vec![1; 1 << 20]).await
        }));
    }
    for upload in uploads {
        assert_eq!(upload.await.unwrap().unwrap().status, 200);
    }
    let peak = server.proc("status", "VmHWM") / 1024;
    // The bodies alone are 200 MiB. 16 MiB are for them, 64 KiB for each connection,
    // and the allocator keeps some for each thread.
    assert!(peak - start < 80, "from {start} to {peak} MiB");
}

/// Nobody can make the metrics grow for ever.
#[tokio::test]
async fn i9_unknown_methods_are_counted_together() {
    let home = Home::new("");
    let server = home.start();
    let mut connection = server.connect().await;
    for n in 0..20 {
        let method = Method::from_bytes(format!("METHOD{n}").as_bytes()).unwrap();
        connection.try_send(method, "/", &[], "").await.unwrap();
    }
    let metrics = server.admin("/metrics").await.1;
    assert!(!metrics.contains("METHOD"), "{metrics}");
    let other = "pbs_s3d_requests_total{method=\"other\"";
    let other: Vec<_> = metrics.lines().filter(|l| l.starts_with(other)).collect();
    assert!(other.len() == 1 && other[0].ends_with(" 20"), "{metrics}");
}

#[tokio::test]
async fn i9_connections_are_limited() {
    let home = Home::new("connections = 2");
    let server = home.start();
    let first = server.connect().await;
    let _second = server.connect().await;
    let third = timeout(SECOND, server.connect_tls(b"http/1.1")).await;
    assert!(third.is_err(), "has to wait");
    drop(first);
    timeout(10 * SECOND, server.connect()).await.unwrap();
}

/// One byte per second is progress, but not enough.
#[tokio::test]
async fn i9_a_slow_upload_is_ended() {
    let home = Home::new("progress_timeout = 2");
    let server = home.start();
    let mut tls = server.connect_tls(b"http/1.1").await.unwrap();
    let body = Bytes::from(vec![1; 1000]);
    let head = head(&server, Method::PUT, &chunk(1), &body);
    tls.write_all(head.as_bytes()).await.unwrap();
    let (mut read, mut write) = tokio::io::split(tls);
    let sending = tokio::spawn(async move {
        while write.write_all(&[1]).await.is_ok() && write.flush().await.is_ok() {
            sleep(SECOND).await;
        }
    });
    let mut reply = Vec::new();
    let end = timeout(8 * SECOND, read.read_to_end(&mut reply)).await;
    assert!(end.is_ok(), "still connected");
    sending.abort();
    // Others are not affected.
    let mut connection = server.connect().await;
    assert_eq!(connection.get(&chunk(1)).await.status, 404);
}

#[tokio::test]
async fn i9_a_client_that_stops_reading_is_disconnected() {
    let home = Home::new("progress_timeout = 1");
    let server = home.start();
    let mut connection = server.connect().await;
    connection.put(&chunk(1), vec![1; 50 << 20]).await.unwrap();
    let mut tls = server.connect_tls(b"http/1.1").await.unwrap();
    let head = head(&server, Method::GET, &chunk(1), &Bytes::new());
    tls.write_all(head.as_bytes()).await.unwrap();
    sleep(4 * SECOND).await;
    let mut received = Vec::new();
    let _ = tls.read_to_end(&mut received).await;
    assert!(received.len() < 50 << 20, "got everything");
}

/// The answer to an open question in the plan: hyper's header timeout also runs while a
/// connection is idle. The connection is closed properly, so clients just open a new one.
#[tokio::test]
async fn i9_idle_connections_are_closed_cleanly() {
    let home = Home::new("header_timeout = 2");
    let server = home.start();
    let mut tls = server.connect_tls(b"http/1.1").await.unwrap();
    for _ in 0..2 {
        // Each request starts the time anew.
        sleep(Duration::from_millis(1200)).await;
        let head = head(&server, Method::GET, &chunk(1), &Bytes::new());
        tls.write_all(head.as_bytes()).await.unwrap();
        let mut start = [0; 12];
        tls.read_exact(&mut start).await.unwrap();
        assert_eq!(&start, b"HTTP/1.1 404");
        let mut rest = vec![0; 4096];
        assert!(tls.read(&mut rest).await.unwrap() > 0);
    }
    let mut rest = Vec::new();
    let end = timeout(5 * SECOND, tls.read_to_end(&mut rest)).await;
    // Without a proper end of the TLS stream this would be an error.
    end.unwrap().unwrap();

    // A head that never ends does not hold a connection either.
    let mut tls = server.connect_tls(b"http/1.1").await.unwrap();
    tls.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    let end = timeout(5 * SECOND, tls.read_to_end(&mut rest)).await;
    end.unwrap().unwrap();
}
