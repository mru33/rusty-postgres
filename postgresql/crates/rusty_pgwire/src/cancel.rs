//! Cancel keys and backend key data.

use std::fs::File;
use std::io::Read;

use crate::{PgWireError, StartupRequest, backend_key_data, encode_cancel_request, read_startup};

/// The key a client presents to cancel a running query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CancelKey {
    /// Process ID of the backend to cancel.
    pub process_id: i32,
    /// Secret key that authenticates the cancellation.
    pub secret_key: i32,
}

impl CancelKey {
    /// Creates a cancel key.
    pub const fn new(process_id: i32, secret_key: i32) -> Self {
        Self {
            process_id,
            secret_key,
        }
    }

    /// Parses a complete `CancelRequest` packet.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] when the packet is not a valid
    /// `CancelRequest`, and [`PgWireError::Io`] when it is truncated.
    pub fn parse(packet: &[u8]) -> Result<Self, PgWireError> {
        let mut cursor = packet;
        match read_startup(&mut cursor)? {
            StartupRequest::Cancel {
                process_id,
                secret_key,
            } => Ok(Self::new(process_id, secret_key)),
            _ => Err(PgWireError::Protocol("packet is not a CancelRequest")),
        }
    }

    /// Encodes this key as a complete `CancelRequest` packet.
    pub fn encode(self) -> [u8; 16] {
        encode_cancel_request(self.process_id, self.secret_key)
    }

    /// Converts this key into a [`StartupRequest::Cancel`] value.
    pub const fn to_startup_request(self) -> StartupRequest {
        StartupRequest::Cancel {
            process_id: self.process_id,
            secret_key: self.secret_key,
        }
    }
}

/// Key data a server sends to a client for query cancellation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendKeyData {
    /// Process ID of the backend.
    pub process_id: i32,
    /// Secret key that authenticates a cancellation.
    pub secret_key: i32,
}

impl BackendKeyData {
    /// Creates key data from explicit values.
    pub const fn new(process_id: i32, secret_key: i32) -> Self {
        Self {
            process_id,
            secret_key,
        }
    }

    /// Derives key data by reading four bytes of entropy from `entropy`.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Io`] when the entropy source cannot supply four
    /// bytes.
    pub fn from_entropy<R: Read>(process_id: i32, entropy: &mut R) -> Result<Self, PgWireError> {
        let mut bytes = [0u8; 4];
        entropy.read_exact(&mut bytes)?;
        Ok(Self::new(process_id, i32::from_be_bytes(bytes)))
    }

    /// Derives key data from the operating system entropy source.
    ///
    /// Reads from `/dev/urandom`, which is available on Unix systems.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Io`] when the entropy source cannot be opened or
    /// read.
    pub fn generate(process_id: i32) -> Result<Self, PgWireError> {
        let mut source = File::open("/dev/urandom")?;
        Self::from_entropy(process_id, &mut source)
    }

    /// Derives key data for the current process from the operating system
    /// entropy source.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Io`] when the entropy source cannot be opened or
    /// read.
    pub fn generate_for_current_process() -> Result<Self, PgWireError> {
        Self::generate(std::process::id() as i32)
    }

    /// Encodes this key data as a complete `BackendKeyData` message.
    pub fn encode(self) -> Vec<u8> {
        backend_key_data(self.process_id, self.secret_key)
    }

    /// Parses a complete `BackendKeyData` message.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] when the tag, length or payload is
    /// malformed.
    pub fn parse(message: &[u8]) -> Result<Self, PgWireError> {
        if message.len() != 13 || message[0] != b'K' {
            return Err(PgWireError::Protocol("malformed BackendKeyData message"));
        }
        let length = i32::from_be_bytes(
            message[1..5]
                .try_into()
                .map_err(|_| PgWireError::Protocol("malformed BackendKeyData length"))?,
        );
        if length != 12 {
            return Err(PgWireError::Protocol("malformed BackendKeyData length"));
        }
        let process_id = i32::from_be_bytes(
            message[5..9]
                .try_into()
                .map_err(|_| PgWireError::Protocol("malformed BackendKeyData payload"))?,
        );
        let secret_key = i32::from_be_bytes(
            message[9..13]
                .try_into()
                .map_err(|_| PgWireError::Protocol("malformed BackendKeyData payload"))?,
        );
        Ok(Self::new(process_id, secret_key))
    }

    /// Converts this key data into the matching [`CancelKey`].
    pub const fn to_cancel_key(self) -> CancelKey {
        CancelKey::new(self.process_id, self.secret_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{encode_ssl_request, read_startup};

    #[test]
    fn cancel_key_roundtrip() {
        let key = CancelKey::new(7, 9);
        let packet = key.encode();
        assert_eq!(CancelKey::parse(&packet).unwrap(), key);
        assert_eq!(
            read_startup(&mut packet.as_slice()).unwrap(),
            StartupRequest::Cancel {
                process_id: 7,
                secret_key: 9,
            }
        );
        assert_eq!(
            key.to_startup_request(),
            StartupRequest::Cancel {
                process_id: 7,
                secret_key: 9
            }
        );
    }

    #[test]
    fn cancel_key_rejects_other_packets() {
        let ssl = encode_ssl_request();
        assert!(matches!(
            CancelKey::parse(&ssl),
            Err(PgWireError::Protocol(_))
        ));
    }

    #[test]
    fn backend_key_data_roundtrip() {
        let data = BackendKeyData::new(11, 22);
        let message = data.encode();
        assert_eq!(BackendKeyData::parse(&message).unwrap(), data);
        assert_eq!(data.to_cancel_key(), CancelKey::new(11, 22));
    }

    #[test]
    fn backend_key_data_rejects_malformed_messages() {
        let data = BackendKeyData::new(11, 22);
        let message = data.encode();
        for bad in [
            &message[..message.len() - 1],
            &message[..0],
            &[b'Z', 0, 0, 0, 12, 0, 0, 0, 1, 0, 0, 0, 2],
        ] {
            assert!(matches!(
                BackendKeyData::parse(bad),
                Err(PgWireError::Protocol(_))
            ));
        }
    }

    #[test]
    fn backend_key_data_from_entropy() {
        let data = BackendKeyData::from_entropy(5, &mut [1u8, 2, 3, 4].as_slice()).unwrap();
        assert_eq!(data, BackendKeyData::new(5, 0x0102_0304));
    }
}
