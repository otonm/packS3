//! Objects that are uploaded in parts, as Home Assistant does it.

use super::*;
use store::ObjectKey;

const DAY: u64 = 24 * 60 * 60;

fn now() -> u64 {
    u64::try_from(jiff::Timestamp::now().as_second()).unwrap()
}

impl Server {
    /// A new process on the same disk.
    fn restart(&self) -> Self {
        self.store.shutdown();
        Self::on(self.fs.clone(), 1 << 20, 1 << 20).unwrap()
    }

    pub(crate) async fn start(&self, key: &str) -> Reply {
        let path = format!("/pbs/{key}");
        self.request(Method::POST, &path, &[("uploads", "")], &[], "")
            .await
    }

    async fn started(&self, key: &str) -> String {
        let reply = self.start(key).await.expect(200);
        values(reply.text(), "UploadId").pop().unwrap()
    }

    async fn part(&self, key: &str, id: &str, n: u32, body: impl Into<Bytes>) -> Reply {
        let n = n.to_string();
        let query = [("partNumber", n.as_str()), ("uploadId", id)];
        let path = format!("/pbs/{key}");
        self.request(Method::PUT, &path, &query, &[], body).await
    }

    async fn complete(&self, key: &str, id: &str, parts: &[(u32, String)]) -> Reply {
        let part = |(n, etag): &(u32, String)| {
            format!("<Part><PartNumber>{n}</PartNumber><ETag>{etag}</ETag></Part>")
        };
        let parts: String = parts.iter().map(part).collect();
        let xml = format!("<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>");
        let path = format!("/pbs/{key}");
        self.request(Method::POST, &path, &[("uploadId", id)], &[], xml)
            .await
    }

    async fn abort(&self, key: &str, id: &str) -> Reply {
        let path = format!("/pbs/{key}");
        self.request(Method::DELETE, &path, &[("uploadId", id)], &[], "")
            .await
    }

    /// The whole way. Returns the first reply that is not a success, or the last one.
    async fn upload(&self, key: &str, bodies: &[&str]) -> Reply {
        let started = self.start(key).await;
        if started.status != 200 {
            return started;
        }
        let id = values(started.text(), "UploadId").pop().unwrap();
        let mut parts = Vec::new();
        for (n, body) in (1..).zip(bodies) {
            let reply = self.part(key, &id, n, (*body).to_owned()).await;
            if reply.status != 200 {
                return reply;
            }
            parts.push((n, reply.header("etag").to_owned()));
        }
        self.complete(key, &id, &parts).await
    }

    /// What is stored out of sight.
    fn hidden(&self, prefix: &str) -> usize {
        let page = self.store.reader().list("+large", prefix, "", 1000);
        page.entries.len()
    }
}

#[tokio::test]
async fn an_object_in_parts_looks_like_any_other() {
    let s = Server::new();
    let reply = s.upload("ha/b.tar", &["first,", "second,", "third"]).await;
    let etag = values(reply.expect(200).text(), "ETag").pop().unwrap();
    s.put("ha/a.json", "x").await.expect(200);
    for s in [&s, &s.restart()] {
        for (method, body) in [(Method::GET, "first,second,third"), (Method::HEAD, "")] {
            let reply = s.request(method, "/pbs/ha/b.tar", &[], &[], "").await;
            let reply = reply.expect(200);
            assert_eq!(reply.header("content-length"), "18");
            assert_eq!(reply.header("etag"), etag.replace("&quot;", "\""));
            assert!(reply.header("last-modified").ends_with(" GMT"));
            assert_eq!(reply.body, body);
        }
        let list = s.list(&[("prefix", "ha/")]).await;
        assert_eq!(values(list.text(), "Key"), ["ha/a.json", "ha/b.tar"]);
        assert_eq!(values(list.text(), "Size"), ["1", "18"]);
        assert_eq!(values(list.text(), "ETag")[1], etag);
        // The entry of the upload is gone.
        assert_eq!((s.hidden("upload/"), s.hidden("part/")), (0, 3));
    }
}

#[tokio::test]
async fn an_unfinished_upload_is_invisible_and_survives_a_restart() {
    let s = Server::new();
    let id = s.started("x").await;
    let first = s.part("x", &id, 1, "a").await.expect(200);
    s.get("x").await.expect(404);
    assert!(values(s.list(&[]).await.text(), "Key").is_empty());
    let s = s.restart();
    let second = s.part("x", &id, 2, "b").await.expect(200);
    let parts = [
        (1, first.header("etag").to_owned()),
        (2, second.header("etag").to_owned()),
    ];
    s.complete("x", &id, &parts).await.expect(200);
    assert_eq!(s.get("x").await.expect(200).body, "ab");
}

#[tokio::test]
async fn parts_can_come_in_any_order_twice_or_unused() {
    let s = Server::new();
    let id = s.started("x").await;
    let mut parts = Vec::new();
    for (n, body) in [
        (7, "c"),
        (2, "wrong"),
        (2, "a"),
        (3, "unused"),
        (10_000, "d"),
    ] {
        let reply = s.part("x", &id, n, body).await.expect(200);
        parts.push((n, reply.header("etag").to_owned()));
    }
    let chosen = [parts[2].clone(), parts[0].clone(), parts[4].clone()];
    s.complete("x", &id, &chosen).await.expect(200);
    assert_eq!(s.get("x").await.body, "acd");
    assert_eq!(s.hidden("part/"), 3);
}

#[tokio::test]
async fn wrong_uploads_are_refused() {
    let s = Server::new();
    let id = s.started("x").await;
    let part = s.part("x", &id, 1, "a").await.expect(200);
    let good = (1, part.header("etag").to_owned());
    for n in [0, 10_001] {
        s.part("x", &id, n, "a").await.expect(400);
    }
    for (parts, code) in [
        (vec![], "MalformedXML"),
        (vec![good.clone(), (2, good.1.clone())], "InvalidPart"),
        (vec![(1, "\"other\"".into())], "InvalidPart"),
        (vec![good.clone(), good.clone()], "InvalidPartOrder"),
    ] {
        let reply = s.complete("x", &id, &parts).await.expect(400);
        assert_eq!(reply.code(), code);
    }
    // An upload belongs to one key.
    for (key, id) in [("y", id.as_str()), ("x", "unknown")] {
        let code = s.part(key, id, 1, "a").await.expect(404).code();
        assert_eq!(code, "NoSuchUpload");
        s.complete(key, id, std::slice::from_ref(&good))
            .await
            .expect(404);
        s.abort(key, id).await.expect(404);
    }
    let long = "k".repeat(1000);
    s.start(&long).await.expect(400);
    s.get("x").await.expect(404);
    s.complete("x", &id, &[good]).await.expect(200);
}

/// Refused because of its announced length, before any memory is taken for it.
#[tokio::test]
async fn too_large_parts_are_refused() {
    let s = Server::new();
    let id = s.started("x").await;
    let mut client = s.client.clone();
    client.announced_length = Some((256 << 20) + 1);
    let query = [("partNumber", "1"), ("uploadId", id.as_str())];
    let request = client.request(Method::PUT, "/pbs/x", &query, &[], &Bytes::from("x"));
    assert_eq!(s.send(request).await.expect(400).code(), "EntityTooLarge");
}

#[tokio::test]
async fn a_tampered_part_is_not_stored() {
    let s = Server::new();
    let id = s.started("x").await;
    let query = [("partNumber", "1"), ("uploadId", id.as_str())];
    let body = Bytes::from("data");
    let request = s.client.request(Method::PUT, "/pbs/x", &query, &[], &body);
    let request = request.map(|_| Bytes::from("dat4"));
    s.send(request).await.expect(400);
    assert_eq!(s.hidden("part/"), 0);
}

/// The client asks again if the answer was lost.
#[tokio::test]
async fn completing_twice_is_harmless() {
    let s = Server::new();
    let id = s.started("x").await;
    let part = s.part("x", &id, 1, "a").await.expect(200);
    let parts = [(1, part.header("etag").to_owned())];
    let first = s.complete("x", &id, &parts).await.expect(200);
    let second = s.complete("x", &id, &parts).await.expect(200);
    assert_eq!(first.body, second.body);
    // The finished object can no longer be changed or given up.
    s.part("x", &id, 1, "b").await.expect(404);
    s.abort("x", &id).await.expect(404);
    assert_eq!(s.get("x").await.body, "a");
}

/// The entry of an upload is removed after the object became visible, so a crash can leave it.
#[tokio::test]
async fn a_leftover_entry_does_not_open_a_finished_object() {
    let s = Server::new();
    s.upload("x", &["a"]).await.expect(200);
    let part = s.store.reader().list("+large", "part/", "", 1).entries;
    let id = part[0].key.split('/').nth(1).unwrap();
    let key = ObjectKey::new("+large", &format!("upload/{id}/pbs/x")).unwrap();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let put = store::Op::Put {
        key,
        body: Bytes::new(),
        mode: store::PutMode::Replace,
        reply: Box::new(move |result| sender.send(result.is_ok()).unwrap()),
    };
    s.store.submit(put).unwrap();
    assert!(receiver.await.unwrap());
    let s = s.restart();
    s.part("x", id, 1, "b").await.expect(404);
    s.abort("x", id).await.expect(404);
    s.objects.clean_up(now()).await.unwrap();
    assert_eq!((s.hidden("part/"), s.hidden("upload/")), (1, 0));
    assert_eq!(s.get("x").await.expect(200).body, "a");
}

#[tokio::test]
async fn aborting_removes_everything() {
    let s = Server::new();
    let id = s.started("x").await;
    s.part("x", &id, 1, "a").await.expect(200);
    s.abort("x", &id).await.expect(204);
    assert_eq!(s.hidden(""), 0);
    s.part("x", &id, 1, "a").await.expect(404);
}

#[tokio::test]
async fn deleting_removes_the_parts() {
    let s = Server::new();
    for key in ["a", "b", "c"] {
        s.upload(key, &["1", "2"]).await.expect(200);
    }
    s.delete("a").await.expect(204);
    s.get("a").await.expect(404);
    assert_eq!(s.hidden("part/"), 4);
    let xml = "<Delete><Object><Key>b</Key></Object><Object><Key>c</Key></Object></Delete>";
    s.delete_many(xml.into()).await.expect(200);
    assert_eq!(s.hidden(""), 0);
    let s = s.restart();
    s.get("b").await.expect(404);
}

#[tokio::test]
async fn large_and_ordinary_objects_replace_each_other() {
    let s = Server::new();
    s.put("x", "plain").await.expect(200);
    s.upload("x", &["large ", "one"]).await.expect(200);
    assert_eq!(s.get("x").await.body, "large one");
    s.upload("x", &["large ", "two"]).await.expect(200);
    assert_eq!(s.get("x").await.body, "large two");
    assert_eq!((s.hidden("part/"), s.hidden("large/")), (2, 1));
    let again = s.put_new("x", "new").await.expect(412);
    assert_eq!(again.code(), "PreconditionFailed");
    s.put("x", "plain").await.expect(200);
    assert_eq!(s.get("x").await.body, "plain");
    assert_eq!(s.hidden(""), 0);
    s.upload("x", &["large"]).await.expect(200);
    s.put("y", "copied").await.expect(200);
    s.copy("pbs/y", "x").await.expect(200);
    assert_eq!(s.restart().get("x").await.body, "copied");
}

#[tokio::test]
async fn large_objects_are_not_copied() {
    let s = Server::new();
    s.upload("x", &["large"]).await.expect(200);
    s.copy("pbs/x", "y").await.expect(501);
}

#[tokio::test]
async fn listing_pages_through_both_kinds() {
    let s = Server::new();
    let mut keys = Vec::new();
    for n in 0..12 {
        let key = format!("d/{n:02}");
        if n % 3 == 0 {
            s.upload(&key, &["large"]).await.expect(200);
        } else {
            s.put(&key, "x").await.expect(200);
        }
        keys.push(key);
    }
    s.upload("c", &["before"]).await.expect(200);
    s.upload("e", &["after"]).await.expect(200);
    for size in 1..=13 {
        let size = size.to_string();
        let (mut listed, mut token) = (Vec::new(), None::<String>);
        loop {
            let mut query = vec![("prefix", "d/"), ("max-keys", size.as_str())];
            if let Some(token) = &token {
                query.push(("continuation-token", token));
            }
            let page = s.list(&query).await.expect(200);
            listed.extend(values(page.text(), "Key"));
            token = values(page.text(), "NextContinuationToken").pop();
            if token.is_none() {
                break;
            }
        }
        assert_eq!(listed, keys, "{size} per page");
    }
}

#[tokio::test]
async fn a_damaged_part_ends_the_download() {
    let s = Server::new();
    // In a segment of its own, the first record is the entry of the upload.
    s.upload("x", &["first", &"second".repeat(2000)])
        .await
        .expect(200);
    let part = s.store.reader().list("+large", "part/", "", 9).entries;
    assert_eq!(part.len(), 2);
    let content = s.fs.names("segments").len();
    assert_eq!(content, 1);
    // Batches start on blocks: header, entry, first part, second part.
    s.fs.damage(SEGMENT, 3 * 4096 + 4096);
    let body = Bytes::new();
    let request = s.client.request(Method::GET, "/pbs/x", &[], &[], &body);
    let reply = s.service.call(request.map(Body::from)).await.unwrap();
    assert_eq!(reply.status(), 200);
    assert!(BodyExt::collect(reply.into_body()).await.is_err());
}

/// The parts must stay, because the damage may only be a loose cable.
#[tokio::test]
async fn nothing_is_cleaned_up_if_a_list_is_damaged() {
    let s = Server::new();
    s.upload("x", &["a", "b"]).await.expect(200);
    // The list of parts is the fifth batch.
    s.fs.damage(SEGMENT, 4 * 4096 + 100);
    let s = s.restart();
    s.get("x").await.expect(404);
    s.objects.clean_up(now() + 2 * DAY).await.unwrap();
    assert_eq!((s.hidden("part/"), s.hidden("large/")), (2, 1));
    // The client can still get rid of it.
    s.delete("x").await.expect(204);
    let s = s.restart();
    s.objects.clean_up(now()).await.unwrap();
    assert_eq!(s.hidden(""), 0);
}

#[tokio::test]
async fn only_abandoned_uploads_are_cleaned_up() {
    let s = Server::new();
    s.upload("done", &["a", "b"]).await.expect(200);
    let id = s.started("open").await;
    s.part("open", &id, 1, "a").await.expect(200);
    s.objects.clean_up(now() + DAY - 100).await.unwrap();
    s.part("open", &id, 2, "b").await.expect(200);
    assert_eq!(s.hidden("part/"), 4);
    s.objects.clean_up(now() + DAY + 100).await.unwrap();
    s.part("open", &id, 3, "c").await.expect(404);
    assert_eq!((s.hidden("part/"), s.hidden("upload/")), (2, 0));
    assert_eq!(s.get("done").await.expect(200).body, "ab");
}

#[tokio::test]
async fn usage_counts_large_objects_once() {
    let s = Server::new();
    s.put("a", "123").await.expect(200);
    s.upload("b", &["12345", "67"]).await.expect(200);
    let id = s.started("c").await;
    s.part("c", &id, 1, "1234").await.expect(200);
    let (usage, unfinished) = s.objects.usage();
    assert_eq!(usage.len(), 1);
    assert_eq!((usage[0].objects, usage[0].bytes), (2, 10));
    assert_eq!(unfinished, 4);
    s.delete("a").await.expect(204);
    let usage = s.objects.usage().0;
    assert_eq!((usage[0].name.as_str(), usage[0].bytes), ("pbs", 7));
}

/// However large the object is and however slow the client.
#[tokio::test]
async fn a_large_download_stays_within_the_memory() {
    let s = Server::with_memory(100, 10);
    s.upload("x", &["12345678"; 20]).await.expect(200);
    s.put("y", "12345678").await.expect(200);
    let get = |path| {
        let request = s.client.request(Method::GET, path, &[], &[], &Bytes::new());
        s.service.call(request.map(Body::from))
    };
    let large = get("/pbs/x").await.unwrap();
    pause().await;
    let wait = Duration::from_millis(200);
    let other = tokio::time::timeout(wait, get("/pbs/y")).await;
    assert!(other.is_err());
    // A connection drops what it has sent. Keeping everything would use up the memory.
    let mut body = large.into_body();
    let mut len = 0;
    while let Some(frame) = body.frame().await {
        len += frame.unwrap().into_data().unwrap().len();
    }
    assert_eq!(len, 160);
    finish(get("/pbs/y").await.unwrap()).await.expect(200);
}

/// The client can go away at any moment. Nothing may be half done afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_leaves_while_completing_does_no_harm() {
    let s = Server::new();
    let id = s.started("x").await;
    let part = s.part("x", &id, 1, "a").await.expect(200);
    let parts = [(1, part.header("etag").to_owned())];
    let hold = s.fs.hold_syncs();
    let left = tokio::time::timeout(Duration::from_millis(100), s.complete("x", &id, &parts));
    assert!(left.await.is_err());
    drop(hold);
    let changed = s.part("x", &id, 1, "b").await;
    changed.expect(404);
    assert_eq!(s.get("x").await.expect(200).body, "a");
    assert_eq!(s.restart().get("x").await.expect(200).body, "a");
}

#[tokio::test]
async fn the_hidden_bucket_cannot_be_reached() {
    let s = Server::new();
    s.upload("x", &["a"]).await.expect(200);
    for path in ["/+large/", "/%2Blarge/"] {
        let query = [("list-type", "2")];
        let reply = s.request(Method::GET, path, &query, &[], "").await;
        assert!([400, 403, 404].contains(&reply.status.as_u16()));
    }
    let headers = [("x-amz-copy-source", "%2Blarge/large/pbs/x")];
    let reply = s.request(Method::PUT, "/pbs/y", &[], &headers, "").await;
    assert!([400, 403, 404].contains(&reply.status.as_u16()));
}

/// What a client may see for a key: absent, or one of the contents.
type Allowed = Vec<Option<String>>;

/// Changes the same keys in all ways. Notes what must or may be there after each step.
async fn scenario(s: &Server, seen: &mut [Allowed; 2]) {
    let steps: [(usize, Option<&[&str]>, bool); 9] = [
        (0, Some(&["plain"]), false),
        (0, Some(&["large ", "one"]), true),
        (1, Some(&["other ", "large ", "one"]), true),
        (0, Some(&["large ", "two"]), true),
        (0, Some(&["plain again"]), false),
        (0, Some(&["three"]), true),
        (0, None, false),
        (1, None, false),
        (1, Some(&["last ", "one"]), true),
    ];
    for (n, content, large) in steps {
        let key = ["a", "b"][n];
        // Until it is confirmed, the old or the new content is right.
        seen[n].push(content.map(<[_]>::concat));
        let reply = match content {
            None => s.delete(key).await,
            Some(parts) if large => s.upload(key, parts).await,
            Some(parts) => s.put(key, parts.concat()).await,
        };
        if !reply.status.is_success() {
            return;
        }
        seen[n].drain(..seen[n].len() - 1);
    }
}

async fn check(fs: SimFs, seen: &[Allowed; 2], context: &str) {
    let s = Server::on(fs, 1 << 20, 1 << 20).unwrap();
    for cleaned in [false, true] {
        let mut expected = 0;
        for (key, allowed) in ["a", "b"].into_iter().zip(seen) {
            let reply = s.get(key).await;
            let found = (reply.status == 200).then(|| reply.text().to_owned());
            assert!(allowed.contains(&found), "{context}: {key} is {found:?}");
            let listed = values(s.list(&[]).await.text(), "Key").contains(&key.to_owned());
            assert_eq!(listed, found.is_some(), "{context}");
            let name = ObjectKey::new("+large", &format!("large/pbs/{key}")).unwrap();
            if s.store.reader().head(&name).is_some() {
                expected += found.unwrap().split_inclusive(' ').count();
            }
        }
        if cleaned {
            assert_eq!(s.hidden("part/"), expected, "{context}: parts left over");
            assert_eq!(s.hidden("upload/"), 0, "{context}");
        }
        s.objects.clean_up(now() + 2 * DAY).await.unwrap();
    }
    s.store.shutdown();
}

/// The machine stops after every single change to the disk, also during the clean-up.
#[tokio::test]
async fn a_crash_loses_nothing_and_leaves_nothing_half_done() {
    let run = async |stop: Option<u64>| {
        let s = Server::new();
        let before = s.fs.changes();
        if let Some(stop) = stop {
            s.fs.stop_after(stop);
        }
        let mut seen: [Allowed; 2] = [vec![None], vec![None]];
        scenario(&s, &mut seen).await;
        s.store.shutdown();
        (s.fs.clone(), seen, s.fs.changes() - before)
    };
    let (_, seen, total) = run(None).await;
    assert_eq!(seen[1], [Some("last one".to_owned())]);
    assert!(total > 50, "{total}");
    for stop in 0..=total {
        let (fs, seen, _) = run(Some(stop)).await;
        for seed in 0..6 {
            let context = format!("stop {stop}, seed {seed}");
            let left = fs.crash(seed);
            check(left.process_crash(), &seen, &context).await;
            // It stops again while the next start and the clean-up are running.
            for during in [1, 2, 3, 5] {
                let again = left.process_crash();
                again.stop_after(during);
                if let Ok(s) = Server::on(again.clone(), 1 << 20, 1 << 20) {
                    let _ = s.objects.clean_up(now() + 2 * DAY).await;
                    s.store.shutdown();
                }
                let context = format!("{context}, again after {during}");
                check(again.crash(seed), &seen, &context).await;
            }
        }
    }
}
