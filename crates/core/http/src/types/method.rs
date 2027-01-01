use std::{cmp::Ordering, fmt, sync::Arc};

use super::{impl_simple_error, impl_str_eq, impl_try_from_bytes, is_token};

#[derive(Clone, PartialEq, Eq, Hash)]
enum Repr {
    Static(&'static str),
    Extension(Arc<str>),
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Method(Repr);

pub struct InvalidMethod {
    _private: (),
}

const STANDARD: &[&str] = &[
    "OPTIONS", "GET", "POST", "PUT", "DELETE", "HEAD", "TRACE", "CONNECT", "PATCH",
];

impl Method {
    pub const GET: Self = Self(Repr::Static("GET"));
    pub const POST: Self = Self(Repr::Static("POST"));
    pub const PUT: Self = Self(Repr::Static("PUT"));
    pub const DELETE: Self = Self(Repr::Static("DELETE"));
    pub const HEAD: Self = Self(Repr::Static("HEAD"));
    pub const OPTIONS: Self = Self(Repr::Static("OPTIONS"));
    pub const CONNECT: Self = Self(Repr::Static("CONNECT"));
    pub const PATCH: Self = Self(Repr::Static("PATCH"));
    pub const TRACE: Self = Self(Repr::Static("TRACE"));

    pub fn from_bytes(source: &[u8]) -> Result<Self, InvalidMethod> {
        if let Some(&standard) = STANDARD.iter().find(|s| s.as_bytes() == source) {
            return Ok(Self(Repr::Static(standard)));
        }
        if source.is_empty() || !source.iter().copied().all(is_token) {
            return Err(InvalidMethod { _private: () });
        }
        let text = std::str::from_utf8(source).map_err(|_| InvalidMethod { _private: () })?;
        Ok(Self(Repr::Extension(Arc::from(text))))
    }

    pub fn is_safe(&self) -> bool {
        matches!(self.0, Repr::Static("GET" | "HEAD" | "OPTIONS" | "TRACE"))
    }

    pub fn is_idempotent(&self) -> bool {
        self.is_safe() || matches!(self.0, Repr::Static("PUT" | "DELETE"))
    }

    pub fn as_str(&self) -> &str {
        match &self.0 {
            Repr::Static(name) => name,
            Repr::Extension(name) => name,
        }
    }
}

impl AsRef<str> for Method {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Ord for Method {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl PartialOrd for Method {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl_str_eq!(Method, |self, other| self.as_str() == other);

impl fmt::Debug for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Default for Method {
    fn default() -> Self {
        Self::GET
    }
}

impl From<&Self> for Method {
    fn from(source: &Self) -> Self {
        source.clone()
    }
}

impl_try_from_bytes!(Method, InvalidMethod, Method::from_bytes;
    &[u8] => |s| s,
    &str => |s| s.as_bytes(),
);

impl_simple_error!(InvalidMethod, "invalid HTTP method");
