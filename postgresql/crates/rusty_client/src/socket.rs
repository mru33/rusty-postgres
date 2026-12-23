//! Stream abstraction over TCP and Unix-domain sockets.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::net::UnixStream;

use crate::{ClientError, ClientOptions};

/// Where to connect, without any credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) connect_timeout: Option<Duration>,
}

impl Target {
    pub(crate) fn from_options(options: &ClientOptions) -> Self {
        Self {
            host: options.host.clone(),
            port: options.port,
            connect_timeout: options.connect_timeout,
        }
    }

    /// Whether the host names a Unix socket path.
    pub(crate) fn is_unix(&self) -> bool {
        self.host.starts_with('/')
    }

    /// Opens a connection, honouring the configured timeout.
    pub(crate) fn connect(&self) -> Result<Connection, ClientError> {
        if self.is_unix() {
            return self.connect_unix();
        }

        let addresses = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(ClientError::from_io)?;
        let mut last_error = None;
        for address in addresses {
            let result = match self.connect_timeout {
                Some(timeout) => TcpStream::connect_timeout(&address, timeout),
                None => TcpStream::connect(address),
            };
            match result {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    return Ok(Connection::Tcp(stream));
                }
                Err(error) => last_error = Some(error),
            }
        }

        Err(ClientError::from_io(last_error.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("could not resolve {}:{}", self.host, self.port),
            )
        })))
    }

    #[cfg(unix)]
    fn connect_unix(&self) -> Result<Connection, ClientError> {
        let stream = UnixStream::connect(&self.host).map_err(ClientError::from_io)?;
        Ok(Connection::Unix(stream))
    }

    #[cfg(not(unix))]
    fn connect_unix(&self) -> Result<Connection, ClientError> {
        Err(ClientError::Unsupported(
            "Unix-domain sockets are not supported on this platform".to_owned(),
        ))
    }
}

/// A connected stream to the server.
#[derive(Debug)]
pub(crate) enum Connection {
    /// A TCP connection.
    Tcp(TcpStream),
    /// A Unix-domain socket connection.
    #[cfg(unix)]
    Unix(UnixStream),
}

impl Connection {
    /// Sets or clears read and write timeouts.
    pub(crate) fn set_timeout(&self, timeout: Option<Duration>) -> Result<(), ClientError> {
        match self {
            Self::Tcp(stream) => {
                stream
                    .set_read_timeout(timeout)
                    .map_err(ClientError::from_io)?;
                stream
                    .set_write_timeout(timeout)
                    .map_err(ClientError::from_io)
            }
            #[cfg(unix)]
            Self::Unix(stream) => {
                stream
                    .set_read_timeout(timeout)
                    .map_err(ClientError::from_io)?;
                stream
                    .set_write_timeout(timeout)
                    .map_err(ClientError::from_io)
            }
        }
    }

    /// Sets or clears the read timeout.
    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), ClientError> {
        match self {
            Self::Tcp(stream) => stream
                .set_read_timeout(timeout)
                .map_err(ClientError::from_io),
            #[cfg(unix)]
            Self::Unix(stream) => stream
                .set_read_timeout(timeout)
                .map_err(ClientError::from_io),
        }
    }

    /// Sets or clears the write timeout.
    pub(crate) fn set_write_timeout(&self, timeout: Option<Duration>) -> Result<(), ClientError> {
        match self {
            Self::Tcp(stream) => stream
                .set_write_timeout(timeout)
                .map_err(ClientError::from_io),
            #[cfg(unix)]
            Self::Unix(stream) => stream
                .set_write_timeout(timeout)
                .map_err(ClientError::from_io),
        }
    }

    /// Sets or clears non-blocking mode.
    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> Result<(), ClientError> {
        match self {
            Self::Tcp(stream) => stream
                .set_nonblocking(nonblocking)
                .map_err(ClientError::from_io),
            #[cfg(unix)]
            Self::Unix(stream) => stream
                .set_nonblocking(nonblocking)
                .map_err(ClientError::from_io),
        }
    }

    /// Half-closes the connection, ignoring errors.
    pub(crate) fn shutdown(&self) {
        match self {
            Self::Tcp(stream) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            #[cfg(unix)]
            Self::Unix(stream) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

impl Read for Connection {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(buffer),
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buffer),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write(buffer),
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.flush(),
            #[cfg(unix)]
            Self::Unix(stream) => stream.flush(),
        }
    }
}
