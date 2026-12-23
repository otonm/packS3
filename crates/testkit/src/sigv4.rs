//! Builds requests in the format of `proxmox-s3-client`, signed with `SigV4`.
//!
//! Independent of the server's own `SigV4` code, so that a mistake there cannot hide here.

use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use http::{Method, Request};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write;

/// Credentials and address of the server.
#[derive(Debug, Clone)]
pub struct S3Client {
    /// Access key.
    pub access_key: String,
    /// Secret key.
    pub secret_key: String,
    /// Region in the credential scope.
    pub region: String,
    /// Value of the `Host` header.
    pub host: String,
    /// `Content-Length` to send instead of the real one.
    pub announced_length: Option<usize>,
}

impl S3Client {
    /// A signed request. `path` and `query` are given unencoded, `headers` in lower case.
    ///
    /// # Panics
    /// If a header is invalid.
    #[must_use]
    #[allow(clippy::unwrap_used, reason = "test support")]
    pub fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: &Bytes,
    ) -> Request<Bytes> {
        let time = jiff::Timestamp::now()
            .strftime("%Y%m%dT%H%M%SZ")
            .to_string();
        let day = time.split('T').next().unwrap_or_default();
        let body_hash = hex(&Sha256::digest(body));

        let mut all: BTreeMap<&str, &str> = headers.iter().copied().collect();
        let length = self.announced_length.unwrap_or(body.len()).to_string();
        if method == Method::PUT || method == Method::POST {
            all.insert("content-length", &length);
            if !body.is_empty() {
                // The server ignores it, because the SHA-256 covers the same bytes.
                all.insert("content-md5", "XUFAKrxLKna5cZ2REBfFkg==");
            }
        }
        all.insert("host", &self.host);
        let body_hash = *all.entry("x-amz-content-sha256").or_insert(&body_hash);
        all.insert("x-amz-date", &time);

        let path = encode(path, true);
        let query: BTreeMap<String, String> = query
            .iter()
            .map(|(k, v)| (encode(k, false), encode(v, false)))
            .collect();
        let query: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let query = query.join("&");

        let names = all.keys().copied().collect::<Vec<_>>().join(";");
        let mut canonical = format!("{method}\n{path}\n{query}\n");
        for (name, value) in &all {
            writeln!(canonical, "{name}:{}", value.trim()).unwrap();
        }
        write!(canonical, "\n{names}\n{body_hash}").unwrap();

        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let digest = hex(&Sha256::digest(canonical));
        let to_sign = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{digest}");
        let mut key = format!("AWS4{}", self.secret_key).into_bytes();
        for part in [day, &self.region, "s3", "aws4_request"] {
            key = hmac(&key, part);
        }
        let signature = hex(&hmac(&key, &to_sign));
        // PBS puts no spaces after the commas.
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={signature}",
            self.access_key
        );

        let uri = if query.is_empty() {
            path
        } else {
            format!("{path}?{query}")
        };
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in all {
            request = request.header(name, value);
        }
        request
            .header("authorization", authorization)
            .body(body.clone())
            .unwrap()
    }
}

#[allow(clippy::unwrap_used, reason = "HMAC takes keys of any length")]
fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::new();
    for byte in bytes {
        // Writing to a string cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        let plain =
            byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) || (keep_slash && byte == b'/');
        if plain {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example from the AWS documentation for deriving a signing key.
    #[test]
    fn signing_key_matches_the_aws_example() {
        let mut key = b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_vec();
        for part in ["20120215", "us-east-1", "iam", "aws4_request"] {
            key = hmac(&key, part);
        }
        assert_eq!(
            hex(&key),
            "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d"
        );
    }

    #[test]
    fn encodes_like_aws() {
        assert_eq!(encode("a b/ž+%:~", true), "a%20b/%C5%BE%2B%25%3A~");
        assert_eq!(encode("a/b", false), "a%2Fb");
    }
}
