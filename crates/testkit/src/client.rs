//! A client that connects like PBS: HTTP/1.1 over TLS, with a pinned certificate.
#![allow(
    clippy::unwrap_used,
    clippy::unreachable,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "test support"
)]

use crate::S3Client;
use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1::{SendRequest, handshake};
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use std::io;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{CryptoProvider, ring};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, ClientConfig, DigitallySignedStruct, SignatureScheme};

/// Connects over TLS, offering one protocol.
pub async fn connect_tls(
    address: &str,
    fingerprint: &str,
    alpn: &[u8],
) -> io::Result<TlsStream<TcpStream>> {
    #[allow(deprecated, reason = "the server uses the same")]
    let provider = Arc::new(ring::default_provider());
    let verifier = Pinned {
        fingerprint: fingerprint.to_owned(),
        provider: Arc::clone(&provider),
    };
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![alpn.to_vec()];
    let tcp = TcpStream::connect(address).await?;
    tcp.set_nodelay(true)?;
    let name = ServerName::try_from("unraid").unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    connector.connect(name, tcp).await
}

/// A complete reply.
#[derive(Debug)]
pub struct Reply {
    /// Status.
    pub status: StatusCode,
    /// Headers.
    pub headers: HeaderMap,
    /// Body.
    pub body: Bytes,
}

/// Reads the rest of a reply.
pub async fn finish(response: http::Response<hyper::body::Incoming>) -> hyper::Result<Reply> {
    let (head, body) = response.into_parts();
    Ok(Reply {
        status: head.status,
        headers: head.headers,
        body: body.collect().await?.to_bytes(),
    })
}

/// A connection to the server.
#[derive(Debug)]
pub struct Connection {
    /// Sends requests as they are.
    pub sender: SendRequest<Full<Bytes>>,
    /// Signs the requests.
    pub client: S3Client,
}

impl Connection {
    /// Connects over TLS, accepting only the certificate with this fingerprint.
    pub async fn open(address: &str, fingerprint: &str, client: S3Client) -> io::Result<Self> {
        let tls = connect_tls(address, fingerprint, b"http/1.1").await?;
        let (sender, connection) = handshake(TokioIo::new(tls))
            .await
            .map_err(io::Error::other)?;
        tokio::spawn(connection);
        Ok(Self { sender, client })
    }

    /// Sends a request without a query.
    pub async fn try_send(
        &mut self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: impl Into<Bytes>,
    ) -> hyper::Result<Reply> {
        self.send(method, path, &[], headers, body.into()).await
    }

    /// Sends any request.
    pub async fn send(
        &mut self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Bytes,
    ) -> hyper::Result<Reply> {
        let request = self.client.request(method, path, query, headers, &body);
        self.sender.ready().await?;
        finish(self.sender.send_request(request.map(Full::new)).await?).await
    }

    /// Uploads a new object.
    pub async fn put(&mut self, path: &str, body: impl Into<Bytes>) -> hyper::Result<Reply> {
        self.try_send(Method::PUT, path, &[("if-none-match", "*")], body)
            .await
    }

    /// Downloads an object.
    pub async fn get(&mut self, path: &str) -> Reply {
        self.try_send(Method::GET, path, &[], "").await.unwrap()
    }
}

/// Accepts one certificate, by its fingerprint, as PBS does.
#[derive(Debug)]
struct Pinned {
    fingerprint: String,
    provider: Arc<CryptoProvider>,
}

/// Fingerprint of a certificate, as PBS wants it.
#[must_use]
pub fn fingerprint(der: &[u8]) -> String {
    let bytes = Sha256::digest(der);
    let bytes: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    bytes.join(":")
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if fingerprint(cert) == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("wrong fingerprint".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        unreachable!("only TLS 1.3")
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, signature, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let algorithms = &self.provider.signature_verification_algorithms;
        algorithms.supported_schemes()
    }
}
