pub mod header;
pub mod method;
pub mod status;
pub mod uri;

mod message;

pub use header::{HeaderMap, HeaderName, HeaderValue};
pub use message::{Error, Request, Response, Result, Version, request, response};
pub use method::Method;
pub use status::StatusCode;
pub use uri::Uri;

pub(crate) const fn is_token(byte: u8) -> bool {
    matches!(
        byte,
        b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'!'
            | b'#'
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

macro_rules! impl_simple_error {
    ($ty:ident, $msg:literal) => {
        impl std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($ty)).finish()
            }
        }
        impl std::fmt::Display for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str($msg)
            }
        }
        impl std::error::Error for $ty {}
    };
}
pub(crate) use impl_simple_error;

macro_rules! impl_try_from_bytes {
    ($ty:ident, $err:ident, $parse:path; $($src:ty => |$v:ident| $bytes:expr),+ $(,)?) => {
        $(impl TryFrom<$src> for $ty {
            type Error = $err;
            fn try_from($v: $src) -> std::result::Result<Self, $err> {
                $parse($bytes)
            }
        })+
        impl std::str::FromStr for $ty {
            type Err = $err;
            fn from_str(s: &str) -> std::result::Result<Self, $err> {
                $parse(s.as_bytes())
            }
        }
    };
}
pub(crate) use impl_try_from_bytes;

macro_rules! impl_str_eq {
    ($ty:ident, |$self:ident, $other:ident| $eq:expr) => {
        impl PartialEq<&Self> for $ty {
            fn eq(&self, other: &&Self) -> bool {
                self == *other
            }
        }
        impl PartialEq<$ty> for &$ty {
            fn eq(&self, other: &$ty) -> bool {
                *self == other
            }
        }
        impl PartialEq<str> for $ty {
            fn eq(&$self, $other: &str) -> bool {
                $eq
            }
        }
        impl PartialEq<$ty> for str {
            fn eq(&self, other: &$ty) -> bool {
                other == self
            }
        }
        impl PartialEq<&str> for $ty {
            fn eq(&self, other: &&str) -> bool {
                self == *other
            }
        }
        impl PartialEq<$ty> for &str {
            fn eq(&self, other: &$ty) -> bool {
                other == *self
            }
        }
    };
}
pub(crate) use impl_str_eq;
