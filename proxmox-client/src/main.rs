//! Does what Proxmox Backup Server does with a datastore, using its own client library.

use anyhow::{ensure, Context, Error};
use bytes::Bytes;
use http_body_util::BodyExt;
use proxmox_http::Body;
use proxmox_s3_client::{S3Client, S3ClientOptions, S3ObjectKey, S3PathPrefix};
use std::collections::BTreeSet;

fn env(name: &str) -> Result<String, Error> {
    std::env::var(name).with_context(|| name.to_owned())
}

fn options(bucket: Option<&str>) -> Result<S3ClientOptions, Error> {
    Ok(S3ClientOptions {
        endpoint: "127.0.0.1".into(),
        port: Some(9443),
        bucket: bucket.map(Into::into),
        common_prefix: "store".into(),
        path_style: true,
        secret_key: env("SECRET_KEY")?,
        access_key: env("ACCESS_KEY")?,
        region: "us-west-1".into(),
        fingerprint: Some(env("FINGERPRINT")?),
        put_rate_limit: None,
        provider_quirks: Vec::new(),
        rate_limiter_config: None,
        proxy_config: None,
        request_counter_config: None,
        threshold_callback: None,
    })
}

fn key(key: &str) -> Result<S3ObjectKey, Error> {
    S3ObjectKey::try_from(key)
}

fn chunk(n: u32) -> String {
    let digest = format!("{n:08x}").repeat(8);
    format!(".chunks/{}/{digest}", &digest[..4])
}

async fn get(client: &S3Client, name: &str) -> Result<Option<Bytes>, Error> {
    let Some(response) = client.get_object(key(name)?).await? else {
        return Ok(None);
    };
    let len = response.content_length;
    let body = response.content.collect().await?.to_bytes();
    ensure!(body.len() as u64 == len, "wrong length");
    Ok(Some(body))
}

/// All keys below a prefix, without the name of the datastore, and the number of pages.
async fn list(client: &S3Client, prefix: &str) -> Result<(BTreeSet<String>, usize), Error> {
    let prefix = S3PathPrefix::Some(prefix.into());
    let (mut keys, mut pages) = (BTreeSet::new(), 0);
    let mut token: Option<String> = None;
    loop {
        let page = client.list_objects_v2(&prefix, token.as_deref()).await?;
        pages += 1;
        for item in page.contents {
            let name = item.key.strip_prefix("store/").context("wrong prefix")?;
            ensure!(keys.insert(name.to_owned()), "{name} was listed twice");
        }
        if !page.is_truncated {
            return Ok((keys, pages));
        }
        token = Some(page.next_continuation_token.context("no token")?);
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let buckets = S3Client::new(options(None)?)?.list_buckets().await?.buckets;
    ensure!(buckets.len() == 1 && buckets[0].name == "pbs", "{buckets:?}");
    let client = S3Client::new(options(Some("pbs"))?)?;
    client.head_bucket().await?;
    println!("ok: buckets");

    // A chunk of the largest usual size: 4 MiB and a header.
    let data: Vec<u8> = (0..(4 << 20) + 12_u32).map(|i| (i % 251) as u8).collect();
    let data = Bytes::from(data);
    let duplicate = client.upload_no_replace_with_retry(key(&chunk(1))?, data.clone()).await?;
    ensure!(!duplicate, "the first upload is no duplicate");
    let duplicate = client.upload_no_replace_with_retry(key(&chunk(1))?, data.clone()).await?;
    ensure!(duplicate, "the second upload is a duplicate");
    let put = client.put_object(key(&chunk(1))?, Body::from(Bytes::from("other")), None, false).await?;
    // The library does not export the type.
    ensure!(format!("{put:?}") == "PreconditionFailed", "{put:?}");
    ensure!(get(&client, &chunk(1)).await? == Some(data.clone()), "wrong content");
    let head = client.head_object(key(&chunk(1))?).await?.context("missing")?;
    ensure!(head.content_length == data.len() as u64, "{head:?}");
    println!("ok: chunks");

    // Names as PBS makes them, and some that are harder to sign and to escape.
    for name in [
        ".in-use",
        ".cnt/vm/100/2026-12-22T10:00:00Z/index.json.blob",
        ".cnt/ns/a b/host/ä+%41~/owner",
        ".cnt/empty",
    ] {
        for body in ["one", "two", ""] {
            let duplicate = client.upload_replace_with_retry(key(name)?, body.into()).await?;
            ensure!(!duplicate, "{name} is replaced");
            ensure!(get(&client, name).await?.as_deref() == Some(body.as_bytes()), "{name}");
        }
    }
    ensure!(list(&client, ".cnt/").await?.0.len() == 3, "wrong listing");
    println!("ok: other objects");

    // What verification does with a bad chunk.
    let bad = format!("{}.0.bad", chunk(1));
    client.copy_object(key(&chunk(1))?, key(&bad)?).await?;
    client.delete_object(key(&chunk(1))?).await?;
    client.delete_object(key(&chunk(1))?).await.context("deleting twice")?;
    ensure!(get(&client, &chunk(1)).await?.is_none(), "still there");
    ensure!(client.head_object(key(&chunk(1))?).await?.is_none(), "still there");
    ensure!(get(&client, &bad).await? == Some(data.clone()), "wrong copy");
    let duplicate = client.upload_no_replace_with_retry(key(&chunk(1))?, data).await?;
    ensure!(!duplicate, "uploading again");
    client.delete_object(key(&bad)?).await?;
    println!("ok: copying and deleting");

    // Garbage collection: more than two pages, deleted 100 at a time while listing.
    for n in 2..=2345 {
        let duplicate = client.upload_no_replace_with_retry(key(&chunk(n))?, "x".into()).await?;
        ensure!(!duplicate);
    }
    let expected: BTreeSet<_> = (1..=2345).map(chunk).collect();
    let (keys, pages) = list(&client, ".chunks/").await?;
    ensure!(keys == expected && pages == 3, "{} keys on {pages} pages", keys.len());
    let some: Vec<_> = (1..=100).map(|n| key(&format!("/store/{}", chunk(n)))).collect::<Result<_, _>>()?;
    let response = client.delete_objects(&some).await?;
    ensure!(response.error.unwrap_or_default().is_empty(), "errors");
    ensure!(response.deleted.unwrap_or_default().len() == 100, "wrong number deleted");
    ensure!(list(&client, ".chunks/").await?.0.len() == 2245, "wrong listing");
    let errors = client.delete_objects_by_prefix(&S3PathPrefix::Some(".chunks/".into())).await?;
    ensure!(errors.is_empty(), "{errors:?}");
    let (left, _) = list(&client, "").await?;
    ensure!(left.len() == 4, "{left:?}");
    println!("ok: listing and garbage collection");

    let mut wrong = options(Some("pbs"))?;
    wrong.secret_key = "wrong".into();
    ensure!(S3Client::new(wrong)?.head_bucket().await.is_err(), "wrong secret key");
    let mut wrong = options(Some("pbs"))?;
    wrong.fingerprint = Some(["00"; 32].join(":"));
    ensure!(S3Client::new(wrong)?.head_bucket().await.is_err(), "wrong fingerprint");
    println!("ok: refusals");
    Ok(())
}
