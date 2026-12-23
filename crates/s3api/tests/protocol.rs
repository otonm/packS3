//! What PBS sends and what it needs back.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code"
)]

use bytes::Bytes;
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, StreamBody};
use s3api::Objects;
use s3s::service::S3Service;
use s3s::{Body, HttpResponse};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use store::{OpenError, Store, create_store};
use testkit::{OpKind, S3Client, SimFs};

const SEGMENT: &str = "segments/0000000001.seg";
const NEW: (&str, &str) = ("if-none-match", "*");

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Reply {
    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }

    fn header(&self, name: &str) -> &str {
        self.headers[name].to_str().unwrap()
    }

    #[track_caller]
    fn expect(self, status: u16) -> Self {
        assert_eq!(self.status, status, "{:?}", self.body);
        self
    }

    /// The error code in the body.
    fn code(&self) -> String {
        values(self.text(), "Code").pop().unwrap()
    }
}

fn bucket(name: &str, access_key: &str) -> s3api::Bucket {
    s3api::Bucket {
        name: name.into(),
        access_key: access_key.into(),
        secret_key: "secret".into(),
    }
}

struct Server {
    fs: SimFs,
    store: Arc<Store<SimFs>>,
    service: S3Service,
    objects: Arc<Objects<SimFs>>,
    client: S3Client,
}

impl Server {
    fn new() -> Self {
        Self::with_memory(1 << 20, 1 << 20)
    }

    fn with_memory(upload_memory: usize, download_memory: usize) -> Self {
        let fs = SimFs::new(&["", "segments", "deletes"], 1);
        create_store(&fs, [1; 16], 1).unwrap();
        Self::on(fs, upload_memory, download_memory).unwrap()
    }

    /// Fails if the disk does.
    fn on(fs: SimFs, upload_memory: usize, download_memory: usize) -> Result<Self, OpenError> {
        let store = Arc::new(Store::open(fs.clone(), store::Options::default())?);
        let client = S3Client {
            access_key: "key".into(),
            secret_key: "secret".into(),
            region: "us-west-1".into(),
            host: "unraid:9443".into(),
            announced_length: None,
        };
        let options = s3api::Options {
            region: s3s::region::Region::new("us-west-1".into()).unwrap(),
            buckets: vec![bucket("pbs", "key"), bucket("other", "other-key")],
            upload_memory,
            download_memory,
        };
        let (service, objects) = s3api::service(Arc::clone(&store), options);
        Ok(Self {
            fs,
            store,
            service,
            objects,
            client,
        })
    }

    async fn send(&self, request: Request<Bytes>) -> Reply {
        finish(self.service.call(request.map(Body::from)).await.unwrap()).await
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: impl Into<Bytes>,
    ) -> Reply {
        let body = body.into();
        let request = self.client.request(method, path, query, headers, &body);
        self.send(request).await
    }

    async fn put(&self, key: &str, body: impl Into<Bytes>) -> Reply {
        let path = format!("/pbs/{key}");
        self.request(Method::PUT, &path, &[], &[], body).await
    }

    async fn put_new(&self, key: &str, body: impl Into<Bytes>) -> Reply {
        let path = format!("/pbs/{key}");
        self.request(Method::PUT, &path, &[], &[NEW], body).await
    }

    async fn get(&self, key: &str) -> Reply {
        let path = format!("/pbs/{key}");
        self.request(Method::GET, &path, &[], &[], "").await
    }

    async fn delete(&self, key: &str) -> Reply {
        let path = format!("/pbs/{key}");
        self.request(Method::DELETE, &path, &[], &[], "").await
    }

    async fn copy(&self, from: &str, to: &str) -> Reply {
        let headers = [
            ("x-amz-copy-source", from),
            ("x-amz-metadata-directive", "REPLACE"),
        ];
        let path = format!("/pbs/{to}");
        self.request(Method::PUT, &path, &[], &headers, "").await
    }

    async fn delete_many(&self, xml: String) -> Reply {
        let query = [("delete", "")];
        self.request(Method::POST, "/pbs/", &query, &[], xml).await
    }

    async fn list(&self, query: &[(&str, &str)]) -> Reply {
        let query = [&[("list-type", "2")], query].concat();
        self.request(Method::GET, "/pbs/", &query, &[], "").await
    }

    /// Starts an upload whose body the test sends piece by piece.
    fn slow_put(&self, key: &str, body: &Bytes) -> (UnboundedSender<Bytes>, Pending) {
        let path = format!("/pbs/{key}");
        let request = self.client.request(Method::PUT, &path, &[], &[NEW], body);
        let (sender, receiver) = unbounded::<Bytes>();
        let frames = receiver.map(|data| Ok::<_, io::Error>(http_body::Frame::data(data)));
        let request = request.map(|_| Body::http_body(StreamBody::new(frames)));
        let service = self.service.clone();
        let reply = tokio::spawn(async move { finish(service.call(request).await.unwrap()).await });
        (sender, reply)
    }
}

type Pending = tokio::task::JoinHandle<Reply>;

#[path = "protocol/large.rs"]
mod large;

async fn finish(response: HttpResponse) -> Reply {
    let (head, body) = response.into_parts();
    Reply {
        status: head.status,
        headers: head.headers,
        body: BodyExt::collect(body).await.unwrap().to_bytes(),
    }
}

/// Long enough for a request that can run to finish.
async fn pause() {
    tokio::time::sleep(Duration::from_millis(200)).await;
}

fn chunk(n: u32) -> String {
    let digest = format!("{n:08x}").repeat(8);
    format!("ds/.chunks/{}/{digest}", &digest[..4])
}

/// The content of all elements with this name.
fn values(xml: &str, name: &str) -> Vec<String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let parts = xml.split(&open).skip(1);
    parts
        .map(|part| part.split(&close).next().unwrap().to_owned())
        .collect()
}

// Section 2.1, one test per operation.

#[tokio::test]
async fn head_bucket() {
    let s = Server::new();
    let head = |path| s.request(Method::HEAD, path, &[], &[], "");
    head("/pbs/").await.expect(200);
    head("/unknown/").await.expect(404);
}

#[tokio::test]
async fn list_buckets() {
    let s = Server::new();
    let reply = s.request(Method::GET, "/", &[], &[], "").await.expect(200);
    let buckets = values(reply.text(), "Buckets");
    // Only the one that the key opens.
    assert_eq!(values(&buckets[0], "Name"), ["pbs"]);
    assert_eq!(values(&buckets[0], "CreationDate").len(), 1);
}

#[tokio::test]
async fn put_object() {
    let s = Server::new();
    let reply = s.put(&chunk(1), "data").await.expect(200);
    assert!(reply.body.is_empty());
    assert!(reply.header("etag").starts_with('"'));
    let again = s.put_new(&chunk(1), "data").await.expect(412);
    assert_eq!(again.code(), "PreconditionFailed");
    s.put_new(&chunk(2), "data").await.expect(200);
}

#[tokio::test]
async fn get_and_head_object() {
    let s = Server::new();
    let etag = s.put("ds/x", "data").await.header("etag").to_owned();
    for (method, body) in [(Method::GET, "data"), (Method::HEAD, "")] {
        let request = |path| s.request(method.clone(), path, &[], &[], "");
        let reply = request("/pbs/ds/x").await.expect(200);
        assert_eq!(reply.header("content-length"), "4");
        assert_eq!(reply.header("content-type"), "binary/octet-stream");
        assert_eq!(reply.header("etag"), etag);
        assert!(reply.header("last-modified").ends_with(" GMT"));
        assert_eq!(reply.body, body);
        request("/pbs/ds/y").await.expect(404);
    }
    assert_eq!(s.get("ds/y").await.code(), "NoSuchKey");
}

#[tokio::test]
async fn last_modified_is_the_time_of_the_upload() {
    let s = Server::new();
    s.put("ds/x", "data").await.expect(200);
    let reply = s.get("ds/x").await;
    let format = "%a, %d %b %Y %H:%M:%S GMT";
    let time = jiff::civil::DateTime::strptime(format, reply.header("last-modified"));
    let time = time.unwrap().to_zoned(jiff::tz::TimeZone::UTC).unwrap();
    let age = jiff::Timestamp::now().duration_since(time.timestamp());
    assert!((0..60).contains(&age.as_secs()), "{age:?}");
}

#[tokio::test]
async fn copy_object() {
    let s = Server::new();
    s.put("ds/a b+ž", "data").await.expect(200);
    // No leading slash, percent-encoded.
    let reply = s.copy("pbs/ds/a%20b%2B%C5%BE", "ds/copy").await.expect(200);
    assert_eq!(values(reply.text(), "ETag").len(), 1);
    assert_eq!(values(reply.text(), "LastModified").len(), 1);
    assert_eq!(s.get("ds/copy").await.body, "data");
    s.copy("pbs/ds/missing", "ds/copy").await.expect(404);
    s.copy("unknown/ds/copy", "ds/copy").await.expect(404);
}

#[tokio::test]
async fn delete_object() {
    let s = Server::new();
    s.put("ds/x", "data").await.expect(200);
    s.delete("ds/x").await.expect(204);
    s.get("ds/x").await.expect(404);
    s.delete("ds/x").await.expect(204);
}

#[tokio::test]
async fn delete_objects() {
    let s = Server::new();
    for n in 0..100 {
        s.put(&chunk(n), "data").await.expect(200);
    }
    let xml = |keys: std::ops::Range<u32>| {
        let object = |n| format!("<Object><Key>{}</Key></Object>", chunk(n));
        let objects: String = keys.map(object).collect();
        format!("<Delete xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{objects}</Delete>")
    };
    // One of them does not exist, which is not an error.
    let reply = s.delete_many(xml(1..101)).await.expect(200);
    assert!(reply.text().contains("<DeleteResult"));
    assert_eq!(values(reply.text(), "Key").len(), 100);
    assert!(!reply.text().contains("<Error>"));
    s.get(&chunk(0)).await.expect(200);
    s.get(&chunk(99)).await.expect(404);
    s.delete_many(xml(0..1000)).await.expect(200);
    s.delete_many(xml(0..1001)).await.expect(400);
}

#[tokio::test]
async fn list_objects() {
    let s = Server::new();
    for key in ["ds/b", "ds/a", "ds2/c"] {
        s.put(key, "data").await.expect(200);
    }
    let reply = s.list(&[("prefix", "ds/")]).await.expect(200);
    let xml = reply.text();
    assert_eq!(values(xml, "Key"), ["ds/a", "ds/b"]);
    assert_eq!(values(xml, "Size"), ["4", "4"]);
    assert_eq!(values(xml, "ETag").len(), 2);
    assert_eq!(values(xml, "LastModified").len(), 2);
    assert_eq!(values(xml, "IsTruncated"), ["false"]);
    assert!(xml.contains("</Contents><Contents>"), "adjacent: {xml}");
    let query = [("list-type", "2")];
    let unknown = s.request(Method::GET, "/unknown/", &query, &[], "").await;
    assert_eq!(unknown.expect(404).code(), "NoSuchBucket");
}

// What PBS needs from the answers.

#[tokio::test]
async fn paging_continues_after_deleted_keys() {
    let s = Server::new();
    for n in 0..2345 {
        s.put(&chunk(n), "x").await.expect(200);
    }
    let mut pages = Vec::new();
    let mut token: Option<String> = None;
    loop {
        // More than 1000 are never returned.
        let mut query = vec![("prefix", "ds/"), ("max-keys", "5000")];
        if let Some(token) = &token {
            query.push(("continuation-token", token));
        }
        let page = s.list(&query).await.expect(200);
        let keys = values(page.text(), "Key");
        for key in &keys {
            s.delete(key).await.expect(204);
        }
        pages.push(keys);
        token = values(page.text(), "NextContinuationToken").pop();
        if token.is_none() {
            break;
        }
    }
    let sizes: Vec<_> = pages.iter().map(Vec::len).collect();
    assert_eq!(sizes, [1000, 1000, 345]);
    assert_eq!(pages.concat(), (0..2345).map(chunk).collect::<Vec<_>>());
    s.list(&[("continuation-token", "%%")]).await.expect(400);
}

#[tokio::test]
async fn small_pages() {
    let s = Server::new();
    for key in ["a", "b", "c"] {
        s.put(key, "x").await.expect(200);
    }
    let query = [("max-keys", "2"), ("prefix", "")];
    let page = s.list(&query).await.expect(200);
    assert_eq!(values(page.text(), "Key"), ["a", "b"]);
    assert_eq!(values(page.text(), "IsTruncated"), ["true"]);
    assert_eq!(values(page.text(), "KeyCount"), ["2"]);
    assert_eq!(values(page.text(), "MaxKeys"), ["2"]);
    assert_eq!(values(page.text(), "Name"), ["pbs"]);
    let token = &values(page.text(), "NextContinuationToken")[0];
    let query = [("continuation-token", token.as_str()), ("prefix", "c")];
    let page = s.list(&query).await.expect(200);
    assert_eq!(values(page.text(), "Key"), ["c"]);
    assert_eq!(values(page.text(), "Prefix"), ["c"]);
    assert_eq!(values(page.text(), "ContinuationToken"), [token.as_str()]);
    let none = s.list(&[("max-keys", "0")]).await.expect(200);
    assert_eq!(values(none.text(), "IsTruncated"), ["false"]);
    let after = s.list(&[("start-after", "b")]).await.expect(200);
    assert_eq!(values(after.text(), "Key"), ["c"]);
    assert_eq!(values(after.text(), "StartAfter"), ["b"]);
}

/// PBS sees the damage, moves the chunk away and uploads it again.
#[tokio::test]
async fn a_corrupt_chunk_can_be_replaced() {
    let s = Server::new();
    let (good, name) = (vec![7; 1000], chunk(1));
    s.put_new(&name, good.clone()).await.expect(200);
    s.fs.damage(SEGMENT, 4096 + 600);
    let bad = s.get(&name).await.expect(200).body;
    assert_eq!(bad.len(), good.len());
    assert_ne!(bad, good);
    let moved = format!("{name}.0.bad");
    s.copy(&format!("pbs/{name}"), &moved).await.expect(200);
    s.delete(&name).await.expect(204);
    s.put_new(&name, good.clone()).await.expect(200);
    assert_eq!(s.get(&name).await.body, good);
    assert_eq!(s.get(&moved).await.body, bad);
}

#[tokio::test]
async fn damaged_metadata_is_an_error() {
    let s = Server::new();
    s.put("ds/index", vec![7; 1000]).await.expect(200);
    s.fs.damage(SEGMENT, 4096 + 600);
    s.get("ds/index").await.expect(500);
}

#[tokio::test]
async fn tampered_body_stores_nothing() {
    let s = Server::new();
    // Changed, too short, too long, and with the hash of an empty body.
    let cases = [
        ("data", "dat4"),
        ("data", "dat"),
        ("data", "data!"),
        ("", "x"),
    ];
    for (signed, sent) in cases {
        let body = Bytes::from(signed);
        let request = s.client.request(Method::PUT, "/pbs/x", &[], &[], &body);
        let request = request.map(|_| Bytes::from(sent));
        let code = s.send(request).await.expect(400).code();
        assert!(["BadDigest", "IncompleteBody"].contains(&&*code), "{code}");
        s.get("x").await.expect(404);
    }
    // Neither does it pass for a chunk that exists.
    s.put(&chunk(1), "data").await.expect(200);
    let path = format!("/pbs/{}", chunk(1));
    let body = Bytes::from("data");
    let request = s.client.request(Method::PUT, &path, &[], &[NEW], &body);
    let request = request.map(|_| Bytes::from("dat4"));
    s.send(request).await.expect(400);
}

#[tokio::test]
async fn early_412_returns_409_if_chunk_vanished() {
    let s = Server::new();
    s.put(&chunk(1), "data").await.expect(200);
    let (sender, reply) = s.slow_put(&chunk(1), &Bytes::from("data"));
    sender.unbounded_send(Bytes::from("da")).unwrap();
    pause().await;
    s.delete(&chunk(1)).await.expect(204);
    sender.unbounded_send(Bytes::from("ta")).unwrap();
    drop(sender);
    let reply = reply.await.unwrap().expect(409);
    assert_eq!(reply.code(), "ConditionalRequestConflict");
}

#[tokio::test]
async fn an_upload_can_arrive_in_pieces() {
    let s = Server::new();
    let (sender, reply) = s.slow_put(&chunk(1), &Bytes::from("data"));
    for part in ["d", "at", "a"] {
        sender.unbounded_send(Bytes::from(part)).unwrap();
    }
    drop(sender);
    reply.await.unwrap().expect(200);
    assert_eq!(s.get(&chunk(1)).await.body, "data");
}

/// Answering early would break the connection while the client is still sending.
#[tokio::test]
async fn a_duplicate_is_read_to_the_end_before_the_reply() {
    let s = Server::new();
    s.put(&chunk(1), "data").await.expect(200);
    let (sender, reply) = s.slow_put(&chunk(1), &Bytes::from("data"));
    sender.unbounded_send(Bytes::from("da")).unwrap();
    pause().await;
    assert!(!reply.is_finished());
    sender.unbounded_send(Bytes::from("ta")).unwrap();
    drop(sender);
    reply.await.unwrap().expect(412);
}

#[tokio::test]
async fn an_interrupted_upload_stores_nothing() {
    let s = Server::new();
    let (sender, reply) = s.slow_put(&chunk(1), &Bytes::from("data"));
    sender.unbounded_send(Bytes::from("da")).unwrap();
    drop(sender);
    reply.await.unwrap().expect(400);
    s.get(&chunk(1)).await.expect(404);
}

#[tokio::test]
async fn odd_keys_round_trip() {
    let s = Server::new();
    let mut keys = vec![
        "ds/ leading and trailing ",
        "ds/.cnt/vm/100/2026-12-22T10:00:00Z/drive-scsi0.img.fidx",
        "ds//double//slash/",
        "ds/../up/./here",
        "ds/a%20b",
        "ds/a+b&c=d?e#f",
        "ds/<tag>\"'",
        "ds/ž漢字",
    ];
    keys.sort_unstable();
    for key in &keys {
        s.put(key, *key).await.expect(200);
    }
    // One per page, so that every key is used as a token.
    let mut listed = Vec::new();
    let mut token = String::new();
    loop {
        let mut query = vec![("max-keys", "1")];
        if !token.is_empty() {
            query.push(("continuation-token", &token));
        }
        let page = s.list(&query).await.expect(200);
        listed.extend(values(page.text(), "Key"));
        let Some(next) = values(page.text(), "NextContinuationToken").pop() else {
            break;
        };
        token = next;
    }
    let plain = |xml: &String| {
        xml.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    };
    assert_eq!(listed.iter().map(plain).collect::<Vec<_>>(), keys);
    for key in keys {
        assert_eq!(s.get(key).await.expect(200).body, key);
        s.delete(key).await.expect(204);
        s.get(key).await.expect(404);
    }
}

#[tokio::test]
async fn empty_objects_round_trip() {
    let s = Server::new();
    s.put("ds/.in-use", "").await.expect(200);
    s.copy("pbs/ds/.in-use", "ds/copy").await.expect(200);
    for key in ["ds/.in-use", "ds/copy"] {
        let reply = s.get(key).await.expect(200);
        assert_eq!(reply.header("content-length"), "0");
        assert!(reply.body.is_empty());
    }
    let list = s.list(&[]).await;
    assert_eq!(values(list.text(), "Size"), ["0", "0"]);
}

#[tokio::test]
async fn bad_keys_are_refused() {
    let s = Server::new();
    for key in ["k".repeat(1025), "ds/\0".into()] {
        s.put(&key, "x").await.expect(400);
        s.get(&key).await.expect(400);
        s.delete(&key).await.expect(400);
    }
    s.put(&"k".repeat(1024), "x").await.expect(200);
}

/// PBS does not escape keys here.
#[tokio::test]
async fn unescaped_xml_is_refused() {
    let s = Server::new();
    s.put("ds/a&b", "x").await.expect(200);
    let xml = "<Delete><Object><Key>ds/a&b</Key></Object></Delete>";
    s.delete_many(xml.into()).await.expect(400);
    s.get("ds/a&b").await.expect(200);
}

#[tokio::test]
async fn only_signed_requests_are_accepted() {
    let s = Server::new();
    let signed = |change: fn(&mut S3Client)| {
        let mut client = s.client.clone();
        change(&mut client);
        client.request(Method::GET, "/", &[], &[], &Bytes::new())
    };
    s.send(signed(|c| c.secret_key.push('x'))).await.expect(403);
    s.send(signed(|c| c.access_key.push('x'))).await.expect(403);
    s.send(signed(|c| c.region = "elsewhere".into()))
        .await
        .expect(400);
    let mut anonymous = signed(|_| {});
    anonymous.headers_mut().remove("authorization");
    s.send(anonymous).await.expect(403);
}

#[tokio::test]
async fn a_key_opens_only_its_bucket() {
    let mut s = Server::new();
    s.put("x", "data").await.expect(200);
    s.client.access_key = "other-key".into();
    let xml = "<Delete><Object><Key>x</Key></Object></Delete>";
    let list = [("list-type", "2")];
    let requests: [(Method, &str, &[(&str, &str)], &str); 8] = [
        (Method::HEAD, "/pbs/", &[], ""),
        (Method::GET, "/pbs/", &list, ""),
        (Method::POST, "/pbs/", &[("delete", "")], xml),
        (Method::GET, "/pbs/x", &[], ""),
        (Method::HEAD, "/pbs/x", &[], ""),
        (Method::PUT, "/pbs/x", &[], "new"),
        (Method::DELETE, "/pbs/x", &[], ""),
        (Method::DELETE, "/pbs/", &[], ""),
    ];
    for (method, path, query, body) in requests {
        let reply = s.request(method, path, query, &[], body).await;
        reply.expect(403);
    }
    let copy = async |from: &str, to: &str| {
        let headers = [("x-amz-copy-source", from)];
        s.request(Method::PUT, to, &[], &headers, "").await
    };
    s.request(Method::PUT, "/other/x", &[], &[], "own")
        .await
        .expect(200);
    copy("pbs/x", "/other/stolen").await.expect(403);
    copy("other/x", "/pbs/x").await.expect(403);
    copy("other/x", "/other/copy").await.expect(200);
    s.client.access_key = "key".into();
    assert_eq!(s.get("x").await.expect(200).body, "data");
}

#[tokio::test]
async fn unknown_buckets_and_operations_are_refused() {
    let s = Server::new();
    for method in [Method::PUT, Method::GET, Method::DELETE] {
        let reply = s.request(method, "/unknown/x", &[], &[], "").await;
        assert_eq!(reply.expect(404).code(), "NoSuchBucket");
    }
    let bucket = s.request(Method::DELETE, "/pbs/", &[], &[], "").await;
    bucket.expect(501);
    s.list(&[("delimiter", "/")]).await.expect(501);
    s.put("a", "x").await.expect(200);
    let date = "Tue, 22 Dec 2026 10:00:00 GMT";
    let conditions = [
        ("if-match", "\"etag\""),
        ("if-none-match", "*"),
        ("x-amz-copy-source-if-match", "\"etag\""),
        ("x-amz-copy-source-if-none-match", "\"etag\""),
        ("x-amz-copy-source-if-modified-since", date),
        ("x-amz-copy-source-if-unmodified-since", date),
    ];
    for condition in conditions {
        let headers = [("x-amz-copy-source", "pbs/a"), condition];
        let reply = s.request(Method::PUT, "/pbs/x", &[], &headers, "").await;
        reply.expect(501);
    }
    // Ignoring a condition could destroy data.
    for condition in [("if-match", "\"etag\""), ("if-none-match", "\"etag\"")] {
        let headers = [condition];
        let reply = s.request(Method::PUT, "/pbs/x", &[], &headers, "x");
        reply.await.expect(501);
    }
}

#[tokio::test]
async fn a_store_low_on_space_only_refuses_uploads() {
    let s = Server::new();
    s.put(&chunk(1), "data").await.expect(200);
    s.fs.set_free_bytes((3 << 30) - 1);
    let refused = s.put(&chunk(2), "data").await.expect(503);
    assert_eq!(refused.code(), "ServiceUnavailable");
    s.copy(&format!("pbs/{}", chunk(1)), "x").await.expect(503);
    s.put_new(&chunk(1), "data").await.expect(412);
    assert_eq!(s.get(&chunk(1)).await.expect(200).body, "data");
    s.delete(&chunk(1)).await.expect(204);
    s.fs.set_free_bytes(3 << 30);
    s.put(&chunk(2), "data").await.expect(200);
}

#[tokio::test]
async fn a_read_only_store_still_serves_objects() {
    let s = Server::new();
    s.put(&chunk(1), "data").await.expect(200);
    s.fs.fail_always(OpKind::Write, 5);
    for n in 2..10 {
        s.put(&chunk(n), "data").await;
    }
    // Also for a chunk that exists.
    s.put_new(&chunk(1), "data").await.expect(503);
    s.put(&chunk(2), "data").await.expect(503);
    s.delete(&chunk(1)).await.expect(503);
    s.copy(&format!("pbs/{}", chunk(1)), "x").await.expect(503);
    assert_eq!(s.get(&chunk(1)).await.expect(200).body, "data");
    s.list(&[]).await.expect(200);
}

// Limits.

#[tokio::test(flavor = "multi_thread")]
async fn more_uploads_than_the_queue_holds_wait() {
    let s = Arc::new(Server::new());
    let hold = s.fs.hold_syncs();
    let upload = |n| {
        let s = Arc::clone(&s);
        tokio::spawn(async move { s.put_new(&chunk(n), "data").await.status })
    };
    let uploads: Vec<_> = (0..600).map(upload).collect();
    pause().await;
    drop(hold);
    for upload in uploads {
        assert_eq!(upload.await.unwrap(), 200);
    }
}

/// What a client that gave up has queued still takes a place.
#[tokio::test(flavor = "multi_thread")]
async fn cancelled_uploads_do_not_overfill_the_queue() {
    let s = Arc::new(Server::new());
    let hold = s.fs.hold_syncs();
    let upload = |n| {
        let s = Arc::clone(&s);
        tokio::spawn(async move { s.put_new(&chunk(n), "data").await.status })
    };
    let cancelled: Vec<_> = (0..256).map(upload).collect();
    pause().await;
    for upload in cancelled {
        upload.abort();
    }
    let uploads: Vec<_> = (1000..1300).map(upload).collect();
    pause().await;
    drop(hold);
    for upload in uploads {
        assert_eq!(upload.await.unwrap(), 200);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_wait_for_memory() {
    let s = Server::with_memory(10, 10);
    let body = Bytes::from("12345678");
    let (first, first_reply) = s.slow_put(&chunk(1), &body);
    pause().await;
    let (second, second_reply) = s.slow_put(&chunk(2), &body);
    second.unbounded_send(body.clone()).unwrap();
    drop(second);
    pause().await;
    assert!(!second_reply.is_finished());
    first.unbounded_send(body).unwrap();
    drop(first);
    first_reply.await.unwrap().expect(200);
    second_reply.await.unwrap().expect(200);
    // Larger than everything there is: runs alone.
    s.put(&chunk(3), vec![1; 100]).await.expect(200);
    assert_eq!(s.get(&chunk(3)).await.expect(200).body.len(), 100);
}

/// The memory is in use until the client has taken everything.
#[tokio::test]
async fn downloads_wait_for_memory() {
    let s = Server::with_memory(100, 10);
    s.put("ds/x", "12345678").await.expect(200);
    let get = || {
        let body = Bytes::new();
        let request = s.client.request(Method::GET, "/pbs/ds/x", &[], &[], &body);
        s.service.call(request.map(Body::from))
    };
    let first = get().await.unwrap();
    let wait = Duration::from_millis(200);
    let second = tokio::time::timeout(wait, get()).await;
    assert!(second.is_err());
    // Copies need the same memory.
    let copy = tokio::time::timeout(wait, s.copy("pbs/ds/x", "ds/y")).await;
    assert!(copy.is_err());
    assert_eq!(finish(first).await.body, "12345678");
    assert_eq!(finish(get().await.unwrap()).await.body, "12345678");
    s.copy("pbs/ds/x", "ds/y").await.expect(200);
}

/// Refused because of its announced length, before any of it is read.
#[tokio::test]
async fn too_large_uploads_are_refused() {
    let s = Server::new();
    let mut client = s.client.clone();
    client.announced_length = Some((256 << 20) + 1);
    let request = client.request(Method::PUT, "/pbs/x", &[], &[], &Bytes::from("x"));
    assert_eq!(s.send(request).await.expect(400).code(), "EntityTooLarge");
}

/// A signed chunk is held in memory before its signature is checked, and only the announced length
/// is reserved for it.
#[tokio::test]
async fn too_large_signed_chunks_are_refused() {
    let s = Server::new();
    let headers = [
        ("x-amz-content-sha256", "STREAMING-AWS4-HMAC-SHA256-PAYLOAD"),
        ("x-amz-decoded-content-length", "1"),
    ];
    let start = format!("{:x};chunk-signature={}\r\n", (1 << 20) + 1, "0".repeat(64));
    let start = Bytes::from(start);
    let request = s
        .client
        .request(Method::PUT, "/pbs/x", &[], &headers, &start);
    // The rest of the chunk never comes, so there is only a reply if nobody waits for it.
    let (sender, receiver) = unbounded::<Bytes>();
    sender.unbounded_send(start).unwrap();
    let frames = receiver.map(|data| Ok::<_, io::Error>(http_body::Frame::data(data)));
    let request = request.map(|_| Body::http_body(StreamBody::new(frames)));
    let reply = tokio::time::timeout(Duration::from_secs(5), s.service.call(request)).await;
    finish(reply.expect("read the chunk").unwrap())
        .await
        .expect(400);
}
