//! End-to-end handshake tests with certificate identities.

use std::io::{Read, Write};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::*;
use crate::identity::CertificateKey;
use crate::test_support::{NOW_2025, TestKey, build_ca, build_leaf, memory_pair, pem};

fn clock() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(NOW_2025)
}

fn describe(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn certificate_identity(server: TestKey, ca: TestKey, hostname: &str) -> (ServerIdentity, String) {
    let ca_der = build_ca(ca, "Test CA");
    let leaf = build_leaf(server, ca, "Test CA", hostname);
    let identity = ServerIdentity::Certificate(CertificateKey::new(vec![leaf], server.pkcs8_der()));
    (identity, pem("CERTIFICATE", &ca_der))
}

#[test]
fn certificate_key_from_pem_accepts_chain_and_key() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let leaf = build_leaf(server, ca, "Test CA", "localhost");
    let identity = CertificateKey::from_pem(
        &pem("CERTIFICATE", &leaf),
        &pem("PRIVATE KEY", &server.pkcs8_der()),
    )
    .expect("PEM identity");
    assert_eq!(identity.certificate_chain, vec![leaf]);
}

#[test]
fn certificate_handshake_ed25519() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, ca_pem) = certificate_identity(server, ca, "localhost");
    let (client_end, server_end) = memory_pair();

    let server_thread = thread::spawn(move || -> Result<Vec<u8>, String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        let mut buffer = [0u8; 32];
        let read = stream.read(&mut buffer).map_err(describe)?;
        stream.write_all(b"ok").map_err(describe)?;
        stream.close().map_err(describe)?;
        Ok(buffer[..read].to_vec())
    });

    let mut client =
        TlsConnector::connect_at(client_end, "localhost", Some(ca_pem.as_bytes()), clock())
            .expect("handshake");
    client.write_all(b"hello").expect("write");
    let mut ack = [0u8; 2];
    client.read_exact(&mut ack).expect("read");
    assert_eq!(&ack, b"ok");

    assert_eq!(
        server_thread
            .join()
            .expect("server thread")
            .expect("server"),
        b"hello"
    );
}

#[test]
fn certificate_handshake_p256() {
    let ca = TestKey::p256(1);
    let server = TestKey::p256(2);
    let (identity, ca_pem) = certificate_identity(server, ca, "db.example");
    let (client_end, server_end) = memory_pair();

    let server_thread = thread::spawn(move || -> Result<(), String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        stream.write_all(b"ready").map_err(describe)?;
        stream.close().map_err(describe)
    });

    let mut client =
        TlsConnector::connect_at(client_end, "db.example", Some(ca_pem.as_bytes()), clock())
            .expect("handshake");
    let mut ready = [0u8; 5];
    client.read_exact(&mut ready).expect("read");
    assert_eq!(&ready, b"ready");
    server_thread
        .join()
        .expect("server thread")
        .expect("server");
}

#[test]
fn handshake_rejects_wrong_hostname() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, ca_pem) = certificate_identity(server, ca, "localhost");
    let (client_end, server_end) = memory_pair();

    let server_thread = thread::spawn(move || -> Result<(), String> {
        TlsAcceptor::accept(server_end, &identity)
            .map(|_| ())
            .map_err(describe)
    });

    let result = TlsConnector::connect_at(
        client_end,
        "other.example",
        Some(ca_pem.as_bytes()),
        clock(),
    );
    assert!(matches!(result, Err(TlsError::Alert(42))));
    assert!(server_thread.join().expect("server thread").is_err());
}

#[test]
fn handshake_rejects_expired_certificate() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, ca_pem) = certificate_identity(server, ca, "localhost");
    let (client_end, server_end) = memory_pair();

    let server_thread = thread::spawn(move || -> Result<(), String> {
        TlsAcceptor::accept(server_end, &identity)
            .map(|_| ())
            .map_err(describe)
    });

    let now = UNIX_EPOCH + Duration::from_secs(crate::test_support::NOW_2025 + 10 * 365 * 86_400);
    let result = TlsConnector::connect_at(client_end, "localhost", Some(ca_pem.as_bytes()), now);
    assert!(matches!(result, Err(TlsError::Alert(45))));
    assert!(server_thread.join().expect("server thread").is_err());
}

#[test]
fn client_without_ca_rejects_server_certificate() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, _ca_pem) = certificate_identity(server, ca, "localhost");
    let (client_end, server_end) = memory_pair();

    let server_thread = thread::spawn(move || -> Result<(), String> {
        TlsAcceptor::accept(server_end, &identity)
            .map(|_| ())
            .map_err(describe)
    });

    let result = TlsConnector::connect_at(client_end, "localhost", None, clock());
    assert!(matches!(result, Err(TlsError::Unsupported(_))));
    assert!(server_thread.join().expect("server thread").is_err());
}
