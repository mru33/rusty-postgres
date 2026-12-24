//! End-to-end handshake and record tests over an in-memory duplex pipe.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use rusty_tls::{
    ALPN_POSTGRESQL, AnonymousIdentity, CertificateKey, ServerIdentity, TlsAcceptor, TlsConnector,
    TlsError,
};

#[derive(Default)]
struct State {
    to_client: VecDeque<u8>,
    to_server: VecDeque<u8>,
    client_closed: bool,
    server_closed: bool,
}

struct Shared {
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Clone, Copy)]
enum Side {
    Client,
    Server,
}

struct MemoryEnd {
    shared: Arc<Shared>,
    side: Side,
}

fn pair() -> (MemoryEnd, MemoryEnd) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State::default()),
        ready: Condvar::new(),
    });
    (
        MemoryEnd {
            shared: Arc::clone(&shared),
            side: Side::Client,
        },
        MemoryEnd {
            shared,
            side: Side::Server,
        },
    )
}

fn drain(queue: &mut VecDeque<u8>, buffer: &mut [u8]) -> usize {
    let count = buffer.len().min(queue.len());
    for (slot, byte) in buffer[..count].iter_mut().zip(queue.drain(..count)) {
        *slot = byte;
    }
    count
}

impl Read for MemoryEnd {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut state = self.shared.state.lock().expect("pipe lock");
        loop {
            let count = match self.side {
                Side::Client => drain(&mut state.to_client, buffer),
                Side::Server => drain(&mut state.to_server, buffer),
            };
            if count > 0 {
                return Ok(count);
            }
            let peer_closed = match self.side {
                Side::Client => state.server_closed,
                Side::Server => state.client_closed,
            };
            if peer_closed {
                return Ok(0);
            }
            let (next, timeout) = self
                .shared
                .ready
                .wait_timeout(state, Duration::from_secs(10))
                .expect("pipe wait");
            if timeout.timed_out() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "in-memory TLS pipe timed out",
                ));
            }
            state = next;
        }
    }
}

impl Write for MemoryEnd {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let mut state = self.shared.state.lock().expect("pipe lock");
        match self.side {
            Side::Client => state.to_server.extend(buffer),
            Side::Server => state.to_client.extend(buffer),
        }
        self.shared.ready.notify_all();
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for MemoryEnd {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().expect("pipe lock");
        match self.side {
            Side::Client => state.client_closed = true,
            Side::Server => state.server_closed = true,
        }
        self.shared.ready.notify_all();
    }
}

fn anonymous() -> ServerIdentity {
    ServerIdentity::Anonymous(AnonymousIdentity)
}

fn describe(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[test]
fn handshake_and_small_roundtrip() {
    let (client_end, server_end) = pair();
    let identity = anonymous();
    let server = thread::spawn(move || -> Result<Vec<u8>, String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        let mut buffer = [0u8; 64];
        let read = stream.read(&mut buffer).map_err(describe)?;
        stream.write_all(b"pong").map_err(describe)?;
        stream.close().map_err(describe)?;
        Ok(buffer[..read].to_vec())
    });

    let mut stream =
        TlsConnector::connect(client_end, "localhost", None).expect("client handshake");
    assert_eq!(stream.alpn_protocol(), Some(ALPN_POSTGRESQL));
    stream.write_all(b"ping").expect("write");
    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).expect("read reply");
    assert_eq!(&reply, b"pong");
    stream.close().expect("close");

    assert_eq!(
        server.join().expect("server thread").expect("server"),
        b"ping"
    );
}

#[test]
fn bidirectional_echo() {
    let (client_end, server_end) = pair();
    let identity = anonymous();
    let server = thread::spawn(move || -> Result<(), String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        for _ in 0..3 {
            let message = stream.read_application_data().map_err(describe)?;
            stream.write_application_data(&message).map_err(describe)?;
        }
        stream.close().map_err(describe)
    });

    let mut stream = TlsConnector::connect(client_end, "db.example", None).expect("handshake");
    for message in [&b"one"[..], b"two", b"three"] {
        stream.write_all(message).expect("write");
        assert_eq!(stream.read_application_data().expect("read"), message);
    }
    server.join().expect("server thread").expect("server");
}

#[test]
fn empty_application_data_is_distinct_from_close() {
    let (client_end, server_end) = pair();
    let identity = anonymous();
    let server = thread::spawn(move || -> Result<(bool, Vec<u8>), String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        let first = stream.read_application_data().map_err(describe)?;
        let still_open = !stream.is_closed();
        let second = stream.read_application_data().map_err(describe)?;
        stream.write_all(b"done").map_err(describe)?;
        stream.close().map_err(describe)?;
        Ok((still_open && first.is_empty(), second))
    });

    let mut stream = TlsConnector::connect(client_end, "localhost", None).expect("handshake");
    stream
        .write_application_data(b"")
        .expect("empty application data");
    stream.write_all(b"payload").expect("write");
    let mut ack = [0u8; 4];
    stream.read_exact(&mut ack).expect("read");
    assert_eq!(&ack, b"done");

    let (empty_was_open, second) = server.join().expect("server thread").expect("server");
    assert!(empty_was_open);
    assert_eq!(second, b"payload");
}

#[test]
fn close_notify_marks_read_side_closed() {
    let (client_end, server_end) = pair();
    let identity = anonymous();
    let server = thread::spawn(move || -> Result<bool, String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        let data = stream.read_application_data().map_err(describe)?;
        let closed = stream.is_closed();
        stream.close().map_err(describe)?;
        Ok(closed && data.is_empty())
    });

    let mut stream = TlsConnector::connect(client_end, "localhost", None).expect("handshake");
    stream.close().expect("close");
    assert!(server.join().expect("server thread").expect("server"));
}

#[test]
fn large_application_data_spans_records() {
    let (client_end, server_end) = pair();
    let identity = anonymous();
    let server = thread::spawn(move || -> Result<Vec<u8>, String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        let mut received = Vec::new();
        stream.read_to_end(&mut received).map_err(describe)?;
        stream.write_all(b"ack").map_err(describe)?;
        stream.close().map_err(describe)?;
        Ok(received)
    });

    let payload: Vec<u8> = (0..40_000).map(|index| (index % 251) as u8).collect();
    let mut stream = TlsConnector::connect(client_end, "localhost", None).expect("handshake");
    stream.write_all(&payload).expect("write payload");
    stream.close().expect("close write side");
    let mut ack = [0u8; 3];
    stream.read_exact(&mut ack).expect("read ack");
    assert_eq!(&ack, b"ack");
    assert_eq!(
        server.join().expect("server thread").expect("server"),
        payload
    );
}

#[test]
fn oversized_plaintext_record_is_rejected() {
    let (mut client_end, server_end) = pair();
    client_end
        .write_all(&[22, 0x03, 0x03, 0x41, 0x01])
        .expect("raw header");
    let result = TlsAcceptor::accept(server_end, &anonymous());
    assert!(matches!(result, Err(TlsError::RecordOverflow)));
}

#[test]
fn client_rejects_ca_material() {
    let (client_end, _server_end) = pair();
    let result = TlsConnector::connect(client_end, "localhost", Some(&[0u8; 4]));
    assert!(matches!(result, Err(TlsError::Unsupported(_))));
}

#[test]
fn server_rejects_certificate_identity() {
    let (_client_end, server_end) = pair();
    let identity = ServerIdentity::Certificate(CertificateKey::new(
        vec![vec![0x30, 0x00]],
        vec![0x30, 0x00],
    ));
    let result = TlsAcceptor::accept(server_end, &identity);
    assert!(matches!(result, Err(TlsError::Unsupported(_))));
}

#[test]
fn client_rejects_invalid_server_name() {
    let (client_end, _server_end) = pair();
    let result = TlsConnector::connect(client_end, "", None);
    assert!(matches!(result, Err(TlsError::Handshake(_))));
}

#[test]
fn alpn_is_negotiated_on_both_sides() {
    let (client_end, server_end) = pair();
    let identity = anonymous();
    let server = thread::spawn(move || -> (Option<String>, Option<String>) {
        let stream = TlsAcceptor::accept(server_end, &identity).expect("server handshake");
        (
            stream.alpn_protocol().map(str::to_string),
            stream.server_name().map(str::to_string),
        )
    });
    let stream = TlsConnector::connect(client_end, "localhost", None).expect("client handshake");
    assert_eq!(stream.alpn_protocol(), Some(ALPN_POSTGRESQL));
    assert_eq!(stream.server_name(), Some("localhost"));
    assert_eq!(
        server.join().expect("server thread"),
        (
            Some(ALPN_POSTGRESQL.to_string()),
            Some("localhost".to_string())
        )
    );
}

// ---------------------------------------------------------------------------
// RSA-signed certificate chain
//
// The leaf key is Ed25519, but the leaf certificate is signed by an RSA CA, so
// chain validation exercises RSA PKCS#1 v1.5 verification.

const RSA_CA_PEM: &str = r"-----BEGIN CERTIFICATE-----
MIIDKTCCAhGgAwIBAgIUIHsYfSKmf8sjwG6kDWhupq3Ci6QwDQYJKoZIhvcNAQEL
BQAwHDEaMBgGA1UEAwwRUnVzdHkgUlNBIFRlc3QgQ0EwHhcNMjYxMjIzMjE1MjI2
WhcNMzYxMjIwMjE1MjI2WjAcMRowGAYDVQQDDBFSdXN0eSBSU0EgVGVzdCBDQTCC
ASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBAMyUJ2TqVVF7heNx/QNfgCow
qQ1G5JJ6JPYhURHJIhJpWv182hjPSeljW8mMWCXyk5iad1nwm0YSqGmemzPmishd
ujIilrBZ2n2cu8rmdYRbpPf3C2t2kefXnyAmntQmR/LXooqelG0mqPqRpBQGZa9k
TWu8bzxkiwqWy7ozlrdYVEG73Po6Uc/IHBVgiLjCS16cHMcGCRx3L4Hrjfg2IqAQ
uGy84TT3e11dvZCLx5KEwu44WEKhXwwrboPPrzDLx4cMzXKZj9TdH4FhXtNix2De
1WDUdZTRG6QGPGqmyzk9mW/JF4Nvg9Bqo9KSys7sR4Y7UkOP+Yl0cjgcm3o2vrsC
AwEAAaNjMGEwHQYDVR0OBBYEFOnkSmimSrvDzwkynf0iQGvH2RhDMB8GA1UdIwQY
MBaAFOnkSmimSrvDzwkynf0iQGvH2RhDMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0P
AQH/BAQDAgEGMA0GCSqGSIb3DQEBCwUAA4IBAQCWVfMFm2aONB0AAjT69pnEZVSF
W9NSX7XaoFL8Vt3x3U4+zacA18QFBqNVccRJm7Sven2IE+BFgiEI2Tz5q7bl5je3
sjnNIlHWYZQeUBcz3ZuvlUbhIU6MZt0OHctsGfH+ZDeSWqJyTGYiQ6VHWNN2156F
wqoh7UgNIosnFHcKlVkET7ZkU7JEtLuLeII4XykJ4Rl37VDFNOBNF8elQ3r3tQis
11LfUIdAievKf727b2M6oAONFtIKK8VYsZRGHmS+TXoz0RkZ3VGyRtZ84Mvc1WLi
10fi6Wyt40JYl0/DcOECppUcpRjJLMVDOfwWln7n8NdorrxcZFUeM2lsEL6E
-----END CERTIFICATE-----";

const RSA_LEAF_PEM: &str = r"-----BEGIN CERTIFICATE-----
MIICUTCCATmgAwIBAgIUTcMWrzQdQCtJ67us1dDS35cghdMwDQYJKoZIhvcNAQEL
BQAwHDEaMBgGA1UEAwwRUnVzdHkgUlNBIFRlc3QgQ0EwHhcNMjYxMjIzMjE1MjI2
WhcNMzYxMjIwMjE1MjI2WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwKjAFBgMrZXAD
IQBDDtGgpgwCbcC+qpXA4PE8L5vej86LmPf1k3kDVh7CSKOBjDCBiTAUBgNVHREE
DTALgglsb2NhbGhvc3QwDAYDVR0TAQH/BAIwADAOBgNVHQ8BAf8EBAMCB4AwEwYD
VR0lBAwwCgYIKwYBBQUHAwEwHQYDVR0OBBYEFCnCkuxju4rLDPXwf/8R/h5TpRKO
MB8GA1UdIwQYMBaAFOnkSmimSrvDzwkynf0iQGvH2RhDMA0GCSqGSIb3DQEBCwUA
A4IBAQDKZ50sYcVHpdFnUpRjY0slEGfzdu5NZLCWWvoRms8+4rUvDz6MQ/MQIzdN
ec6HWxL4MqIXOiGT73mPXrnBDxiLcN6i3EtBR//N/9v6T48WlKB0ddC1xuHgsdTb
d9kJYEQxAQiEkkns/9ggzmPpkrUhaoWOZ9xH/gDpSbf/bl1kpwUMyDc4lW7vzMG8
Ft3NFWYEVEKVG/af+GjNsjHiu4UH/tY1NHvMgmyLnHEWOrVQisYv6STkCobLzwcI
U+oeU8JO/oLh4Qnh7jDX4ntQsizECN6kH31mF1Eks/3wlVR9BdsRfD78tV77m9Me
pY8/OPXrrb5OoVTJ5R10WOzcf2/e
-----END CERTIFICATE-----";

const RSA_LEAF_KEY_PEM: &str = r"-----BEGIN PRIVATE KEY-----
MC4CAQAwBQYDK2VwBCIEIHn6ibf+R0xPTaMbN7xfXSKGzANd7EiFJZScGU3EGxik
-----END PRIVATE KEY-----";

fn rsa_chain_identity() -> ServerIdentity {
    let leaf = rusty_crypto::pem_decode(RSA_LEAF_PEM).expect("leaf certificate");
    let ca = rusty_crypto::pem_decode(RSA_CA_PEM).expect("CA certificate");
    let key = rusty_crypto::pem_decode(RSA_LEAF_KEY_PEM).expect("leaf key");
    ServerIdentity::Certificate(CertificateKey::new(vec![leaf, ca], key))
}

#[test]
fn rsa_signed_certificate_chain_handshake() {
    let (client_end, server_end) = pair();
    let identity = rsa_chain_identity();
    let server = thread::spawn(move || -> Result<(), String> {
        let mut stream = TlsAcceptor::accept(server_end, &identity).map_err(describe)?;
        stream.write_all(b"rsa-chain-ok").map_err(describe)?;
        stream.close().map_err(describe)
    });

    let mut stream = TlsConnector::connect(client_end, "localhost", Some(RSA_CA_PEM.as_bytes()))
        .expect("client handshake with an RSA-signed chain");
    let mut reply = [0u8; 12];
    stream.read_exact(&mut reply).expect("read reply");
    assert_eq!(&reply, b"rsa-chain-ok");
    stream.close().expect("close");
    server.join().expect("server thread").expect("server");
}

#[test]
fn rsa_signed_chain_rejects_wrong_hostname() {
    let (client_end, server_end) = pair();
    let identity = rsa_chain_identity();
    let server = thread::spawn(move || {
        let _ = TlsAcceptor::accept(server_end, &identity);
    });
    let result = TlsConnector::connect(client_end, "wrong.example", Some(RSA_CA_PEM.as_bytes()));
    assert!(result.is_err());
    server.join().expect("server thread");
}
