//! End-to-end handshake tests with certificate identities.

use std::io::{Read, Write};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::*;
use crate::crypto_provider::{AES_128_GCM_PROVIDER, AES_256_GCM_PROVIDER, default_provider};
use crate::handshake::{TLS_AES_128_GCM_SHA256, TLS_AES_256_GCM_SHA384};
use crate::identity::{AnonymousIdentity, CertificateKey};
use crate::session::{MemorySessionCache, SessionCache};
use crate::test_support::{NOW_2025, TestKey, build_ca, build_leaf, memory_pair, pem};

fn clock() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(NOW_2025)
}

fn describe(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn anonymous() -> ServerIdentity {
    ServerIdentity::Anonymous(AnonymousIdentity)
}

fn server_config<'a>(
    identity: &'a ServerIdentity,
    client_ca: Option<&'a [u8]>,
    session_cache: Option<Arc<dyn SessionCache>>,
) -> ServerConfig<'a> {
    ServerConfig {
        identity,
        client_ca,
        require_client_certificate: client_ca.is_some(),
        session_cache,
        crl: None,
        provider: default_provider(),
    }
}

fn client_config<'a>(
    ca: Option<&'a [u8]>,
    client_identity: Option<&'a CertificateKey>,
    session_cache: Option<Arc<dyn SessionCache>>,
    psk_mode: PskMode,
) -> ClientConfig<'a> {
    ClientConfig {
        ca,
        client_identity,
        session_cache,
        crl: None,
        verify_hostname: true,
        allow_unverified_certificate: false,
        psk_mode,
        send_initial_key_share: true,
        provider: default_provider(),
    }
}

fn server_config_with_provider<'a>(
    identity: &'a ServerIdentity,
    client_ca: Option<&'a [u8]>,
    session_cache: Option<Arc<dyn SessionCache>>,
    provider: &'static dyn CryptoProvider,
) -> ServerConfig<'a> {
    let mut config = server_config(identity, client_ca, session_cache);
    config.provider = provider;
    config
}

fn client_config_with_provider<'a>(
    ca: Option<&'a [u8]>,
    client_identity: Option<&'a CertificateKey>,
    session_cache: Option<Arc<dyn SessionCache>>,
    psk_mode: PskMode,
    provider: &'static dyn CryptoProvider,
) -> ClientConfig<'a> {
    let mut config = client_config(ca, client_identity, session_cache, psk_mode);
    config.provider = provider;
    config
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
fn verify_ca_accepts_hostname_mismatch() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, ca_pem) = certificate_identity(server, ca, "localhost");
    let (client_end, server_end) = memory_pair();

    let server_thread = thread::spawn(move || -> Result<(), String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        stream.write_all(b"ok").map_err(describe)?;
        stream.close().map_err(describe)
    });

    let mut config = client_config(Some(ca_pem.as_bytes()), None, None, PskMode::PskDheKe);
    config.verify_hostname = false;
    let mut client =
        TlsConnector::connect_with_config_at(client_end, "other.example", &config, clock())
            .expect("chain-only handshake");
    let mut ready = [0u8; 2];
    client.read_exact(&mut ready).expect("read");
    assert_eq!(&ready, b"ok");
    server_thread
        .join()
        .expect("server thread")
        .expect("server");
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

#[test]
fn hello_retry_request_transcript_matches_rfc8448() {
    let client_hello_1 = rusty_crypto::hex_decode("010000b00303b0b1c5a5aa37c5919f2ed1d5c6fff7fcb7849716945a2b8cee9258a346677b6f000006130113031302010000810000000b0009000006736572766572ff01000100000a00080006001d00170018003300260024001d0020e8e8e3f3b93a25ed97a14a7dcacb8a272c6288e585c6484d05262fcad062ad1f002b0003020304000d0020001e040305030603020308040805080604010501060102010402050206020202002d00020101001c00024001").expect("hex");
    let hello_retry_request = rusty_crypto::hex_decode("020000ac0303cf21ad74e59a6111be1d8c021e65b891c2a211167abb8c5e079e09e2c8a8339c001301000084003300020017002c0074007271dcd04bb88bc3189119398a00000000eefafc76c146b823b096f8aacad365dd0030953f4edf625636e5f21bb2e23fcc654b1b5b40318d10d137abcbb87574e36e8a1f025f7dfa5d6e50781b5eda4aa15b0c8be778257d16aa3030e9e7841dd9e4c0342267e8ca0caf571fb2b7cff0f934b0002b00020304").expect("hex");
    let client_hello_2 = rusty_crypto::hex_decode("010001fc0303b0b1c5a5aa37c5919f2ed1d5c6fff7fcb7849716945a2b8cee9258a346677b6f000006130113031302010001cd0000000b0009000006736572766572ff01000100000a00080006001d001700180033004700450017004104a6da7392ec591e17abfd535964b99894d13befb221b3def2ebe3830eac8f0151812677c4d6d2237e85cf01d6910cfb83954e76ba7352830534159897e8065780002b0003020304000d0020001e040305030603020308040805080604010501060102010402050206020202002c0074007271dcd04bb88bc3189119398a00000000eefafc76c146b823b096f8aacad365dd0030953f4edf625636e5f21bb2e23fcc654b1b5b40318d10d137abcbb87574e36e8a1f025f7dfa5d6e50781b5eda4aa15b0c8be778257d16aa3030e9e7841dd9e4c0342267e8ca0caf571fb2b7cff0f934b0002d00020101001c00024001001500af00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000").expect("hex");
    let server_hello_2 = rusty_crypto::hex_decode("020000770303bb341d847fd789c47c387172dc0c9bf147fccacb5043d86ca4c598d3ff571b9800130100004f003300450017004104583e054b7a66672ae020ad9d2686fcc85b5ad41a134a0f03ee72b893052bd85b4c8de6776f5b04ac07d83540eab3e3d9c547bc6528c4317d294686093a6cad7d002b00020304").expect("hex");
    let expected = rusty_crypto::hex_decode(
        "8aa8e828ec2f8a884fec95a3139de01c15a3daa7ff5bfc3f4bfcc21b438d7bf8",
    )
    .expect("hex");

    let mut transcript = Transcript::new(&crate::hash::SHA256_PROVIDER);
    transcript.update(&client_hello_1);
    transcript.rollover(&hello_retry_request);
    transcript.update(&client_hello_2);
    transcript.update(&server_hello_2);
    assert_eq!(transcript.hash().to_vec(), expected);
}

fn mutual_tls(server_key: TestKey, client_key: TestKey) -> (bool, bool) {
    mutual_tls_with_provider(server_key, client_key, default_provider())
}

fn mutual_tls_with_provider(
    server_key: TestKey,
    client_key: TestKey,
    provider: &'static dyn CryptoProvider,
) -> (bool, bool) {
    let ca = TestKey::ed25519(1);
    let (server_identity, ca_pem) = certificate_identity(server_key, ca, "localhost");
    let client_identity = CertificateKey::new(
        vec![build_leaf(client_key, ca, "Test CA", "client.example")],
        client_key.pkcs8_der(),
    );
    let (client_end, server_end) = memory_pair();
    let ca_for_server = ca_pem.clone();
    let server_thread = thread::spawn(move || -> Result<bool, String> {
        let config = server_config_with_provider(
            &server_identity,
            Some(ca_for_server.as_bytes()),
            None,
            provider,
        );
        let mut stream = TlsAcceptor::accept_with_config(server_end, &config).map_err(describe)?;
        let authenticated = stream.peer_authenticated();
        let mut buffer = [0u8; 5];
        stream.read_exact(&mut buffer).map_err(describe)?;
        stream.write_all(b"ok").map_err(describe)?;
        stream.close().map_err(describe)?;
        Ok(authenticated && &buffer == b"hello")
    });

    let config = client_config_with_provider(
        Some(ca_pem.as_bytes()),
        Some(&client_identity),
        None,
        PskMode::PskDheKe,
        provider,
    );
    let mut stream =
        TlsConnector::connect_with_config_at(client_end, "localhost", &config, clock())
            .expect("client handshake");
    let client_peer = stream.peer_authenticated();
    stream.write_all(b"hello").expect("write");
    let mut ack = [0u8; 2];
    stream.read_exact(&mut ack).expect("read");
    assert_eq!(&ack, b"ok");
    (
        client_peer,
        server_thread
            .join()
            .expect("server thread")
            .expect("server"),
    )
}

#[test]
fn mutual_tls_ed25519_both_directions() {
    assert_eq!(
        mutual_tls(TestKey::ed25519(2), TestKey::ed25519(3)),
        (true, true)
    );
}

#[test]
fn mutual_tls_p256_both_directions() {
    assert_eq!(mutual_tls(TestKey::p256(2), TestKey::p256(3)), (true, true));
}

#[test]
fn mutual_tls_with_sha384() {
    assert_eq!(
        mutual_tls_with_provider(
            TestKey::ed25519(2),
            TestKey::ed25519(3),
            &AES_256_GCM_PROVIDER
        ),
        (true, true)
    );
}

#[test]
fn mutual_tls_rejects_client_certificate_from_wrong_ca() {
    let server_ca = TestKey::ed25519(1);
    let other_ca = TestKey::ed25519(9);
    let server_key = TestKey::ed25519(2);
    let client_key = TestKey::ed25519(3);
    let (server_identity, ca_pem) = certificate_identity(server_key, server_ca, "localhost");
    let client_identity = CertificateKey::new(
        vec![build_leaf(
            client_key,
            other_ca,
            "Other CA",
            "client.example",
        )],
        client_key.pkcs8_der(),
    );
    let (client_end, server_end) = memory_pair();
    let ca_for_server = ca_pem.clone();
    let server_thread = thread::spawn(move || -> Result<(), String> {
        let config = server_config(&server_identity, Some(ca_for_server.as_bytes()), None);
        TlsAcceptor::accept_with_config(server_end, &config)
            .map(|_| ())
            .map_err(describe)
    });

    let config = client_config(
        Some(ca_pem.as_bytes()),
        Some(&client_identity),
        None,
        PskMode::PskDheKe,
    );
    let _ = TlsConnector::connect_with_config_at(client_end, "localhost", &config, clock());
    let error = server_thread
        .join()
        .expect("server thread")
        .expect_err("server must reject the client");
    // The client declines to send a certificate when its issuer is not in the
    // server's CA list; the server then reports certificate_required (116)
    // rather than unknown_ca (48). Either way the handshake must fail.
    assert!(
        error.contains("48") || error.contains("116"),
        "unexpected error: {error}"
    );
}

#[test]
fn hello_retry_request_completes_handshake() {
    let (client_end, server_end) = memory_pair();
    let server_thread = thread::spawn(move || -> Result<(), String> {
        let identity = anonymous();
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        stream.write_all(b"ok").map_err(describe)?;
        stream.close().map_err(describe)
    });

    let config = ClientConfig {
        send_initial_key_share: false,
        ..ClientConfig::default()
    };
    let mut stream =
        TlsConnector::connect_with_config_at(client_end, "localhost", &config, clock())
            .expect("handshake with retry");
    let mut ok = [0u8; 2];
    stream.read_exact(&mut ok).expect("read");
    assert_eq!(&ok, b"ok");
    server_thread
        .join()
        .expect("server thread")
        .expect("server");
}

fn key_update_roundtrip_with(provider: &'static dyn CryptoProvider) {
    let (client_end, server_end) = memory_pair();
    let server_thread = thread::spawn(move || -> Result<Vec<u8>, String> {
        let identity = anonymous();
        let config = server_config_with_provider(&identity, None, None, provider);
        let mut stream = TlsAcceptor::accept_with_config(server_end, &config).map_err(describe)?;
        let message = stream.read_application_data().map_err(describe)?;
        stream.write_all(b"pong").map_err(describe)?;
        stream.close().map_err(describe)?;
        Ok(message)
    });

    let config = client_config_with_provider(None, None, None, PskMode::PskDheKe, provider);
    let mut stream =
        TlsConnector::connect_with_config_at(client_end, "localhost", &config, clock())
            .expect("handshake");
    stream.key_update(true).expect("key update");
    assert_eq!(
        stream.write_keys.as_ref().expect("write keys").sequence(),
        0
    );
    stream.write_all(b"ping").expect("write");
    let reply = stream.read_application_data().expect("read");
    assert_eq!(reply, b"pong");
    assert_eq!(
        server_thread
            .join()
            .expect("server thread")
            .expect("server"),
        b"ping"
    );
}

#[test]
fn key_update_roundtrip_and_sequence_reset() {
    key_update_roundtrip_with(default_provider());
}

#[test]
fn key_update_with_sha384() {
    key_update_roundtrip_with(&AES_256_GCM_PROVIDER);
}

#[test]
fn key_update_before_handshake_is_rejected() {
    let (client_end, _server_end) = memory_pair();
    let mut stream = TlsStream::new(client_end);
    assert!(matches!(
        stream.key_update(false),
        Err(TlsError::Handshake(_))
    ));
}

fn resumption_connection(
    identity: ServerIdentity,
    ca_pem: String,
    cache: Arc<MemorySessionCache>,
    mode: PskMode,
    provider: &'static dyn CryptoProvider,
) -> (bool, bool) {
    let (client_end, server_end) = memory_pair();
    let server_cache: Arc<dyn SessionCache> = cache.clone();
    let server_thread = thread::spawn(move || -> Result<bool, String> {
        let config = server_config_with_provider(&identity, None, Some(server_cache), provider);
        let mut stream = TlsAcceptor::accept_with_config(server_end, &config).map_err(describe)?;
        let resumed = stream.is_resumed();
        stream.write_all(b"ready").map_err(describe)?;
        stream.close().map_err(describe)?;
        Ok(resumed)
    });

    let client_cache: Arc<dyn SessionCache> = cache;
    let config = client_config_with_provider(
        Some(ca_pem.as_bytes()),
        None,
        Some(client_cache),
        mode,
        provider,
    );
    let mut stream =
        TlsConnector::connect_with_config_at(client_end, "localhost", &config, clock())
            .expect("client handshake");
    let resumed = stream.is_resumed();
    let mut ready = [0u8; 5];
    stream.read_exact(&mut ready).expect("read ready");
    assert_eq!(&ready, b"ready");
    (
        resumed,
        server_thread
            .join()
            .expect("server thread")
            .expect("server"),
    )
}

#[test]
fn session_resumption_psk_dhe() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, ca_pem) = certificate_identity(server, ca, "localhost");
    let cache = Arc::new(MemorySessionCache::new());

    assert_eq!(
        resumption_connection(
            identity.clone(),
            ca_pem.clone(),
            cache.clone(),
            PskMode::PskDheKe,
            default_provider()
        ),
        (false, false)
    );
    assert_eq!(
        resumption_connection(
            identity,
            ca_pem,
            cache,
            PskMode::PskDheKe,
            default_provider()
        ),
        (true, true)
    );
}

#[test]
fn session_resumption_psk_ke() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, ca_pem) = certificate_identity(server, ca, "localhost");
    let cache = Arc::new(MemorySessionCache::new());

    assert_eq!(
        resumption_connection(
            identity.clone(),
            ca_pem.clone(),
            cache.clone(),
            PskMode::PskKe,
            default_provider()
        ),
        (false, false)
    );
    assert_eq!(
        resumption_connection(identity, ca_pem, cache, PskMode::PskKe, default_provider()),
        (true, true)
    );
}

#[test]
fn psk_binder_mismatch_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, ca_pem) = certificate_identity(server, ca, "localhost");
    let cache = Arc::new(MemorySessionCache::new());

    resumption_connection(
        identity.clone(),
        ca_pem.clone(),
        cache.clone(),
        PskMode::PskDheKe,
        default_provider(),
    );

    let mut session = cache.get(b"localhost").expect("stored session");
    session.psk[0] ^= 0xff;
    cache.put(b"localhost", session);

    let (client_end, server_end) = memory_pair();
    let server_cache: Arc<dyn SessionCache> = cache.clone();
    let server_thread = thread::spawn(move || -> Result<(), String> {
        let config = server_config(&identity, None, Some(server_cache));
        TlsAcceptor::accept_with_config(server_end, &config)
            .map(|_| ())
            .map_err(describe)
    });

    let client_cache: Arc<dyn SessionCache> = cache;
    let config = client_config(
        Some(ca_pem.as_bytes()),
        None,
        Some(client_cache),
        PskMode::PskDheKe,
    );
    let result = TlsConnector::connect_with_config_at(client_end, "localhost", &config, clock());
    assert!(matches!(result, Err(TlsError::Alert(51))));
    assert!(server_thread.join().expect("server thread").is_err());
}

#[test]
fn aes_128_gcm_handshake_and_record_roundtrip() {
    let (client_end, server_end) = memory_pair();
    let server_thread = thread::spawn(move || -> Result<u16, String> {
        let identity = anonymous();
        let config = ServerConfig {
            identity: &identity,
            client_ca: None,
            require_client_certificate: false,
            session_cache: None,
            crl: None,
            provider: &AES_128_GCM_PROVIDER,
        };
        let mut stream = TlsAcceptor::accept_with_config(server_end, &config).map_err(describe)?;
        let suite = stream.cipher_suite();
        let message = stream.read_application_data().map_err(describe)?;
        stream.write_application_data(&message).map_err(describe)?;
        stream.close().map_err(describe)?;
        Ok(suite)
    });

    let config = ClientConfig {
        provider: &AES_128_GCM_PROVIDER,
        ..ClientConfig::default()
    };
    let mut stream =
        TlsConnector::connect_with_config_at(client_end, "localhost", &config, clock())
            .expect("AES-128 handshake");
    assert_eq!(stream.cipher_suite(), TLS_AES_128_GCM_SHA256);
    stream.write_application_data(b"aes record").expect("write");
    assert_eq!(stream.read_application_data().expect("read"), b"aes record");
    assert_eq!(
        server_thread
            .join()
            .expect("server thread")
            .expect("server"),
        TLS_AES_128_GCM_SHA256
    );
}

#[test]
fn aes_256_gcm_handshake_and_record_roundtrip() {
    let (client_end, server_end) = memory_pair();
    let server_thread = thread::spawn(move || -> Result<u16, String> {
        let identity = anonymous();
        let config = ServerConfig {
            identity: &identity,
            client_ca: None,
            require_client_certificate: false,
            session_cache: None,
            crl: None,
            provider: &AES_256_GCM_PROVIDER,
        };
        let mut stream = TlsAcceptor::accept_with_config(server_end, &config).map_err(describe)?;
        let suite = stream.cipher_suite();
        let message = stream.read_application_data().map_err(describe)?;
        stream.write_application_data(&message).map_err(describe)?;
        stream.close().map_err(describe)?;
        Ok(suite)
    });

    let config = ClientConfig {
        provider: &AES_256_GCM_PROVIDER,
        ..ClientConfig::default()
    };
    let mut stream =
        TlsConnector::connect_with_config_at(client_end, "localhost", &config, clock())
            .expect("AES-256 handshake");
    assert_eq!(stream.cipher_suite(), TLS_AES_256_GCM_SHA384);
    stream
        .write_application_data(b"sha384 record")
        .expect("write");
    assert_eq!(
        stream.read_application_data().expect("read"),
        b"sha384 record"
    );
    assert_eq!(
        server_thread
            .join()
            .expect("server thread")
            .expect("server"),
        TLS_AES_256_GCM_SHA384
    );
}

#[test]
fn key_update_from_server() {
    let (client_end, server_end) = memory_pair();
    let server_thread = thread::spawn(move || -> Result<(), String> {
        let identity = anonymous();
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        stream.key_update(false).map_err(describe)?;
        stream.write_all(b"after update").map_err(describe)?;
        stream.close().map_err(describe)
    });

    let mut stream = TlsConnector::connect(client_end, "localhost", None).expect("handshake");
    assert_eq!(
        stream.read_application_data().expect("read"),
        b"after update"
    );
    server_thread
        .join()
        .expect("server thread")
        .expect("server");
}

#[test]
fn sha384_hello_retry_request_transcript() {
    let client_hello = b"first client hello";
    let retry = b"hello retry request";
    let expected = {
        let client_hello_hash = rusty_crypto::Sha384::digest(client_hello);
        let mut message = vec![254, 0, 0, 48];
        message.extend_from_slice(&client_hello_hash);
        message.extend_from_slice(retry);
        rusty_crypto::Sha384::digest(&message)
    };

    let mut transcript = Transcript::new(&crate::hash::SHA384_PROVIDER);
    transcript.update(client_hello);
    transcript.rollover(retry);
    assert_eq!(transcript.hash(), expected.to_vec());
}

#[test]
fn hello_retry_request_with_sha384() {
    let (client_end, server_end) = memory_pair();
    let server_thread = thread::spawn(move || -> Result<(), String> {
        let identity = anonymous();
        let config = server_config_with_provider(&identity, None, None, &AES_256_GCM_PROVIDER);
        let mut stream = TlsAcceptor::accept_with_config(server_end, &config).map_err(describe)?;
        stream.write_all(b"ok").map_err(describe)?;
        stream.close().map_err(describe)
    });

    let config = ClientConfig {
        provider: &AES_256_GCM_PROVIDER,
        send_initial_key_share: false,
        ..ClientConfig::default()
    };
    let mut stream =
        TlsConnector::connect_with_config_at(client_end, "localhost", &config, clock())
            .expect("handshake with retry");
    let mut ok = [0u8; 2];
    stream.read_exact(&mut ok).expect("read");
    assert_eq!(&ok, b"ok");
    server_thread
        .join()
        .expect("server thread")
        .expect("server");
}

#[test]
fn session_resumption_with_sha384() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, ca_pem) = certificate_identity(server, ca, "localhost");
    let cache = Arc::new(MemorySessionCache::new());

    assert_eq!(
        resumption_connection(
            identity.clone(),
            ca_pem.clone(),
            cache.clone(),
            PskMode::PskDheKe,
            &AES_256_GCM_PROVIDER
        ),
        (false, false)
    );
    assert_eq!(
        resumption_connection(
            identity,
            ca_pem,
            cache,
            PskMode::PskDheKe,
            &AES_256_GCM_PROVIDER
        ),
        (true, true)
    );
}

#[test]
fn unsupported_cipher_suite_is_rejected() {
    let (mut client_end, server_end) = memory_pair();
    let hello = ClientHello {
        random: [1u8; 32],
        session_id: Vec::new(),
        cipher_suites: vec![0x9999],
        server_name: None,
        alpn_protocols: Vec::new(),
        supported_groups: vec![X25519_GROUP],
        signature_algorithms: vec![ED25519_SIGNATURE, ECDSA_P256_SHA256],
        supported_versions: vec![TLS13_VERSION],
        key_shares: vec![KeyShareEntry {
            group: X25519_GROUP,
            key_exchange: x25519_base(&[7u8; 32]).to_vec(),
        }],
        psk_key_exchange_modes: Vec::new(),
        psk_identities: Vec::new(),
        psk_binders: Vec::new(),
        cookie: None,
    };
    let message = hello.encode();
    let mut record = vec![22, 3, 3, 0, 0];
    record[3..].copy_from_slice(&(message.len() as u16).to_be_bytes());
    record.extend_from_slice(&message);
    client_end.write_all(&record).expect("raw ClientHello");

    let result = TlsAcceptor::accept(server_end, &anonymous());
    assert!(matches!(result, Err(TlsError::Alert(40))));
}

#[test]
fn client_hello_offers_sni_and_postgresql_alpn() {
    let (client_end, mut server_end) = memory_pair();
    let server_thread = thread::spawn(move || {
        let mut header = [0u8; 5];
        server_end.read_exact(&mut header).expect("record header");
        let length = u16::from_be_bytes([header[3], header[4]]) as usize;
        let mut payload = vec![0u8; length];
        server_end.read_exact(&mut payload).expect("record payload");
        let hello = ClientHello::parse(&payload[4..]).expect("client hello");
        (hello.server_name, hello.alpn_protocols)
    });
    let _ = TlsConnector::connect_at(client_end, "db.example", None, clock());
    let (server_name, protocols) = server_thread.join().expect("server thread");
    assert_eq!(server_name.as_deref(), Some("db.example"));
    assert_eq!(protocols, vec![ALPN_POSTGRESQL.to_string()]);
}

#[test]
fn channel_binding_data_hashes_the_server_certificate() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, ca_pem) = certificate_identity(server, ca, "localhost");
    let leaf = match &identity {
        ServerIdentity::Certificate(material) => material.certificate_chain[0].clone(),
        ServerIdentity::Anonymous(_) => panic!("expected certificate identity"),
    };
    let expected = rusty_crypto::tls_server_end_point(&leaf).expect("binding");
    let (client_end, server_end) = memory_pair();
    let server_thread = thread::spawn(move || -> Result<(), String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        stream.write_all(b"ok").map_err(describe)?;
        stream.close().map_err(describe)
    });

    let mut client =
        TlsConnector::connect_at(client_end, "localhost", Some(ca_pem.as_bytes()), clock())
            .expect("handshake");
    assert_eq!(client.channel_binding_data(), Some(expected.as_slice()));
    let mut ack = [0u8; 2];
    client.read_exact(&mut ack).expect("read");
    assert_eq!(&ack, b"ok");
    server_thread
        .join()
        .expect("server thread")
        .expect("server");
}

#[test]
fn client_accepts_unverified_certificate_when_configured() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let (identity, _ca_pem) = certificate_identity(server, ca, "localhost");
    let leaf = match &identity {
        ServerIdentity::Certificate(material) => material.certificate_chain[0].clone(),
        ServerIdentity::Anonymous(_) => panic!("expected certificate identity"),
    };
    let expected = rusty_crypto::tls_server_end_point(&leaf).expect("binding");
    let (client_end, server_end) = memory_pair();
    let server_thread = thread::spawn(move || -> Result<(), String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        stream.write_all(b"ok").map_err(describe)?;
        stream.close().map_err(describe)
    });

    let config = ClientConfig {
        allow_unverified_certificate: true,
        ..ClientConfig::default()
    };
    let mut client =
        TlsConnector::connect_with_config_at(client_end, "localhost", &config, clock())
            .expect("encryption-only handshake");
    assert_eq!(client.channel_binding_data(), Some(expected.as_slice()));
    let mut ack = [0u8; 2];
    client.read_exact(&mut ack).expect("read");
    assert_eq!(&ack, b"ok");
    server_thread
        .join()
        .expect("server thread")
        .expect("server");
}

#[test]
fn server_rejects_post_handshake_client_hello() {
    let (client_end, server_end) = memory_pair();
    let server_thread = thread::spawn(move || -> Result<(), TlsError> {
        let identity = anonymous();
        let mut stream = TlsAcceptor::accept(server_end, &identity)?;
        stream.read_application_data().map(|_| ())
    });
    let mut client =
        TlsConnector::connect_at(client_end, "localhost", None, clock()).expect("handshake");
    client
        .write_handshake(&[crate::handshake::MESSAGE_CLIENT_HELLO, 0, 0, 0])
        .expect("write renegotiation attempt");
    let error = server_thread
        .join()
        .expect("server thread")
        .expect_err("renegotiation must be rejected");
    assert!(matches!(error, TlsError::Alert(10)), "got {error:?}");
}

#[test]
fn client_rejects_post_handshake_hello_request() {
    let (client_end, server_end) = memory_pair();
    let server_thread = thread::spawn(move || -> Result<(), TlsError> {
        let identity = anonymous();
        let mut stream = TlsAcceptor::accept(server_end, &identity)?;
        stream.write_handshake(&[0, 0, 0, 0])
    });
    let mut client =
        TlsConnector::connect_at(client_end, "localhost", None, clock()).expect("handshake");
    let error = client
        .read_application_data()
        .expect_err("HelloRequest must be rejected in TLS 1.3");
    assert!(matches!(error, TlsError::Alert(10)), "got {error:?}");
    server_thread
        .join()
        .expect("server thread")
        .expect("server");
}

#[test]
fn truncated_handshake_record_is_rejected() {
    let (mut client_end, server_end) = memory_pair();
    client_end
        .write_all(&[22, 0x03, 0x03, 0x00, 10, 1, 2, 3])
        .expect("truncated record");
    drop(client_end);
    let result = TlsAcceptor::accept(server_end, &anonymous());
    assert!(result.is_err(), "truncated record must fail");
}

#[test]
fn oversized_handshake_message_is_rejected() {
    let (mut client_end, server_end) = memory_pair();
    let length = MAX_HANDSHAKE_MESSAGE + 1;
    let mut record = vec![22u8, 0x03, 0x03];
    record.extend_from_slice(&4u16.to_be_bytes());
    record.push(crate::handshake::MESSAGE_CLIENT_HELLO);
    record.push(((length >> 16) & 0xff) as u8);
    record.push(((length >> 8) & 0xff) as u8);
    record.push((length & 0xff) as u8);
    client_end.write_all(&record).expect("oversized hello");
    drop(client_end);
    let result = TlsAcceptor::accept(server_end, &anonymous());
    assert!(matches!(result, Err(TlsError::RecordOverflow)));
}
