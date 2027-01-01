use std::{fmt, io};

use crate::types::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version, header};
use nanocode_bytes::Bytes;
use nanocode_io::{AsyncReadExt, AsyncWriteExt};
use nanocode_sync::Duplex;

pub const HEAD_BYTES_MAX: usize = 8192 + 4096 * 100;
pub const HEADERS_MAX: usize = 100;
pub const READ_BYTES: usize = 16 * 1024;
pub const LAST_CHUNK: &[u8] = b"0\r\n\r\n";
const CHUNK_LINE_BYTES_MAX: usize = 16 * 1024;
const TRAILER_BYTES_MAX: usize = 16 * 1024;
const CRLF: &[u8] = b"\r\n";

pub type Io = Box<dyn Duplex>;

#[derive(Debug)]
pub enum WireError {
    Io(io::Error),
    Closed { partial: bool },
    HeadTooLarge,
    Parse(String),
    Truncated,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Closed { partial: false } => {
                f.write_str("connection closed before a message began")
            }
            Self::Closed { partial: true } => {
                f.write_str("connection closed in the middle of a message head")
            }
            Self::HeadTooLarge => write!(f, "message head over {HEAD_BYTES_MAX} bytes"),
            Self::Parse(detail) => write!(f, "invalid HTTP message: {detail}"),
            Self::Truncated => f.write_str("connection closed before message completed"),
        }
    }
}

impl std::error::Error for WireError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for WireError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub struct Connection {
    io: Io,
    buffer: Vec<u8>,
    start: usize,
    end: usize,
}

impl Connection {
    #[must_use]
    pub fn new(io: Io) -> Self {
        Self::with_unread(io, Vec::new())
    }

    #[must_use]
    pub const fn with_unread(io: Io, unread: Vec<u8>) -> Self {
        Self {
            io,
            end: unread.len(),
            buffer: unread,
            start: 0,
        }
    }

    #[must_use]
    pub fn unread(&self) -> &[u8] {
        &self.buffer[self.start..self.end]
    }

    pub fn consume(&mut self, count: usize) {
        assert!(count <= self.unread().len());
        self.start += count;
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
        }
    }

    fn take(&mut self, count: usize) -> Bytes {
        let bytes = Bytes::copy_from_slice(&self.unread()[..count]);
        self.consume(count);
        bytes
    }

    pub async fn fill(&mut self) -> io::Result<usize> {
        if self.start > 0 {
            self.buffer.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
        let wanted = self.end + READ_BYTES;
        if self.buffer.len() < wanted {
            self.buffer.resize(wanted, 0);
        }
        let read = self.io.read(&mut self.buffer[self.end..]).await?;
        self.end += read;
        Ok(read)
    }

    pub async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.io.write_all(bytes).await
    }

    pub async fn write_all_vectored(
        &mut self,
        mut slices: &mut [io::IoSlice<'_>],
    ) -> io::Result<()> {
        while !slices.is_empty() {
            let written = self.io.write_vectored(slices).await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            io::IoSlice::advance_slices(&mut slices, written);
        }
        Ok(())
    }

    pub async fn flush(&mut self) -> io::Result<()> {
        self.io.flush().await
    }

    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.io.shutdown().await
    }

    #[must_use]
    pub fn into_parts(mut self) -> (Io, Vec<u8>) {
        self.buffer.truncate(self.end);
        self.buffer.drain(..self.start);
        (self.io, self.buffer)
    }

    pub fn io_mut(&mut self) -> &mut Io {
        &mut self.io
    }

    async fn head<T>(
        &mut self,
        parse: impl Fn(&[u8]) -> Result<Option<(T, usize)>, WireError>,
    ) -> Result<T, WireError> {
        let (mut parsed, mut closed) = (0, false);
        loop {
            let unread = self.unread();
            let give_up = closed || unread.len() > HEAD_BYTES_MAX;
            if unread.len() > parsed && (give_up || unread[parsed..].contains(&b'\n')) {
                parsed = unread.len();
                if let Some((head, length)) = parse(unread)? {
                    if length > HEAD_BYTES_MAX {
                        return Err(WireError::HeadTooLarge);
                    }
                    self.consume(length);
                    return Ok(head);
                }
            }
            if closed {
                return Err(WireError::Closed {
                    partial: !self.unread().is_empty(),
                });
            }
            if self.unread().len() > HEAD_BYTES_MAX {
                return Err(WireError::HeadTooLarge);
            }
            closed = self.fill().await? == 0;
        }
    }

    pub async fn response_head(&mut self) -> Result<ResponseHead, WireError> {
        self.head(parse_response).await
    }

    pub async fn request_head(&mut self) -> Result<RequestHead, WireError> {
        self.head(parse_request).await
    }
}

pub struct ResponseHead {
    pub status: StatusCode,
    pub version: Version,
    pub reason: Option<String>,
    pub headers: HeaderMap,
}

pub struct RequestHead {
    pub method: Method,
    pub target: String,
    pub version: Version,
    pub headers: HeaderMap,
}

const fn version(minor: u8) -> Version {
    if minor == 0 {
        Version::HTTP_10
    } else {
        Version::HTTP_11
    }
}

fn header_map(parsed: &[crate::parse::Header<'_>]) -> Result<HeaderMap, WireError> {
    let mut headers = HeaderMap::with_capacity(parsed.len());
    for h in parsed {
        let name = HeaderName::from_bytes(h.name.as_bytes())
            .map_err(|e| WireError::Parse(e.to_string()))?;
        let value = HeaderValue::from_bytes(h.value)
            .map_err(|e| WireError::Parse(format!("header {name}: {e}")))?;
        headers.append(name, value);
    }
    Ok(headers)
}

fn parse_error(error: crate::parse::Error) -> WireError {
    match error {
        crate::parse::Error::TooManyHeaders => {
            WireError::Parse(format!("more than {HEADERS_MAX} headers"))
        }
        other => WireError::Parse(other.to_string()),
    }
}

pub fn parse_response(bytes: &[u8]) -> Result<Option<(ResponseHead, usize)>, WireError> {
    let mut parsed = [crate::parse::EMPTY_HEADER; HEADERS_MAX];
    let mut response = crate::parse::Response::new(&mut parsed);
    let crate::parse::Status::Complete(length) = response.parse(bytes).map_err(parse_error)? else {
        return Ok(None);
    };
    let status = StatusCode::from_u16(
        response
            .code
            .expect("a complete response has a status code"),
    )
    .map_err(|e| WireError::Parse(e.to_string()))?;
    let reason = response
        .reason
        .filter(|r| Some(*r) != status.canonical_reason())
        .map(str::to_owned);
    Ok(Some((
        ResponseHead {
            status,
            version: version(response.version.expect("a complete response has a version")),
            reason,
            headers: header_map(response.headers)?,
        },
        length,
    )))
}

pub fn parse_request(bytes: &[u8]) -> Result<Option<(RequestHead, usize)>, WireError> {
    let mut parsed = [crate::parse::EMPTY_HEADER; HEADERS_MAX];
    let mut request = crate::parse::Request::new(&mut parsed);
    let crate::parse::Status::Complete(length) = request.parse(bytes).map_err(parse_error)? else {
        return Ok(None);
    };
    let method = Method::from_bytes(
        request
            .method
            .expect("a complete request has a method")
            .as_bytes(),
    )
    .map_err(|e| WireError::Parse(e.to_string()))?;
    Ok(Some((
        RequestHead {
            method,
            target: request
                .path
                .expect("a complete request has a target")
                .to_owned(),
            version: version(request.version.expect("a complete request has a version")),
            headers: header_map(request.headers)?,
        },
        length,
    )))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    Empty,
    Length(u64),
    Chunked,
    Close,
}

fn chunked(headers: &HeaderMap) -> Option<bool> {
    let mut last = None;
    for value in headers.get_all(header::TRANSFER_ENCODING) {
        let Ok(value) = value.to_str() else {
            last = Some(false);
            continue;
        };
        let coding = value.rsplit(',').map(str::trim).find(|c| !c.is_empty());
        last = coding.map_or(last.or(Some(false)), |c| {
            Some(c.eq_ignore_ascii_case("chunked"))
        });
    }
    last
}

#[must_use]
pub fn decimal(value: &str) -> Option<u64> {
    let value = value.trim();
    (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

pub(crate) fn content_length_header(headers: &HeaderMap) -> Option<u64> {
    decimal(headers.get(header::CONTENT_LENGTH)?.to_str().ok()?)
}

fn content_length(headers: &HeaderMap) -> Result<Option<u64>, WireError> {
    let mut length = None;
    for value in headers.get_all(header::CONTENT_LENGTH) {
        for part in value.to_str().unwrap_or_default().split(',') {
            let parsed = decimal(part)
                .ok_or_else(|| WireError::Parse("invalid content-length".to_owned()))?;
            if length.is_some_and(|l| l != parsed) {
                return Err(WireError::Parse("conflicting content-length".to_owned()));
            }
            length = Some(parsed);
        }
    }
    Ok(length)
}

pub fn response_framing(
    method: &Method,
    status: StatusCode,
    headers: &HeaderMap,
) -> Result<Framing, WireError> {
    if method == Method::HEAD
        || status.is_informational()
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
        || (method == Method::CONNECT && status.is_success())
    {
        return Ok(Framing::Empty);
    }
    match chunked(headers) {
        Some(true) => return Ok(Framing::Chunked),
        Some(false) => return Ok(Framing::Close),
        None => {}
    }
    Ok(match content_length(headers)? {
        Some(0) => Framing::Empty,
        Some(length) => Framing::Length(length),
        None => Framing::Close,
    })
}

pub fn request_framing(headers: &HeaderMap) -> Result<Framing, WireError> {
    match chunked(headers) {
        Some(_) if headers.contains_key(header::CONTENT_LENGTH) => {
            return Err(WireError::Parse(
                "transfer-encoding with content-length".to_owned(),
            ));
        }
        Some(true) => return Ok(Framing::Chunked),
        Some(false) => {
            return Err(WireError::Parse(
                "transfer-encoding that does not end in chunked".to_owned(),
            ));
        }
        None => {}
    }
    Ok(match content_length(headers)? {
        None | Some(0) => Framing::Empty,
        Some(length) => Framing::Length(length),
    })
}

#[must_use]
pub fn keeps_alive(version: Version, headers: &HeaderMap) -> bool {
    let mut close = version == Version::HTTP_10;
    for value in headers.get_all(header::CONNECTION) {
        for token in value.to_str().unwrap_or_default().split(',').map(str::trim) {
            if token.eq_ignore_ascii_case("close") {
                return false;
            }
            if token.eq_ignore_ascii_case("keep-alive") {
                close = false;
            }
        }
    }
    !close
}

fn write_line(output: &mut Vec<u8>, parts: &[&[u8]]) {
    for part in parts {
        output.extend_from_slice(part);
    }
    output.extend_from_slice(CRLF);
}

fn write_header(output: &mut Vec<u8>, name: &[u8], value: &HeaderValue) {
    write_line(output, &[name, b": ", value.as_bytes()]);
}

#[must_use]
pub fn request_head(method: &Method, target: &str, headers: &HeaderMap) -> Vec<u8> {
    request_head_with_order(method, target, headers, &[])
}

pub(crate) fn request_head_with_order(
    method: &Method,
    target: &str,
    headers: &HeaderMap,
    order: &[(HeaderName, String)],
) -> Vec<u8> {
    let mut output = Vec::with_capacity(64 + headers.len() * 32);
    write_line(
        &mut output,
        &[
            method.as_str().as_bytes(),
            b" ",
            target.as_bytes(),
            b" HTTP/1.1",
        ],
    );
    for (name, spelling) in order {
        for value in headers.get_all(name) {
            write_header(&mut output, spelling.as_bytes(), value);
        }
    }
    for (name, value) in headers {
        if order.is_empty() || !order.iter().any(|(ordered, _)| ordered == name) {
            write_header(&mut output, name.as_str().as_bytes(), value);
        }
    }
    output.extend_from_slice(CRLF);
    output
}

#[must_use]
pub fn response_head(status: StatusCode, reason: Option<&str>, headers: &HeaderMap) -> Vec<u8> {
    let reason = reason
        .or_else(|| status.canonical_reason())
        .unwrap_or_default();
    let mut output = Vec::with_capacity(64 + headers.len() * 32);
    write_line(
        &mut output,
        &[
            b"HTTP/1.1 ",
            status.as_str().as_bytes(),
            b" ",
            reason.as_bytes(),
        ],
    );
    for (name, value) in headers {
        write_header(&mut output, name.as_str().as_bytes(), value);
    }
    output.extend_from_slice(CRLF);
    output
}

#[must_use]
pub fn chunk(data: &[u8]) -> Vec<u8> {
    let size = format!("{:x}", data.len());
    let mut output = Vec::with_capacity(size.len() + data.len() + 2 * CRLF.len());
    write_line(&mut output, &[size.as_bytes()]);
    write_line(&mut output, &[data]);
    output
}

#[derive(Clone, Copy, Debug)]
enum Chunk {
    Size,
    Data(u64),
    DataEnd,
    Trailers(usize),
}

#[derive(Clone, Copy, Debug)]
enum State {
    Length(u64),
    Chunked(Chunk),
    Close,
    Done,
}

pub struct BodyReader {
    connection: Connection,
    state: State,
}

impl BodyReader {
    #[must_use]
    pub const fn new(connection: Connection, framing: Framing) -> Self {
        let state = match framing {
            Framing::Empty | Framing::Length(0) => State::Done,
            Framing::Length(length) => State::Length(length),
            Framing::Chunked => State::Chunked(Chunk::Size),
            Framing::Close => State::Close,
        };
        Self { connection, state }
    }

    #[must_use]
    pub const fn is_done(&self) -> bool {
        matches!(self.state, State::Done)
    }

    #[must_use]
    pub fn has_unread(&self) -> bool {
        !self.connection.unread().is_empty()
    }

    #[must_use]
    pub fn into_connection(self) -> Connection {
        self.connection
    }

    async fn more(&mut self) -> Result<(), WireError> {
        if self.connection.fill().await? == 0 {
            return Err(WireError::Truncated);
        }
        Ok(())
    }

    async fn read_part(&mut self, remaining: u64) -> Result<(Bytes, u64), WireError> {
        if self.connection.unread().is_empty() {
            self.more().await?;
        }
        let available = self.connection.unread().len();
        let count = usize::try_from(remaining).map_or(available, |r| r.min(available));
        Ok((self.connection.take(count), remaining - count as u64))
    }

    pub async fn next(&mut self) -> Result<Option<Bytes>, WireError> {
        loop {
            match self.state {
                State::Done => return Ok(None),
                State::Length(remaining) => {
                    let (bytes, left) = self.read_part(remaining).await?;
                    self.state = if left == 0 {
                        State::Done
                    } else {
                        State::Length(left)
                    };
                    return Ok(Some(bytes));
                }
                State::Close => {
                    if self.connection.unread().is_empty() && self.connection.fill().await? == 0 {
                        self.state = State::Done;
                        return Ok(None);
                    }
                    let count = self.connection.unread().len();
                    return Ok(Some(self.connection.take(count)));
                }
                State::Chunked(chunk) => {
                    if let Some(data) = self.chunked(chunk).await? {
                        return Ok(Some(data));
                    }
                }
            }
        }
    }

    async fn line(&mut self, limit: usize, control_err: &str) -> Result<usize, WireError> {
        loop {
            let unread = self.connection.unread();
            let over = match unread.windows(CRLF.len()).position(|w| w == CRLF) {
                Some(end) if end + CRLF.len() <= limit => {
                    if unread[..end]
                        .iter()
                        .any(|b| b.is_ascii_control() && *b != b'\t')
                    {
                        return Err(WireError::Parse(control_err.to_owned()));
                    }
                    return Ok(end);
                }
                Some(_) => true,
                None => unread.len() >= limit,
            };
            if over {
                return Err(WireError::Parse(format!("chunk line over {limit} bytes")));
            }
            self.more().await?;
        }
    }

    async fn chunked(&mut self, chunk: Chunk) -> Result<Option<Bytes>, WireError> {
        match chunk {
            Chunk::Size => {
                let end = self
                    .line(CHUNK_LINE_BYTES_MAX, "chunk size line with a control byte")
                    .await?;
                let line = &self.connection.unread()[..end];
                let digits = line
                    .iter()
                    .position(|b| !b.is_ascii_hexdigit())
                    .unwrap_or(line.len());
                let extension = line[digits..]
                    .iter()
                    .find(|b| !matches!(b, b' ' | b'\t'))
                    .is_none_or(|b| *b == b';');
                let size = std::str::from_utf8(&line[..digits])
                    .ok()
                    .filter(|d| !d.is_empty() && extension)
                    .and_then(|d| u64::from_str_radix(d, 16).ok())
                    .ok_or_else(|| WireError::Parse("invalid chunk size".to_owned()))?;
                self.connection.consume(end + CRLF.len());
                self.state = State::Chunked(if size == 0 {
                    Chunk::Trailers(0)
                } else {
                    Chunk::Data(size)
                });
                Ok(None)
            }
            Chunk::Data(remaining) => {
                let (bytes, left) = self.read_part(remaining).await?;
                self.state = State::Chunked(if left == 0 {
                    Chunk::DataEnd
                } else {
                    Chunk::Data(left)
                });
                Ok(Some(bytes))
            }
            Chunk::DataEnd => {
                while self.connection.unread().len() < CRLF.len() {
                    self.more().await?;
                }
                if &self.connection.unread()[..CRLF.len()] != CRLF {
                    return Err(WireError::Parse("chunk data without CRLF".to_owned()));
                }
                self.connection.consume(CRLF.len());
                self.state = State::Chunked(Chunk::Size);
                Ok(None)
            }
            Chunk::Trailers(read) => {
                let end = self
                    .line(TRAILER_BYTES_MAX - read, "trailer line with a control byte")
                    .await?;
                self.connection.consume(end + CRLF.len());
                self.state = if end == 0 {
                    State::Done
                } else {
                    State::Chunked(Chunk::Trailers(read + end + CRLF.len()))
                };
                Ok(None)
            }
        }
    }
}
