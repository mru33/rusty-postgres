//! Self-signed TLS certificate generation for new clusters.
//!
//! `initdb` writes `server.crt` and `server.key` when both are missing. The
//! certificate is a self-signed Ed25519 leaf valid for `localhost`,
//! `127.0.0.1` and `::1`, matching the defaults of `ssl_cert_file` and
//! `ssl_key_file`. Existing files are preserved.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_crypto::generate_self_signed_certificate;

use crate::error::InitdbError;
use crate::layout::write_file_with_sync;

/// Default server certificate file name, relative to `PGDATA`.
pub const SERVER_CERT_FILE: &str = "server.crt";
/// Default server private key file name, relative to `PGDATA`.
pub const SERVER_KEY_FILE: &str = "server.key";

/// Validity of a generated certificate, in seconds.
const CERTIFICATE_LIFETIME: u64 = 10 * 365 * 86_400;

/// Creates `server.crt` and `server.key` in `pgdata` when both are missing.
///
/// Returns `true` when a new key pair was written and `false` when both files
/// already existed. Having only one of the pair is an error, because a
/// certificate and key that do not belong together cannot be used.
pub fn ensure_tls_certificate(pgdata: &Path, sync: bool) -> Result<bool, InitdbError> {
    let certificate_path = pgdata.join(SERVER_CERT_FILE);
    let key_path = pgdata.join(SERVER_KEY_FILE);
    match (certificate_path.exists(), key_path.exists()) {
        (true, true) => Ok(false),
        (false, false) => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            let dns_names = ["localhost"];
            let ip_addresses = [
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ];
            let material = generate_self_signed_certificate(
                "localhost",
                &dns_names,
                &ip_addresses,
                now.saturating_sub(86_400),
                now.saturating_add(CERTIFICATE_LIFETIME),
            )
            .map_err(|error| {
                InitdbError::InvalidOption(format!(
                    "could not generate the TLS certificate: {error}"
                ))
            })?;
            write_file_with_sync(
                &certificate_path,
                material.certificate_pem().as_bytes(),
                sync,
            )?;
            write_file_with_sync(&key_path, material.private_key_pem().as_bytes(), sync)?;
            Ok(true)
        }
        (true, false) => Err(InitdbError::InvalidOption(format!(
            "{} exists but {} is missing",
            certificate_path.display(),
            key_path.display()
        ))),
        (false, true) => Err(InitdbError::InvalidOption(format!(
            "{} exists but {} is missing",
            key_path.display(),
            certificate_path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "rusty_initdb_tls_{label}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&directory).expect("temp dir");
        directory
    }

    #[test]
    fn generates_a_matching_pair_once() {
        let directory = temp_dir("generate");
        assert!(ensure_tls_certificate(&directory, false).expect("generate"));
        let certificate =
            std::fs::read_to_string(directory.join(SERVER_CERT_FILE)).expect("certificate");
        let key = std::fs::read_to_string(directory.join(SERVER_KEY_FILE)).expect("key");
        assert!(certificate.starts_with("-----BEGIN CERTIFICATE-----"));
        assert!(key.starts_with("-----BEGIN PRIVATE KEY-----"));
        let parsed = rusty_crypto::parse_certificate_pem(&certificate).expect("parse");
        assert_eq!(parsed.subject_common_name(), Some("localhost"));
        assert!(parsed.san_dns.contains(&"localhost".to_owned()));
        parsed.verify_self_signature().expect("self signature");

        assert!(!ensure_tls_certificate(&directory, false).expect("existing pair is preserved"));
        assert_eq!(
            std::fs::read_to_string(directory.join(SERVER_CERT_FILE)).expect("certificate"),
            certificate
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn a_half_pair_is_rejected() {
        let directory = temp_dir("half");
        std::fs::write(directory.join(SERVER_CERT_FILE), b"certificate").expect("write");
        let error = ensure_tls_certificate(&directory, false).expect_err("half pair");
        assert!(error.to_string().contains("server.key"));
        let _ = std::fs::remove_dir_all(directory);
    }
}
