use std::{borrow::Cow, error::Error, fmt, hash, str};

use super::impl_try_from_bytes;

const LENGTH_MAX: usize = (u16::MAX - 1) as usize;
const SCHEME_LENGTH_MAX: usize = 64;
const NO_QUERY: u16 = u16::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidUri(&'static str);

impl fmt::Display for InvalidUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Error for InvalidUri {}

const fn uri_char(byte: u8) -> u8 {
    match byte {
        b'!'
        | b'#'
        | b'$'
        | b'&'..=b';'
        | b'='
        | b'?'..=b'['
        | b']'
        | b'_'
        | b'a'..=b'z'
        | b'~' => byte,
        _ => 0,
    }
}

fn hash_ignore_ascii_case<H: hash::Hasher>(text: &str, state: &mut H) {
    hash::Hash::hash(&text.len(), state);
    for byte in text.bytes() {
        state.write_u8(byte.to_ascii_lowercase());
    }
}

fn ascii(source: &[u8]) -> Box<str> {
    Box::from(str::from_utf8(source).expect("a validated URI part is ASCII"))
}

#[derive(Clone)]
pub struct Scheme(Cow<'static, str>);

impl Scheme {
    pub const HTTP: Self = Self(Cow::Borrowed("http"));
    pub const HTTPS: Self = Self(Cow::Borrowed("https"));

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl AsRef<str> for Scheme {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for Scheme {
    fn eq(&self, other: &Self) -> bool {
        self.as_str().eq_ignore_ascii_case(other.as_str())
    }
}
impl Eq for Scheme {}

impl PartialEq<str> for Scheme {
    fn eq(&self, other: &str) -> bool {
        self.as_str().eq_ignore_ascii_case(other)
    }
}

impl hash::Hash for Scheme {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        hash_ignore_ascii_case(self.as_str(), state);
    }
}

fn scheme_prefix(source: &[u8]) -> Result<(Option<Scheme>, &[u8]), InvalidUri> {
    if source.len() >= 7 && source[..7].eq_ignore_ascii_case(b"http://") {
        return Ok((Some(Scheme::HTTP), &source[7..]));
    }
    if source.len() >= 8 && source[..8].eq_ignore_ascii_case(b"https://") {
        return Ok((Some(Scheme::HTTPS), &source[8..]));
    }
    if source.len() > 3 {
        for (at, &byte) in source.iter().enumerate() {
            if byte == b':' {
                if source.get(at + 1..at + 3) != Some(b"//") {
                    break;
                }
                if at > SCHEME_LENGTH_MAX {
                    return Err(InvalidUri("scheme too long"));
                }
                return Ok((
                    Some(Scheme(Cow::Owned(ascii(&source[..at]).into()))),
                    &source[at + 3..],
                ));
            }
            if !matches!(byte, b'+' | b'-' | b'.' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'~')
            {
                break;
            }
        }
    }
    Ok((None, source))
}

#[derive(Clone)]
pub struct Authority {
    data: Box<str>,
}

fn authority_end(source: &[u8]) -> Result<usize, InvalidUri> {
    if source.is_empty() {
        return Err(InvalidUri("empty string"));
    }
    let (mut colons, mut open, mut closed, mut percent) = (0u32, false, false, false);
    let (mut end, mut at_sign) = (source.len(), source.len());
    for (at, &byte) in source.iter().enumerate() {
        match uri_char(byte) {
            b'/' | b'?' | b'#' => {
                end = at;
                break;
            }
            0 if byte == b'%' => percent = true,
            0 => return Err(InvalidUri("invalid uri character")),
            b':' if colons < 8 => colons += 1,
            b'[' if !percent && !open => open = true,
            b']' if open && !closed => {
                closed = true;
                colons = 0;
                percent = false;
            }
            b'@' => {
                at_sign = at;
                colons = 0;
                percent = false;
            }
            b':' | b'[' | b']' => return Err(InvalidUri("invalid authority")),
            _ => {}
        }
    }
    if open != closed || colons > 1 || (end > 0 && at_sign == end - 1) || percent {
        return Err(InvalidUri("invalid authority"));
    }
    Ok(end)
}

impl Authority {
    fn parse(source: &[u8]) -> Result<Self, InvalidUri> {
        if authority_end(source)? != source.len() {
            return Err(InvalidUri("invalid uri character"));
        }
        Ok(Self {
            data: ascii(source),
        })
    }

    pub fn from_static(source: &'static str) -> Self {
        source.parse().expect("static str is not valid authority")
    }

    pub fn host(&self) -> &str {
        let host_port = self
            .data
            .rsplit('@')
            .next()
            .expect("rsplit yields at least one part");
        if host_port.starts_with('[') {
            &host_port[..=host_port
                .find(']')
                .expect("a parsed authority closes its bracket")]
        } else {
            host_port
                .split(':')
                .next()
                .expect("split yields at least one part")
        }
    }

    pub fn port(&self) -> Option<Port<&str>> {
        Port::parse(&self.data[self.data.rfind(':')? + 1..]).ok()
    }

    pub fn port_u16(&self) -> Option<u16> {
        self.port().map(|p| p.as_u16())
    }

    pub fn as_str(&self) -> &str {
        &self.data
    }
}

impl_try_from_bytes!(Authority, InvalidUri, Authority::parse;
    &[u8] => |s| s,
    &str => |s| s.as_bytes(),
);

impl AsRef<str> for Authority {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for Authority {
    fn eq(&self, other: &Self) -> bool {
        self.data.eq_ignore_ascii_case(&other.data)
    }
}
impl Eq for Authority {}

impl PartialEq<str> for Authority {
    fn eq(&self, other: &str) -> bool {
        self.data.eq_ignore_ascii_case(other)
    }
}

impl PartialEq<&str> for Authority {
    fn eq(&self, other: &&str) -> bool {
        self.data.eq_ignore_ascii_case(other)
    }
}

impl hash::Hash for Authority {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        hash_ignore_ascii_case(&self.data, state);
    }
}

impl fmt::Debug for Authority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for Authority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub struct Port<T> {
    port: u16,
    repr: T,
}

impl<T: AsRef<str>> Port<T> {
    fn parse(repr: T) -> Result<Self, InvalidUri> {
        repr.as_ref()
            .parse::<u16>()
            .map(|port| Self { port, repr })
            .map_err(|_| InvalidUri("invalid port"))
    }

    pub fn as_str(&self) -> &str {
        self.repr.as_ref()
    }
}

impl<T> Port<T> {
    pub const fn as_u16(&self) -> u16 {
        self.port
    }
}

impl<T> fmt::Debug for Port<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Port").field(&self.port).finish()
    }
}

impl<T> fmt::Display for Port<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.port, f)
    }
}

impl<T> PartialEq<u16> for Port<T> {
    fn eq(&self, other: &u16) -> bool {
        self.port == *other
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PathAndQuery {
    data: Box<str>,
    query: u16,
}

fn scan_path_and_query(source: &[u8]) -> Result<(u16, Option<usize>), InvalidUri> {
    if source.is_empty() {
        return Err(InvalidUri("empty string"));
    }
    if source == b"*" {
        return Ok((NO_QUERY, None));
    }
    if !matches!(source[0], b'/' | b'?' | b'#') {
        return Err(InvalidUri("path does not start with slash"));
    }
    let mut query = NO_QUERY;
    for (at, &byte) in source.iter().enumerate() {
        if byte == b'#' {
            return Ok((query, Some(at)));
        }
        if query == NO_QUERY {
            if byte == b'?' {
                query = u16::try_from(at).expect("a URI is shorter than u16::MAX");
            } else if !matches!(
                byte,
                0x21 | 0x24..=0x3B | 0x3D | 0x40..=0x5F | 0x61..=0x7A | 0x7C | 0x7E
                | 0x80..=0xFF | b'"' | b'{' | b'}'
            ) {
                return Err(InvalidUri("invalid uri character"));
            }
        } else if !matches!(byte, 0x21 | 0x24..=0x3B | 0x3D | 0x3F..=0x7E | 0x80..=0xFF) {
            return Err(InvalidUri("invalid uri character"));
        }
    }
    Ok((query, None))
}

impl PathAndQuery {
    fn parse(source: &[u8]) -> Result<Self, InvalidUri> {
        let (query, fragment) = scan_path_and_query(source)?;
        let data = str::from_utf8(&source[..fragment.unwrap_or(source.len())])
            .map_err(|_| InvalidUri("invalid uri character"))?;
        Ok(Self {
            data: Box::from(data),
            query,
        })
    }

    fn fixed(path: &str) -> Self {
        Self {
            data: Box::from(path),
            query: NO_QUERY,
        }
    }

    pub fn from_static(source: &'static str) -> Self {
        source.parse().expect("static str is not valid path")
    }

    pub fn path(&self) -> &str {
        let path = if self.query == NO_QUERY {
            &self.data[..]
        } else {
            &self.data[..usize::from(self.query)]
        };
        if path.is_empty() { "/" } else { path }
    }

    pub fn query(&self) -> Option<&str> {
        (self.query != NO_QUERY).then(|| &self.data[usize::from(self.query) + 1..])
    }

    pub fn as_str(&self) -> &str {
        if self.data.is_empty() {
            "/"
        } else {
            &self.data
        }
    }
}

impl_try_from_bytes!(PathAndQuery, InvalidUri, PathAndQuery::parse;
    &[u8] => |s| s,
    &str => |s| s.as_bytes(),
);

impl fmt::Debug for PathAndQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for PathAndQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.data.as_bytes().first() {
            None => f.write_str("/"),
            Some(b'/' | b'*') => f.write_str(&self.data),
            Some(_) => write!(f, "/{}", self.data),
        }
    }
}

impl PartialEq<str> for PathAndQuery {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for PathAndQuery {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

#[derive(Clone)]
pub struct Uri {
    scheme: Option<Scheme>,
    authority: Authority,
    path_and_query: PathAndQuery,
}

impl Uri {
    pub fn from_static(source: &'static str) -> Self {
        Self::parse(source.as_bytes())
            .unwrap_or_else(|e| panic!("static str is not valid URI: {e}"))
    }

    fn parse(source: &[u8]) -> Result<Self, InvalidUri> {
        if source.len() > LENGTH_MAX {
            return Err(InvalidUri("uri too long"));
        }
        match source {
            [] => return Err(InvalidUri("empty string")),
            [b'/', ..] | [b'*'] => return Ok(Self::from(PathAndQuery::parse(source)?)),
            [_] => return Ok(Self::from(Authority::parse(source)?)),
            _ => {}
        }
        let (scheme, rest) = scheme_prefix(source)?;
        let end = authority_end(rest)?;
        if scheme.is_none() {
            if end != rest.len() {
                return Err(InvalidUri("invalid format"));
            }
            return Ok(Self::from(Authority { data: ascii(rest) }));
        }
        if end == 0 {
            return Err(InvalidUri("invalid format"));
        }
        let path_and_query = if end == rest.len() {
            PathAndQuery::fixed("/")
        } else {
            PathAndQuery::parse(&rest[end..])?
        };
        Ok(Self {
            scheme,
            authority: Authority {
                data: ascii(&rest[..end]),
            },
            path_and_query,
        })
    }

    pub fn path_and_query(&self) -> Option<&PathAndQuery> {
        (self.scheme.is_some() || self.authority.data.is_empty()).then_some(&self.path_and_query)
    }

    pub fn path(&self) -> &str {
        if self.path_and_query.data.is_empty() && self.scheme.is_none() {
            ""
        } else {
            self.path_and_query.path()
        }
    }

    pub const fn scheme(&self) -> Option<&Scheme> {
        self.scheme.as_ref()
    }

    pub fn scheme_str(&self) -> Option<&str> {
        self.scheme.as_ref().map(Scheme::as_str)
    }

    pub fn authority(&self) -> Option<&Authority> {
        (!self.authority.data.is_empty()).then_some(&self.authority)
    }

    pub fn host(&self) -> Option<&str> {
        self.authority().map(Authority::host)
    }

    pub fn port(&self) -> Option<Port<&str>> {
        self.authority().and_then(Authority::port)
    }

    pub fn port_u16(&self) -> Option<u16> {
        self.port().map(|p| p.as_u16())
    }

    pub fn query(&self) -> Option<&str> {
        self.path_and_query.query()
    }
}

impl Default for Uri {
    fn default() -> Self {
        Self::from(PathAndQuery::fixed("/"))
    }
}

impl_try_from_bytes!(Uri, InvalidUri, Uri::parse;
    &[u8] => |s| s,
    &str => |s| s.as_bytes(),
    &String => |s| s.as_bytes(),
    String => |s| s.as_bytes(),
    Vec<u8> => |s| &s,
);

impl From<Authority> for Uri {
    fn from(authority: Authority) -> Self {
        Self {
            scheme: None,
            authority,
            path_and_query: PathAndQuery::fixed(""),
        }
    }
}

impl From<PathAndQuery> for Uri {
    fn from(path_and_query: PathAndQuery) -> Self {
        Self {
            scheme: None,
            authority: Authority {
                data: Box::default(),
            },
            path_and_query,
        }
    }
}

impl PartialEq for Uri {
    fn eq(&self, other: &Self) -> bool {
        self.scheme() == other.scheme()
            && self.authority() == other.authority()
            && self.path() == other.path()
            && self.query() == other.query()
    }
}
impl Eq for Uri {}

impl hash::Hash for Uri {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        if let Some(scheme) = &self.scheme {
            scheme.hash(state);
            state.write_u8(0xff);
        }
        if let Some(authority) = self.authority() {
            authority.hash(state);
        }
        hash::Hash::hash_slice(self.path().as_bytes(), state);
        if let Some(query) = self.query() {
            b'?'.hash(state);
            hash::Hash::hash_slice(query.as_bytes(), state);
        }
    }
}

impl fmt::Display for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(scheme) = self.scheme() {
            write!(f, "{scheme}://")?;
        }
        if let Some(authority) = self.authority() {
            write!(f, "{authority}")?;
        }
        f.write_str(self.path())?;
        if let Some(query) = self.query() {
            write!(f, "?{query}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
