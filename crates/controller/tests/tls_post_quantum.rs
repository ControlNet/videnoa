//! The HTTPS client offers the post-quantum hybrid key exchange first.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::Arc;

use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{NamedGroup, ServerConfig, ServerConnection, StreamOwned};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn https_requests_negotiate_x25519mlkem768() -> TestResult {
    // Given: a local TLS 1.3 server with a self-signed test certificate that
    // supports X25519 and X25519MLKEM768, listing X25519 first. A rustls
    // server takes the first group in the client's order, so the result
    // shows what the client prefers.
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
    let certificate = certified.cert.der().clone();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certified.signing_key.serialize_der(),
    ));
    let provider = CryptoProvider {
        kx_groups: vec![kx_group::X25519, kx_group::X25519MLKEM768],
        ..default_provider()
    };
    let config = Arc::new(
        ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)?,
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let address = listener.local_addr()?;
    let server = std::thread::spawn(move || -> TestResult<Option<NamedGroup>> {
        let (tcp, _) = listener.accept()?;
        let mut tls = StreamOwned::new(ServerConnection::new(config)?, tcp);
        let mut request = Vec::new();
        let mut buffer = [0; 1024];
        while !request.ends_with(b"\r\n\r\n") {
            let read = tls.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        tls.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
        tls.conn.send_close_notify();
        tls.flush()?;
        Ok(tls
            .conn
            .negotiated_key_exchange_group()
            .map(rustls::crypto::SupportedKxGroup::name))
    });

    // When: a reqwest client with this crate's TLS features, trusting only
    // the test certificate and bypassing any configured proxy, sends a
    // request.
    let client = reqwest::Client::builder()
        .no_proxy()
        .tls_certs_only([reqwest::Certificate::from_der(&certificate)?])
        .resolve("localhost", address)
        .build()?;
    let response = client
        .get(format!("https://localhost:{}/", address.port()))
        .send()
        .await?;

    // Then: the server saw the handshake use X25519MLKEM768.
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    let group = server.join().map_err(|_| "TLS test server panicked")??;
    assert_eq!(group, Some(NamedGroup::X25519MLKEM768));
    Ok(())
}
