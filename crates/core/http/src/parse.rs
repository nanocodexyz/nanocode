use std::{fmt, str};

use crate::types::is_token;

const fn is_uri_byte(byte: u8) -> bool {
    matches!(byte, b'!'..=0x7e | 0x80..=0xff)
}

const fn is_header_value_byte(byte: u8) -> bool {
    matches!(byte, b'\t' | b' '..=0x7e | 0x80..=0xff)
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Error {
    HeaderName,
    HeaderValue,
    NewLine,
    Status,
    Token,
    TooManyHeaders,
    Version,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::HeaderName => "invalid header name",
            Self::HeaderValue => "invalid header value",
            Self::NewLine => "invalid new line",
            Self::Status => "invalid response status",
            Self::Token => "invalid token",
            Self::TooManyHeaders => "too many headers",
            Self::Version => "invalid HTTP version",
        })
    }
}

impl std::error::Error for Error {}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum Status<T> {
    Complete(T),
    Partial,
}

impl<T> Status<T> {
    pub const fn is_complete(&self) -> bool {
        matches!(self, Self::Complete(_))
    }

    pub const fn is_partial(&self) -> bool {
        matches!(self, Self::Partial)
    }
}

pub type Result<T> = std::result::Result<Status<T>, Error>;

#[derive(Copy, Clone, Eq, PartialEq)]
pub struct Header<'a> {
    pub name: &'a str,
    pub value: &'a [u8],
}

impl fmt::Debug for Header<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("Header");
        s.field("name", &self.name);
        match str::from_utf8(self.value) {
            Ok(v) => s.field("value", &v),
            Err(_) => s.field("value", &self.value),
        };
        s.finish()
    }
}

pub const EMPTY_HEADER: Header<'static> = Header {
    name: "",
    value: b"",
};

struct Bytes<'a> {
    slice: &'a [u8],
    start: usize,
    at: usize,
}

impl<'a> Bytes<'a> {
    const fn new(slice: &'a [u8]) -> Self {
        Self {
            slice,
            start: 0,
            at: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.slice.get(self.at).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.at += 1;
        Some(byte)
    }

    fn slice_skip(&mut self, skip: usize) -> &'a [u8] {
        assert!(
            self.at - self.start >= skip,
            "a slice skips only what it read"
        );
        let marked = &self.slice[self.start..self.at - skip];
        self.start = self.at;
        marked
    }

    fn skip_while(&mut self, pred: fn(u8) -> bool) {
        let rest = &self.slice[self.at..];
        self.at += rest.iter().position(|&b| !pred(b)).unwrap_or(rest.len());
    }
}

macro_rules! next {
    ($bytes:ident) => {
        match $bytes.next() {
            Some(byte) => byte,
            None => return Ok(Status::Partial),
        }
    };
}

macro_rules! expect {
    ($bytes:ident, $pattern:pat, $error:expr) => {
        match next!($bytes) {
            byte @ $pattern => byte,
            _ => return Err($error),
        }
    };
}

macro_rules! complete {
    ($status:expr) => {
        match $status? {
            Status::Complete(value) => value,
            Status::Partial => return Ok(Status::Partial),
        }
    };
}

pub struct Request<'headers, 'buf> {
    pub method: Option<&'buf str>,
    pub path: Option<&'buf str>,
    pub version: Option<u8>,
    pub headers: &'headers mut [Header<'buf>],
}

impl<'h, 'b> Request<'h, 'b> {
    pub const fn new(headers: &'h mut [Header<'b>]) -> Self {
        Self {
            method: None,
            path: None,
            version: None,
            headers,
        }
    }

    pub fn parse(&mut self, buffer: &'b [u8]) -> Result<usize> {
        let mut bytes = Bytes::new(buffer);
        complete!(skip_empty_lines(&mut bytes));
        self.method = Some(complete!(parse_method(&mut bytes)));
        self.path = Some(complete!(parse_uri(&mut bytes)));
        self.version = Some(complete!(parse_version(&mut bytes)));
        complete!(newline(&mut bytes, Error::NewLine));
        bytes.slice_skip(0);
        finish_headers(&mut bytes, &mut self.headers)
    }
}

pub struct Response<'headers, 'buf> {
    pub version: Option<u8>,
    pub code: Option<u16>,
    pub reason: Option<&'buf str>,
    pub headers: &'headers mut [Header<'buf>],
}

impl<'h, 'b> Response<'h, 'b> {
    pub const fn new(headers: &'h mut [Header<'b>]) -> Self {
        Self {
            version: None,
            code: None,
            reason: None,
            headers,
        }
    }

    pub fn parse(&mut self, buffer: &'b [u8]) -> Result<usize> {
        let mut bytes = Bytes::new(buffer);
        complete!(skip_empty_lines(&mut bytes));
        self.version = Some(complete!(parse_version(&mut bytes)));
        expect!(bytes, b' ', Error::Version);
        bytes.slice_skip(0);
        self.code = Some(complete!(parse_code(&mut bytes)));
        self.reason = Some(match next!(bytes) {
            b' ' => {
                bytes.slice_skip(0);
                complete!(parse_reason(&mut bytes))
            }
            b'\r' => {
                expect!(bytes, b'\n', Error::Status);
                bytes.slice_skip(0);
                ""
            }
            b'\n' => {
                bytes.slice_skip(0);
                ""
            }
            _ => return Err(Error::Status),
        });
        finish_headers(&mut bytes, &mut self.headers)
    }
}

fn finish_headers<'h, 'b>(bytes: &mut Bytes<'b>, slot: &mut &'h mut [Header<'b>]) -> Result<usize> {
    let line = bytes.at;
    let (count, length) = complete!(parse_headers(bytes, slot));
    let headers = std::mem::take(slot);
    *slot = &mut headers[..count];
    Ok(Status::Complete(line + length))
}

fn skip_empty_lines(bytes: &mut Bytes<'_>) -> Result<()> {
    loop {
        match bytes.peek() {
            Some(b'\r') => {
                bytes.next();
                expect!(bytes, b'\n', Error::NewLine);
            }
            Some(b'\n') => {
                bytes.next();
            }
            Some(_) => {
                bytes.slice_skip(0);
                return Ok(Status::Complete(()));
            }
            None => return Ok(Status::Partial),
        }
    }
}

fn newline(bytes: &mut Bytes<'_>, err: Error) -> Result<usize> {
    let skip = match next!(bytes) {
        b'\r' => {
            expect!(bytes, b'\n', err);
            2
        }
        b'\n' => 1,
        _ => return Err(err),
    };
    Ok(Status::Complete(skip))
}

fn parse_version(bytes: &mut Bytes<'_>) -> Result<u8> {
    for &expected in b"HTTP/1." {
        if next!(bytes) != expected {
            return Err(Error::Version);
        }
    }
    match next!(bytes) {
        b'0' => Ok(Status::Complete(0)),
        b'1' => Ok(Status::Complete(1)),
        _ => Err(Error::Version),
    }
}

fn token_str(token: &[u8]) -> &str {
    str::from_utf8(token).expect("a token is ASCII")
}

fn parse_method<'a>(bytes: &mut Bytes<'a>) -> Result<&'a str> {
    let start = bytes.at;
    bytes.skip_while(is_token);
    if bytes.at == start || next!(bytes) != b' ' {
        return Err(Error::Token);
    }
    Ok(Status::Complete(token_str(bytes.slice_skip(1))))
}

fn parse_uri<'a>(bytes: &mut Bytes<'a>) -> Result<&'a str> {
    let start = bytes.at;
    bytes.skip_while(is_uri_byte);
    if bytes.at == start || next!(bytes) != b' ' {
        return Err(Error::Token);
    }
    str::from_utf8(bytes.slice_skip(1))
        .map(Status::Complete)
        .map_err(|_| Error::Token)
}

fn parse_code(bytes: &mut Bytes<'_>) -> Result<u16> {
    let mut code = 0;
    for _ in 0..3 {
        let digit = expect!(bytes, b'0'..=b'9', Error::Status);
        code = code * 10 + u16::from(digit - b'0');
    }
    Ok(Status::Complete(code))
}

fn parse_reason<'a>(bytes: &mut Bytes<'a>) -> Result<&'a str> {
    let mut seen_obs_text = false;
    loop {
        let skip = match next!(bytes) {
            b'\r' => {
                expect!(bytes, b'\n', Error::Status);
                2
            }
            b'\n' => 1,
            b'\t' | b' ' | 0x21..=0x7e => continue,
            0x80..=0xff => {
                seen_obs_text = true;
                continue;
            }
            _ => return Err(Error::Status),
        };
        let reason = bytes.slice_skip(skip);
        return Ok(Status::Complete(if seen_obs_text {
            ""
        } else {
            token_str(reason)
        }));
    }
}

fn parse_headers<'a>(bytes: &mut Bytes<'a>, headers: &mut [Header<'a>]) -> Result<(usize, usize)> {
    let start = bytes.at;
    let mut count = 0;
    loop {
        let byte = next!(bytes);
        if byte == b'\r' {
            expect!(bytes, b'\n', Error::NewLine);
            return Ok(Status::Complete((count, bytes.at - start)));
        }
        if byte == b'\n' {
            return Ok(Status::Complete((count, bytes.at - start)));
        }
        if !is_token(byte) {
            return Err(Error::HeaderName);
        }
        bytes.skip_while(is_token);
        if next!(bytes) != b':' {
            return Err(Error::HeaderName);
        }
        let name = token_str(bytes.slice_skip(1));
        let value = complete!(parse_header_value(bytes));
        let slot = headers.get_mut(count).ok_or(Error::TooManyHeaders)?;
        let visible = value
            .iter()
            .rposition(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
            .map_or(value, |last| &value[..=last]);
        *slot = Header {
            name,
            value: visible,
        };
        count += 1;
    }
}

fn parse_header_value<'a>(bytes: &mut Bytes<'a>) -> Result<&'a [u8]> {
    loop {
        match next!(bytes) {
            b' ' | b'\t' => {
                bytes.slice_skip(0);
            }
            b if is_header_value_byte(b) => break,
            b'\r' => {
                expect!(bytes, b'\n', Error::HeaderValue);
                return Ok(Status::Complete(&bytes.slice_skip(0)[..0]));
            }
            b'\n' => return Ok(Status::Complete(&bytes.slice_skip(0)[..0])),
            _ => return Err(Error::HeaderValue),
        }
    }
    bytes.skip_while(is_header_value_byte);
    let skip = complete!(newline(bytes, Error::HeaderValue));
    Ok(Status::Complete(bytes.slice_skip(skip)))
}
