//! TLS between a bridge client and a gateway behind a private CA: the error says what is wrong,
//! `bridge.ca_file` fixes it. The CA and the leaf certificate are made with rcgen.

use std::sync::Arc;

use fleetly::bridge::client::Client;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

struct Pki {
    ca_pem: String,
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

fn pki() -> Pki {
    let ca_key = KeyPair::generate().unwrap();
    let mut p = CertificateParams::new(vec![]).unwrap();
    p.distinguished_name
        .push(DnType::CommonName, "fleetly test CA");
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let ca = p.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(p, ca_key);
    let leaf_key = KeyPair::generate().unwrap();
    let mut lp = CertificateParams::new(vec![]).unwrap();
    lp.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().unwrap())];
    let leaf = lp.signed_by(&leaf_key, &issuer).unwrap();
    Pki {
        ca_pem: ca.pem(),
        leaf: leaf.der().clone(),
        key: PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
    }
}

/// A TLS server that answers every request with a valid registration.
async fn serve(p: &Pki) -> String {
    let cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![p.leaf.clone()], p.key.clone_key())
    .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(cfg));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = l.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return; // a client that refuses the certificate
                };
                let mut buf = vec![0u8; 8192];
                let mut got = 0;
                while !buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf[got..]).await {
                        Ok(n) if n > 0 => got += n,
                        _ => return,
                    }
                }
                let body = br#"{"session_id":"s","generation":1,"session_token":"t"}"#;
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = tls.write_all(head.as_bytes()).await;
                let _ = tls.write_all(body).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    format!("https://127.0.0.1:{port}")
}

async fn register(c: &Client) -> Result<(), fleetly::bridge::client::GatewayError> {
    c.register("claude", "m", "a", "e", &[]).await.map(|_| ())
}

#[tokio::test]
async fn an_untrusted_certificate_is_a_tls_error_and_ca_file_fixes_it() {
    let p = pki();
    let url = serve(&p).await;
    let e = register(&Client::new(&url, "flt_x")).await.unwrap_err();
    assert_eq!(
        (e.code.as_str(), e.status, e.retryable),
        ("tls_error", 0, true)
    );
    assert!(e.message.contains("bridge.ca_file"), "{e}");
    assert!(!e.message.contains("not registered"), "{e}");

    let d = tempfile::tempdir().unwrap();
    let ca = d.path().join("ca.pem");
    std::fs::write(&ca, &p.ca_pem).unwrap();
    let c = Client::with_ca_file(&url, "flt_x", Some(&ca)).unwrap();
    register(&c).await.expect("trusted through bridge.ca_file");

    // The hostname is checked: the certificate is for 127.0.0.1 only.
    let host = url.replace("127.0.0.1", "localhost");
    let e = register(&Client::with_ca_file(&host, "flt_x", Some(&ca)).unwrap())
        .await
        .unwrap_err();
    assert_eq!(e.code, "tls_error", "{e}");
}

#[tokio::test]
async fn a_refused_connection_says_so_and_a_bad_ca_file_is_rejected() {
    let e = register(&Client::new("https://127.0.0.1:1", "flt_x"))
        .await
        .unwrap_err();
    assert_eq!(e.code, "unavailable");
    assert!(e.message.contains("cannot connect"), "{e}");

    let d = tempfile::tempdir().unwrap();
    let junk = d.path().join("junk.pem");
    std::fs::write(&junk, "not a certificate").unwrap();
    for f in [junk, d.path().join("missing.pem")] {
        let e = Client::with_ca_file("https://x", "t", Some(&f)).unwrap_err();
        assert_eq!(e.code, "invalid_config", "{e}");
    }
}
