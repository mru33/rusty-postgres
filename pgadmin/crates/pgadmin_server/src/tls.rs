//! HTTPS configuration.
//!
//! Plain HTTP remains the default for localhost development. TLS is enabled by
//! setting `PGADMIN_TLS=1` (or both certificate variables) and is served by
//! [`crate::App::serve`] through [`rusty_tls::TlsAcceptor`].
//!
//! When TLS is enabled the session cookie gains `Secure` and responses carry
//! `Strict-Transport-Security`.

use std::path::PathBuf;

use rusty_tls::{CertificateKey, ServerIdentity};

use crate::error::{Error, Result};

/// Environment variable enabling TLS (`1`, `true`, `yes` or `on`).
pub const TLS_ENV: &str = "PGADMIN_TLS";
/// Environment variable holding the PEM certificate chain path.
pub const TLS_CERT_ENV: &str = "PGADMIN_TLS_CERT";
/// Environment variable holding the PEM private key path.
pub const TLS_KEY_ENV: &str = "PGADMIN_TLS_KEY";

/// HTTPS listener configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsSettings {
    /// PEM certificate chain file.
    pub cert_file: Option<PathBuf>,
    /// PEM PKCS#8 private key file.
    pub key_file: Option<PathBuf>,
    /// Whether HTTPS is enabled.
    pub enabled: bool,
}

impl TlsSettings {
    /// Disabled settings (plain HTTP).
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Enabled settings for the given certificate and key files.
    pub fn new(cert_file: impl Into<PathBuf>, key_file: impl Into<PathBuf>) -> Self {
        Self {
            cert_file: Some(cert_file.into()),
            key_file: Some(key_file.into()),
            enabled: true,
        }
    }

    /// Reads the configuration from the environment.
    pub fn from_env() -> Self {
        let cert_file = std::env::var(TLS_CERT_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let key_file = std::env::var(TLS_KEY_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let requested = std::env::var(TLS_ENV)
            .map(|value| {
                matches!(
                    value.to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        let enabled = requested || (cert_file.is_some() && key_file.is_some());
        Self {
            cert_file,
            key_file,
            enabled,
        }
    }

    /// Loads the certificate identity, or `None` when TLS is disabled.
    pub fn identity(&self) -> Result<Option<ServerIdentity>> {
        if !self.enabled {
            return Ok(None);
        }
        let cert_file = self.cert_file.as_ref().ok_or_else(|| {
            Error::internal("TLS is enabled but no certificate file is configured")
        })?;
        let key_file = self.key_file.as_ref().ok_or_else(|| {
            Error::internal("TLS is enabled but no private key file is configured")
        })?;
        let certificate = std::fs::read_to_string(cert_file)
            .map_err(|error| Error::internal(format!("could not read TLS certificate: {error}")))?;
        let private_key = std::fs::read_to_string(key_file)
            .map_err(|error| Error::internal(format!("could not read TLS private key: {error}")))?;
        let identity = CertificateKey::from_pem(&certificate, &private_key)
            .map_err(|error| Error::internal(format!("invalid TLS certificate or key: {error}")))?;
        Ok(Some(ServerIdentity::Certificate(identity)))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use rusty_crypto::{base64_encode, der_sequence, der_tlv, ed25519_public_key, ed25519_sign};
    use rusty_tls::{TlsAcceptor, TlsConnector};

    use crate::app::{App, AppServices};
    use crate::ui::UiAssets;

    use super::*;

    const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
    const OID_SAN: &[u8] = &[0x55, 0x1d, 0x11];
    const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("pgadmin-tls-{}", crate::random::token(8)));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn pem(label: &str, der: &[u8]) -> String {
        format!(
            "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
            base64_encode(der)
        )
    }

    fn distinguished_name(common_name: &str) -> Vec<u8> {
        let attribute = der_sequence(&[
            &der_tlv(0x06, OID_CN),
            &der_tlv(0x0c, common_name.as_bytes()),
        ]);
        der_sequence(&[&der_tlv(0x31, &attribute)])
    }

    fn signature_algorithm() -> Vec<u8> {
        der_sequence(&[&der_tlv(0x06, OID_ED25519)])
    }

    fn subject_public_key_info(seed: &[u8; 32]) -> Vec<u8> {
        let public = ed25519_public_key(seed).expect("public key");
        let mut bits = vec![0u8];
        bits.extend_from_slice(&public);
        der_sequence(&[
            &der_sequence(&[&der_tlv(0x06, OID_ED25519)]),
            &der_tlv(0x03, &bits),
        ])
    }

    fn san_extension(names: &[&str]) -> Vec<u8> {
        let entries: Vec<Vec<u8>> = names
            .iter()
            .map(|name| der_tlv(0x82, name.as_bytes()))
            .collect();
        let refs: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
        let value = der_sequence(&refs);
        let mut extension = der_tlv(0x06, OID_SAN);
        extension.extend_from_slice(&der_tlv(0x04, &value));
        der_tlv(0x30, &extension)
    }

    fn build_certificate(seed: &[u8; 32], common_name: &str) -> Vec<u8> {
        let algorithm = signature_algorithm();
        let validity = der_sequence(&[
            &der_tlv(0x17, b"200101000000Z"),
            &der_tlv(0x17, b"490101000000Z"),
        ]);
        let extensions = der_tlv(0xa3, &der_sequence(&[&san_extension(&[common_name])]));
        let tbs = der_sequence(&[
            &der_tlv(0xa0, &der_tlv(0x02, &[2])),
            &der_tlv(0x02, &[1]),
            &algorithm,
            &distinguished_name(common_name),
            &validity,
            &distinguished_name(common_name),
            &subject_public_key_info(seed),
            &extensions,
        ]);
        let signature = ed25519_sign(seed, &tbs).expect("sign");
        let mut bits = vec![0u8];
        bits.extend_from_slice(&signature);
        der_sequence(&[&tbs, &algorithm, &der_tlv(0x03, &bits)])
    }

    fn private_key_pem(seed: &[u8; 32]) -> String {
        let inner = der_tlv(0x04, seed);
        let pkcs8 = der_sequence(&[
            &der_tlv(0x02, &[0]),
            &der_sequence(&[&der_tlv(0x06, OID_ED25519)]),
            &der_tlv(0x04, &inner),
        ]);
        pem("PRIVATE KEY", &pkcs8)
    }

    fn certificate_pair() -> (String, String) {
        let seed = [7u8; 32];
        (
            pem("CERTIFICATE", &build_certificate(&seed, "localhost")),
            private_key_pem(&seed),
        )
    }

    fn read_http_response<S: Read>(stream: &mut S) -> String {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).expect("read response");
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buffer.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buffer).into_owned()
    }

    #[test]
    fn identity_requires_files_when_enabled() {
        let settings = TlsSettings {
            cert_file: None,
            key_file: None,
            enabled: true,
        };
        assert!(settings.identity().is_err());
        assert!(
            TlsSettings::disabled()
                .identity()
                .expect("disabled")
                .is_none()
        );
    }

    #[test]
    fn https_handshake_serves_secure_cookie_and_hsts() {
        let (certificate, private_key) = certificate_pair();
        let dir = TempDir::new();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        std::fs::write(&cert_path, &certificate).expect("cert");
        std::fs::write(&key_path, &private_key).expect("key");

        let settings = TlsSettings::new(&cert_path, &key_path);
        let identity = settings.identity().expect("identity").expect("enabled");

        let mut services = AppServices::new();
        services.tls = settings;
        services.ui = Arc::new(UiAssets::embedded());
        let app = Arc::new(App::with_services(services));

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("timeout");
            let tls = TlsAcceptor::accept(stream, &identity).expect("tls accept");
            app.handle_stream(tls, Some(address)).expect("http");
        });

        let stream = TcpStream::connect(address).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        let mut tls = TlsConnector::connect(stream, "localhost", Some(certificate.as_bytes()))
            .expect("tls connect");

        let body = r#"{"username":"admin","password":"secret"}"#;
        let request = format!(
            "POST /api/session HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        tls.write_all(request.as_bytes()).expect("write");
        let response = read_http_response(&mut tls);
        drop(tls);
        server.join().expect("server thread");

        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("Set-Cookie:"), "{response}");
        assert!(response.contains("Secure"), "{response}");
        assert!(response.contains("HttpOnly"), "{response}");
        assert!(response.contains("SameSite=Strict"), "{response}");
        assert!(
            response.contains("Strict-Transport-Security: max-age=31536000"),
            "{response}"
        );
    }
}
