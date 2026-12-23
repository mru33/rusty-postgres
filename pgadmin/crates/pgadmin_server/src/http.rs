//! HTTP/1.1 request parsing and response writing.
//!
//! Parsing enforces hard limits before allocating: an 8 KiB request line,
//! 64 headers (and 64 KiB of header bytes), and a 1 MiB body. Oversized
//! requests are rejected with `431` or `413`. `Transfer-Encoding` is rejected
//! outright (the server never implements chunked bodies), and requests that
//! carry both `Transfer-Encoding` and `Content-Length` are rejected as request
//! smuggling attempts.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::json::Value;
use crate::session::Session;

/// Maximum length of the request line, in bytes.
pub const MAX_REQUEST_LINE: usize = 8 * 1024;
/// Maximum number of request headers.
pub const MAX_HEADERS: usize = 64;
/// Maximum total size of the header section, in bytes.
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Maximum request body size, in bytes.
pub const MAX_BODY: usize = 1024 * 1024;
/// Hard connection-level cap for uploads; handlers enforce tighter limits.
pub const MAX_UPLOAD_BODY: usize = 512 * 1024 * 1024;

/// An HTTP method understood by the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    /// `GET`
    Get,
    /// `HEAD`
    Head,
    /// `POST`
    Post,
    /// `PUT`
    Put,
    /// `PATCH`
    Patch,
    /// `DELETE`
    Delete,
    /// `OPTIONS`
    Options,
}

impl Method {
    /// Parses a method token. Unsupported methods return `None`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "GET" => Some(Self::Get),
            "HEAD" => Some(Self::Head),
            "POST" => Some(Self::Post),
            "PUT" => Some(Self::Put),
            "PATCH" => Some(Self::Patch),
            "DELETE" => Some(Self::Delete),
            "OPTIONS" => Some(Self::Options),
            _ => None,
        }
    }

    /// Returns the canonical method name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Options => "OPTIONS",
        }
    }

    /// Whether this method mutates server state and therefore needs CSRF
    /// protection.
    pub fn is_mutation(self) -> bool {
        matches!(self, Self::Post | Self::Put | Self::Patch | Self::Delete)
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// HTTP protocol version of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    /// `HTTP/1.0`
    Http10,
    /// `HTTP/1.1`
    Http11,
}

/// An ordered, case-insensitive multimap of HTTP headers.
#[derive(Debug, Clone, Default)]
pub struct Headers {
    entries: Vec<(String, String)>,
}

impl Headers {
    /// Creates an empty header map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a header. The name is stored lowercased.
    pub fn insert(&mut self, name: impl AsRef<str>, value: impl Into<String>) {
        self.entries
            .push((name.as_ref().to_ascii_lowercase(), value.into()));
    }

    /// Returns the first value for `name` (case-insensitive).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Returns every value for `name` (case-insensitive).
    pub fn get_all(&self, name: &str) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }

    /// Number of stored headers.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no headers are stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over stored headers in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Reads a cookie value from the `Cookie` header.
    pub fn cookie(&self, name: &str) -> Option<String> {
        for header in self.get_all("cookie") {
            for pair in header.split(';') {
                let pair = pair.trim();
                if let Some((key, value)) = pair.split_once('=')
                    && key.trim() == name
                {
                    return Some(value.trim().to_owned());
                }
            }
        }
        None
    }
}

/// A parsed query string, preserving duplicate keys and their order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query(Vec<(String, String)>);

impl Query {
    /// Parses a raw query string (without the leading `?`).
    ///
    /// Percent escapes are decoded and `+` is treated as a space.
    pub fn parse(raw: &str) -> Result<Self> {
        let mut pairs = Vec::new();
        if raw.is_empty() {
            return Ok(Self(pairs));
        }
        for part in raw.split('&') {
            if part.is_empty() {
                continue;
            }
            let (key, value) = match part.split_once('=') {
                Some((key, value)) => (key, value),
                None => (part, ""),
            };
            pairs.push((percent_decode(key, true)?, percent_decode(value, true)?));
        }
        Ok(Self(pairs))
    }

    /// Returns the first value for `name`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Returns all key/value pairs in order.
    pub fn pairs(&self) -> &[(String, String)] {
        &self.0
    }

    /// Whether the query string has no pairs.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// A parsed HTTP request.
#[derive(Debug, Clone)]
pub struct Request {
    /// Request method.
    pub method: Method,
    /// Raw request target (path plus query string).
    pub target: String,
    /// Percent-decoded path.
    pub path: String,
    /// Parsed query string.
    pub query: Query,
    /// Protocol version.
    pub version: Version,
    /// Request headers.
    pub headers: Headers,
    /// Raw request body.
    pub body: Vec<u8>,
    /// Path parameters captured by the router.
    pub params: HashMap<String, String>,
    /// Correlation id assigned by middleware.
    pub request_id: String,
    /// Session attached by middleware, when the cookie is valid.
    pub session: Option<Session>,
    /// Peer address of the connection, used for rate limiting.
    pub peer_addr: Option<std::net::SocketAddr>,
}

impl Request {
    /// Parses one request from a byte slice.
    pub fn parse(raw: &[u8]) -> Result<Self> {
        let mut cursor = std::io::Cursor::new(raw);
        read_request(&mut cursor)?.ok_or_else(|| Error::bad_request("empty request"))
    }

    /// Whether the connection should stay open after this request.
    pub fn keep_alive(&self) -> bool {
        let connection = self.headers.get("connection").map(str::to_ascii_lowercase);
        let tokens = |value: &str| -> Vec<String> {
            value.split(',').map(|t| t.trim().to_owned()).collect()
        };
        match self.version {
            Version::Http11 => connection
                .as_deref()
                .map(|value| !tokens(value).iter().any(|t| t == "close"))
                .unwrap_or(true),
            Version::Http10 => connection
                .as_deref()
                .map(|value| tokens(value).iter().any(|t| t == "keep-alive"))
                .unwrap_or(false),
        }
    }

    /// The `Content-Type` header, if present.
    pub fn content_type(&self) -> Option<&str> {
        self.headers.get("content-type")
    }
}

/// Reads one request from `reader`, or `None` at a clean end of stream.
///
/// Returns an [`Error`] whose status is one of `400`, `405`, `413`, `431`,
/// `501` or `505` for malformed or oversized input.
pub fn read_request<R: BufRead>(reader: &mut R) -> Result<Option<Request>> {
    read_request_with_limit(reader, MAX_BODY)
}

/// Reads one request with an explicit body limit.
///
/// The request-line and header limits are unchanged. Returns an [`Error`]
/// whose status is one of `400`, `405`, `413`, `431`, `501` or `505` for
/// malformed or oversized input.
pub fn read_request_with_limit<R: BufRead>(
    reader: &mut R,
    max_body: usize,
) -> Result<Option<Request>> {
    let mut line = Vec::new();
    let read = read_limited_line(reader, &mut line, MAX_REQUEST_LINE)?;
    if read == 0 {
        return Ok(None);
    }
    let request_line = std::str::from_utf8(trim_line(&line))
        .map_err(|_| Error::bad_request("request line is not valid UTF-8"))?
        .to_owned();
    let mut parts = request_line.split(' ');
    let method_text = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::bad_request("missing method"))?;
    let target = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::bad_request("missing request target"))?;
    let version_text = parts
        .next()
        .ok_or_else(|| Error::bad_request("missing HTTP version"))?;
    if parts.next().is_some() {
        return Err(Error::bad_request("malformed request line"));
    }
    let method = Method::parse(method_text)
        .ok_or_else(|| Error::new(405, format!("unsupported method {method_text}")))?;
    let version = match version_text {
        "HTTP/1.1" => Version::Http11,
        "HTTP/1.0" => Version::Http10,
        _ => return Err(Error::new(505, "HTTP version not supported")),
    };
    if !target.starts_with('/') {
        return Err(Error::bad_request(
            "only origin-form request targets are supported",
        ));
    }
    if target.contains('#') {
        return Err(Error::bad_request(
            "request target must not contain a fragment",
        ));
    }

    let mut headers = Headers::new();
    let mut header_bytes = 0usize;
    loop {
        line.clear();
        let remaining = MAX_HEADER_BYTES.saturating_sub(header_bytes);
        let read = read_limited_line(reader, &mut line, remaining)?;
        if read == 0 {
            return Err(Error::bad_request("unexpected end of stream in headers"));
        }
        header_bytes += read;
        if header_bytes > MAX_HEADER_BYTES {
            return Err(Error::new(431, "header section too large"));
        }
        let text = std::str::from_utf8(trim_line(&line))
            .map_err(|_| Error::bad_request("header is not valid UTF-8"))?;
        if text.is_empty() {
            break;
        }
        if text.starts_with(' ') || text.starts_with('\t') {
            return Err(Error::bad_request("obsolete line folding is not allowed"));
        }
        let (name, value) = text
            .split_once(':')
            .ok_or_else(|| Error::bad_request("malformed header"))?;
        if name.is_empty() || !name.bytes().all(is_token_byte) {
            return Err(Error::bad_request("invalid header name"));
        }
        if headers.len() >= MAX_HEADERS {
            return Err(Error::new(431, "too many headers"));
        }
        if value.bytes().any(|b| b == 0 || (b < 0x20 && b != b'\t')) {
            return Err(Error::bad_request("invalid header value"));
        }
        headers.insert(name, value.trim());
    }

    let mut content_length: Option<usize> = None;
    for value in headers.get_all("content-length") {
        for part in value.split(',') {
            let part = part.trim();
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Error::bad_request("invalid Content-Length"));
            }
            let length: usize = part
                .parse()
                .map_err(|_| Error::bad_request("invalid Content-Length"))?;
            match content_length {
                Some(existing) if existing != length => {
                    return Err(Error::bad_request("conflicting Content-Length values"));
                }
                _ => content_length = Some(length),
            }
        }
    }
    if headers.get("transfer-encoding").is_some() {
        if content_length.is_some() {
            return Err(Error::bad_request(
                "Content-Length and Transfer-Encoding must not be combined",
            ));
        }
        return Err(Error::new(501, "Transfer-Encoding is not supported"));
    }
    let body_length = content_length.unwrap_or(0);
    if body_length > max_body {
        return Err(Error::new(413, "request body too large"));
    }
    let mut body = vec![0u8; body_length];
    if body_length > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|_| Error::bad_request("incomplete request body"))?;
    }

    let (raw_path, raw_query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };
    let path = percent_decode(raw_path, false)?;
    if path.contains('\0') {
        return Err(Error::bad_request("NUL byte in path"));
    }
    if path.split('/').any(|segment| segment == "..") {
        return Err(Error::bad_request("parent path segments are not allowed"));
    }
    let query = Query::parse(raw_query)?;

    Ok(Some(Request {
        method,
        target: target.to_owned(),
        path,
        query,
        version,
        headers,
        body,
        params: HashMap::new(),
        request_id: String::new(),
        session: None,
        peer_addr: None,
    }))
}

fn read_limited_line<R: BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    limit: usize,
) -> Result<usize> {
    // Read in bounded pieces so a peer cannot exhaust memory by never sending
    // a newline.
    let start = line.len();
    loop {
        let available = match reader.fill_buf() {
            Ok(buffer) => buffer,
            // An idle keep-alive connection hits the read timeout. Treat it as
            // a clean end of stream instead of an error response.
            Err(error)
                if line.len() == start
                    && matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                return Ok(0);
            }
            Err(_) => return Err(Error::bad_request("failed to read request")),
        };
        if available.is_empty() {
            break;
        }
        let newline = available
            .iter()
            .position(|&byte| byte == b'\n')
            .map(|position| position + 1);
        let wanted = newline.unwrap_or(available.len());
        let room = (limit + 1).saturating_sub(line.len());
        let take = wanted.min(room);
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if line.len() > limit {
            return Err(Error::new(431, "request line or header too large"));
        }
        if newline.is_some() && take == wanted {
            break;
        }
    }
    let read = line.len() - start;
    if read > 0 && !line.ends_with(b"\n") {
        return Err(Error::bad_request("unterminated request line"));
    }
    Ok(read)
}

fn trim_line(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && matches!(line[end - 1], b'\r' | b'\n') {
        end -= 1;
    }
    &line[..end]
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Percent-decodes `input`.
///
/// When `plus_as_space` is set (query strings), `+` decodes to a space.
/// Invalid escapes and non-UTF-8 results are rejected with `400`.
pub fn percent_decode(input: &str, plus_as_space: bool) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(Error::bad_request("truncated percent escape"));
                }
                let high = hex_value(bytes[index + 1])
                    .ok_or_else(|| Error::bad_request("invalid percent escape"))?;
                let low = hex_value(bytes[index + 2])
                    .ok_or_else(|| Error::bad_request("invalid percent escape"))?;
                out.push(high * 16 + low);
                index += 3;
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| Error::bad_request("percent-decoded data is not UTF-8"))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// An HTTP response.
#[derive(Debug, Clone)]
pub struct Response {
    /// Status code.
    pub status: u16,
    /// Response headers in insertion order.
    pub headers: Vec<(String, String)>,
    /// Response body bytes.
    pub body: Vec<u8>,
    /// File streamed with chunked transfer encoding, when set.
    pub stream: Option<StreamBody>,
}

/// A file-backed response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamBody {
    /// File to stream. It is removed after the response is written.
    pub path: PathBuf,
}

impl Response {
    /// Creates an empty response with the given status.
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            stream: None,
        }
    }

    /// Creates a chunked response streaming `path` with `content_type`.
    pub fn stream(status: u16, content_type: &str, path: impl Into<PathBuf>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), content_type.to_owned())],
            body: Vec::new(),
            stream: Some(StreamBody { path: path.into() }),
        }
    }

    /// Creates a text response with an explicit content type.
    pub fn text(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self::new(status)
            .header("Content-Type", content_type)
            .body(body)
    }

    /// Creates an HTML response.
    pub fn html(body: impl Into<Vec<u8>>) -> Self {
        Self::text(200, "text/html; charset=utf-8", body)
    }

    /// Creates a JSON response.
    pub fn json(status: u16, value: &Value) -> Self {
        Self::text(status, "application/json", value.to_json().into_bytes())
    }

    /// Creates a response with no body.
    pub fn empty(status: u16) -> Self {
        Self::new(status)
    }

    /// Sets the body.
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    /// Appends a header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Appends a header in place.
    pub fn set_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.headers.push((name.into(), value.into()));
    }

    /// Whether a header with this name is already present.
    pub fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
    }

    /// The canonical reason phrase for this response's status.
    pub fn reason(&self) -> &'static str {
        reason_phrase(self.status)
    }

    /// Writes the response to `writer`.
    ///
    /// `head` suppresses the body (for `HEAD` requests) while keeping the
    /// computed `Content-Length`. `keep_alive` controls the `Connection`
    /// header.
    pub fn write_to<W: Write>(
        &self,
        writer: &mut W,
        head: bool,
        keep_alive: bool,
    ) -> io::Result<()> {
        let mut buffer = Vec::with_capacity(self.body.len() + 256);
        write!(
            &mut buffer,
            "HTTP/1.1 {} {}\r\n",
            self.status,
            self.reason()
        )?;
        for (name, value) in &self.headers {
            if name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("connection")
            {
                continue;
            }
            write!(&mut buffer, "{name}: {value}\r\n")?;
        }
        if !self.body.is_empty() && !self.has_header("content-type") {
            buffer.extend_from_slice(b"Content-Type: text/plain; charset=utf-8\r\n");
        }
        if self.stream.is_some() {
            buffer.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
        } else {
            write!(&mut buffer, "Content-Length: {}\r\n", self.body.len())?;
        }
        buffer.extend_from_slice(if keep_alive {
            b"Connection: keep-alive\r\n"
        } else {
            b"Connection: close\r\n"
        });
        buffer.extend_from_slice(b"\r\n");
        if !head {
            buffer.extend_from_slice(&self.body);
        }
        writer.write_all(&buffer)?;
        if let Some(stream) = &self.stream {
            let guard = TempFileGuard(&stream.path);
            if !head {
                let mut file = std::fs::File::open(&stream.path)?;
                let mut chunk = [0u8; 16 * 1024];
                loop {
                    let read = file.read(&mut chunk)?;
                    if read == 0 {
                        break;
                    }
                    write!(writer, "{read:x}\r\n")?;
                    writer.write_all(&chunk[..read])?;
                    writer.write_all(b"\r\n")?;
                }
                writer.write_all(b"0\r\n\r\n")?;
            }
            drop(guard);
        }
        writer.flush()
    }
}

/// Removes a streamed response file when it goes out of scope.
struct TempFileGuard<'a>(&'a Path);

impl Drop for TempFileGuard<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

/// Returns the canonical reason phrase for an HTTP status code.
pub fn reason_phrase(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "Unknown",
    }
}
