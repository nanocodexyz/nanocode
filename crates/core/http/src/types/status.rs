use std::fmt;

use super::{impl_simple_error, impl_try_from_bytes};

const CODE_MIN: u16 = 100;
const CODE_MAX: u16 = 999;
const CODE_COUNT: usize = (CODE_MAX - CODE_MIN + 1) as usize;

static CODE_TEXTS: [[u8; 3]; CODE_COUNT] = {
    let mut table = [[0; 3]; CODE_COUNT];
    let mut at = 0;
    while at < CODE_COUNT {
        let code = at as u16 + CODE_MIN;
        table[at] = [
            b'0' + (code / 100) as u8,
            b'0' + (code / 10 % 10) as u8,
            b'0' + (code % 10) as u8,
        ];
        at += 1;
    }
    table
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StatusCode(u16);

pub struct InvalidStatusCode {
    _private: (),
}

macro_rules! status_codes {
    ($($code:literal, $name:ident, $reason:literal;)+) => {
        impl StatusCode {
            $(pub const $name: Self = Self($code);)+
        }
        const fn canonical_reason(code: u16) -> Option<&'static str> {
            match code {
                $($code => Some($reason),)+
                _ => None,
            }
        }
    };
}

status_codes! {
    100, CONTINUE, "Continue";
    101, SWITCHING_PROTOCOLS, "Switching Protocols";
    102, PROCESSING, "Processing";
    103, EARLY_HINTS, "Early Hints";
    200, OK, "OK";
    201, CREATED, "Created";
    202, ACCEPTED, "Accepted";
    203, NON_AUTHORITATIVE_INFORMATION, "Non Authoritative Information";
    204, NO_CONTENT, "No Content";
    205, RESET_CONTENT, "Reset Content";
    206, PARTIAL_CONTENT, "Partial Content";
    207, MULTI_STATUS, "Multi-Status";
    208, ALREADY_REPORTED, "Already Reported";
    226, IM_USED, "IM Used";
    300, MULTIPLE_CHOICES, "Multiple Choices";
    301, MOVED_PERMANENTLY, "Moved Permanently";
    302, FOUND, "Found";
    303, SEE_OTHER, "See Other";
    304, NOT_MODIFIED, "Not Modified";
    305, USE_PROXY, "Use Proxy";
    307, TEMPORARY_REDIRECT, "Temporary Redirect";
    308, PERMANENT_REDIRECT, "Permanent Redirect";
    400, BAD_REQUEST, "Bad Request";
    401, UNAUTHORIZED, "Unauthorized";
    402, PAYMENT_REQUIRED, "Payment Required";
    403, FORBIDDEN, "Forbidden";
    404, NOT_FOUND, "Not Found";
    405, METHOD_NOT_ALLOWED, "Method Not Allowed";
    406, NOT_ACCEPTABLE, "Not Acceptable";
    407, PROXY_AUTHENTICATION_REQUIRED, "Proxy Authentication Required";
    408, REQUEST_TIMEOUT, "Request Timeout";
    409, CONFLICT, "Conflict";
    410, GONE, "Gone";
    411, LENGTH_REQUIRED, "Length Required";
    412, PRECONDITION_FAILED, "Precondition Failed";
    413, PAYLOAD_TOO_LARGE, "Payload Too Large";
    414, URI_TOO_LONG, "URI Too Long";
    415, UNSUPPORTED_MEDIA_TYPE, "Unsupported Media Type";
    416, RANGE_NOT_SATISFIABLE, "Range Not Satisfiable";
    417, EXPECTATION_FAILED, "Expectation Failed";
    418, IM_A_TEAPOT, "I'm a teapot";
    421, MISDIRECTED_REQUEST, "Misdirected Request";
    422, UNPROCESSABLE_ENTITY, "Unprocessable Entity";
    423, LOCKED, "Locked";
    424, FAILED_DEPENDENCY, "Failed Dependency";
    425, TOO_EARLY, "Too Early";
    426, UPGRADE_REQUIRED, "Upgrade Required";
    428, PRECONDITION_REQUIRED, "Precondition Required";
    429, TOO_MANY_REQUESTS, "Too Many Requests";
    431, REQUEST_HEADER_FIELDS_TOO_LARGE, "Request Header Fields Too Large";
    451, UNAVAILABLE_FOR_LEGAL_REASONS, "Unavailable For Legal Reasons";
    500, INTERNAL_SERVER_ERROR, "Internal Server Error";
    501, NOT_IMPLEMENTED, "Not Implemented";
    502, BAD_GATEWAY, "Bad Gateway";
    503, SERVICE_UNAVAILABLE, "Service Unavailable";
    504, GATEWAY_TIMEOUT, "Gateway Timeout";
    505, HTTP_VERSION_NOT_SUPPORTED, "HTTP Version Not Supported";
    506, VARIANT_ALSO_NEGOTIATES, "Variant Also Negotiates";
    507, INSUFFICIENT_STORAGE, "Insufficient Storage";
    508, LOOP_DETECTED, "Loop Detected";
    510, NOT_EXTENDED, "Not Extended";
    511, NETWORK_AUTHENTICATION_REQUIRED, "Network Authentication Required";
}

impl StatusCode {
    pub const fn from_u16(source: u16) -> Result<Self, InvalidStatusCode> {
        if source >= CODE_MIN && source <= CODE_MAX {
            Ok(Self(source))
        } else {
            Err(InvalidStatusCode { _private: () })
        }
    }

    pub fn from_bytes(source: &[u8]) -> Result<Self, InvalidStatusCode> {
        if source.len() != 3 || !source.iter().all(u8::is_ascii_digit) || source[0] == b'0' {
            return Err(InvalidStatusCode { _private: () });
        }
        let code = source
            .iter()
            .fold(0, |acc, d| acc * 10 + u16::from(d - b'0'));
        Ok(Self(code))
    }

    pub const fn as_u16(&self) -> u16 {
        self.0
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&CODE_TEXTS[usize::from(self.0 - CODE_MIN)])
            .expect("status code digits are ASCII")
    }

    pub const fn canonical_reason(&self) -> Option<&'static str> {
        canonical_reason(self.0)
    }

    pub const fn is_informational(&self) -> bool {
        matches!(self.0, 100..200)
    }

    pub const fn is_success(&self) -> bool {
        matches!(self.0, 200..300)
    }

    pub const fn is_redirection(&self) -> bool {
        matches!(self.0, 300..400)
    }

    pub const fn is_client_error(&self) -> bool {
        matches!(self.0, 400..500)
    }

    pub const fn is_server_error(&self) -> bool {
        matches!(self.0, 500..600)
    }
}

impl fmt::Debug for StatusCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl fmt::Display for StatusCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}",
            self.0,
            self.canonical_reason().unwrap_or("<unknown status code>")
        )
    }
}

impl Default for StatusCode {
    fn default() -> Self {
        Self::OK
    }
}

impl PartialEq<u16> for StatusCode {
    fn eq(&self, other: &u16) -> bool {
        self.0 == *other
    }
}

impl PartialEq<StatusCode> for u16 {
    fn eq(&self, other: &StatusCode) -> bool {
        *self == other.0
    }
}

impl From<StatusCode> for u16 {
    fn from(status: StatusCode) -> Self {
        status.0
    }
}

impl From<&Self> for StatusCode {
    fn from(source: &Self) -> Self {
        *source
    }
}

impl TryFrom<u16> for StatusCode {
    type Error = InvalidStatusCode;

    fn try_from(source: u16) -> Result<Self, Self::Error> {
        Self::from_u16(source)
    }
}

impl_try_from_bytes!(StatusCode, InvalidStatusCode, StatusCode::from_bytes;
    &[u8] => |s| s,
    &str => |s| s.as_bytes(),
);

impl_simple_error!(InvalidStatusCode, "invalid status code");
