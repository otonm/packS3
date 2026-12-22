//! Nothing acknowledged is lost after `kill -9` of the real program.

use crate::common::{Home, chunk};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

const ROUNDS: u32 = 100;

fn body(n: u32) -> Vec<u8> {
    let len = usize::try_from(n.wrapping_mul(7919) % 60_000).unwrap();
    n.to_le_bytes().into_iter().cycle().take(len).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn kill_9_loses_no_acknowledged_chunk() {
    let home = Home::new("");
    let next = Arc::new(AtomicU32::new(0));
    let mut stored: Vec<u32> = Vec::new();
    let mut last: Vec<u32> = Vec::new();
    for round in 0..ROUNDS {
        let mut server = home.start();
        let mut connection = server.connect().await;
        for n in &last {
            let reply = connection.get(&chunk(*n)).await;
            assert_eq!(reply.status, 200, "round {round}, chunk {n}");
            assert_eq!(reply.body, body(*n), "round {round}, chunk {n}");
        }
        let mut uploads = Vec::new();
        for _ in 0..4 {
            let mut connection = server.connect().await;
            let next = Arc::clone(&next);
            uploads.push(tokio::spawn(async move {
                let mut done = Vec::new();
                loop {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    match connection.put(&chunk(n), body(n)).await {
                        Ok(reply) if reply.status == 200 => done.push(n),
                        _ => return done,
                    }
                }
            }));
        }
        let wait = 5 + u64::from(round.wrapping_mul(37) % 60);
        tokio::time::sleep(Duration::from_millis(wait)).await;
        server.child.kill().unwrap();
        server.wait();
        last.clear();
        for upload in uploads {
            last.extend(upload.await.unwrap());
        }
        stored.extend(&last);
    }
    let server = home.start();
    let mut connection = server.connect().await;
    for n in &stored {
        assert_eq!(connection.get(&chunk(*n)).await.body, body(*n), "chunk {n}");
    }
    assert!(stored.len() > 200, "only {} uploads", stored.len());
}
