use std::{
    borrow::{Borrow, Cow},
    cmp::Ordering,
    error::Error,
    fmt, hash, iter,
    ops::Index,
    slice, str, vec,
};

use nanocode_bytes::Bytes;

use super::{impl_simple_error, impl_str_eq, impl_try_from_bytes, is_token};

const NAME_LENGTH_MAX: usize = (1 << 16) - 1;

macro_rules! standard_headers {
    ($($name:ident => $text:literal),+ $(,)?) => {
        $(pub const $name: HeaderName = HeaderName(Cow::Borrowed($text));)+
        const STANDARD: &[&str] = &[$($text),+];
    };
}

standard_headers! {
    ACCEPT => "accept",
    ACCEPT_CHARSET => "accept-charset",
    ACCEPT_ENCODING => "accept-encoding",
    ACCEPT_LANGUAGE => "accept-language",
    ACCEPT_RANGES => "accept-ranges",
    ACCESS_CONTROL_ALLOW_CREDENTIALS => "access-control-allow-credentials",
    ACCESS_CONTROL_ALLOW_HEADERS => "access-control-allow-headers",
    ACCESS_CONTROL_ALLOW_METHODS => "access-control-allow-methods",
    ACCESS_CONTROL_ALLOW_ORIGIN => "access-control-allow-origin",
    ACCESS_CONTROL_EXPOSE_HEADERS => "access-control-expose-headers",
    ACCESS_CONTROL_MAX_AGE => "access-control-max-age",
    ACCESS_CONTROL_REQUEST_HEADERS => "access-control-request-headers",
    ACCESS_CONTROL_REQUEST_METHOD => "access-control-request-method",
    AGE => "age",
    ALLOW => "allow",
    ALT_SVC => "alt-svc",
    AUTHORIZATION => "authorization",
    CACHE_CONTROL => "cache-control",
    CACHE_STATUS => "cache-status",
    CDN_CACHE_CONTROL => "cdn-cache-control",
    CONNECTION => "connection",
    CONTENT_DISPOSITION => "content-disposition",
    CONTENT_ENCODING => "content-encoding",
    CONTENT_LANGUAGE => "content-language",
    CONTENT_LENGTH => "content-length",
    CONTENT_LOCATION => "content-location",
    CONTENT_RANGE => "content-range",
    CONTENT_SECURITY_POLICY => "content-security-policy",
    CONTENT_SECURITY_POLICY_REPORT_ONLY => "content-security-policy-report-only",
    CONTENT_TYPE => "content-type",
    COOKIE => "cookie",
    DNT => "dnt",
    DATE => "date",
    ETAG => "etag",
    EXPECT => "expect",
    EXPIRES => "expires",
    FORWARDED => "forwarded",
    FROM => "from",
    HOST => "host",
    IF_MATCH => "if-match",
    IF_MODIFIED_SINCE => "if-modified-since",
    IF_NONE_MATCH => "if-none-match",
    IF_RANGE => "if-range",
    IF_UNMODIFIED_SINCE => "if-unmodified-since",
    LAST_MODIFIED => "last-modified",
    LINK => "link",
    LOCATION => "location",
    MAX_FORWARDS => "max-forwards",
    ORIGIN => "origin",
    PRAGMA => "pragma",
    PROXY_AUTHENTICATE => "proxy-authenticate",
    PROXY_AUTHORIZATION => "proxy-authorization",
    PUBLIC_KEY_PINS => "public-key-pins",
    PUBLIC_KEY_PINS_REPORT_ONLY => "public-key-pins-report-only",
    RANGE => "range",
    REFERER => "referer",
    REFERRER_POLICY => "referrer-policy",
    REFRESH => "refresh",
    RETRY_AFTER => "retry-after",
    SEC_WEBSOCKET_ACCEPT => "sec-websocket-accept",
    SEC_WEBSOCKET_EXTENSIONS => "sec-websocket-extensions",
    SEC_WEBSOCKET_KEY => "sec-websocket-key",
    SEC_WEBSOCKET_PROTOCOL => "sec-websocket-protocol",
    SEC_WEBSOCKET_VERSION => "sec-websocket-version",
    SERVER => "server",
    SET_COOKIE => "set-cookie",
    STRICT_TRANSPORT_SECURITY => "strict-transport-security",
    TE => "te",
    TRAILER => "trailer",
    TRANSFER_ENCODING => "transfer-encoding",
    USER_AGENT => "user-agent",
    UPGRADE => "upgrade",
    UPGRADE_INSECURE_REQUESTS => "upgrade-insecure-requests",
    VARY => "vary",
    VIA => "via",
    WARNING => "warning",
    WWW_AUTHENTICATE => "www-authenticate",
    X_CONTENT_TYPE_OPTIONS => "x-content-type-options",
    X_DNS_PREFETCH_CONTROL => "x-dns-prefetch-control",
    X_FRAME_OPTIONS => "x-frame-options",
    X_XSS_PROTECTION => "x-xss-protection",
}

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HeaderName(Cow<'static, str>);

pub struct InvalidHeaderName {
    _private: (),
}

const fn lower_token(byte: u8) -> u8 {
    if byte.is_ascii_uppercase() {
        byte + (b'a' - b'A')
    } else if is_token(byte) {
        byte
    } else {
        0
    }
}

const fn lower_token_or_quote(byte: u8) -> u8 {
    match byte {
        b'"' => byte,
        b'A'..=b'Z' => 0,
        _ => lower_token(byte),
    }
}

impl HeaderName {
    pub fn from_bytes(source: &[u8]) -> Result<Self, InvalidHeaderName> {
        Self::mapped(source, lower_token)
    }

    pub fn from_lowercase(source: &[u8]) -> Result<Self, InvalidHeaderName> {
        Self::mapped(source, lower_token_or_quote)
    }

    fn mapped(source: &[u8], map: fn(u8) -> u8) -> Result<Self, InvalidHeaderName> {
        if source.is_empty() || source.len() > NAME_LENGTH_MAX {
            return Err(InvalidHeaderName { _private: () });
        }
        let lowered = source
            .iter()
            .map(|&b| Some(map(b)).filter(|&m| m != 0))
            .collect::<Option<Vec<u8>>>()
            .ok_or(InvalidHeaderName { _private: () })?;
        if let Some(&standard) = STANDARD.iter().find(|s| s.as_bytes() == lowered) {
            return Ok(Self(Cow::Borrowed(standard)));
        }
        let name = String::from_utf8(lowered).map_err(|_| InvalidHeaderName { _private: () })?;
        Ok(Self(Cow::Owned(name)))
    }

    pub const fn from_static(source: &'static str) -> Self {
        let bytes = source.as_bytes();
        assert!(
            !bytes.is_empty() && bytes.len() <= NAME_LENGTH_MAX,
            "HeaderName::from_static with invalid bytes"
        );
        let mut at = 0;
        while at < bytes.len() {
            assert!(
                lower_token_or_quote(bytes[at]) != 0,
                "HeaderName::from_static with invalid bytes"
            );
            at += 1;
        }
        Self(Cow::Borrowed(source))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn matches_ignoring_case(&self, other: &[u8]) -> bool {
        let name = self.as_str().as_bytes();
        name.len() == other.len() && name.iter().zip(other).all(|(a, b)| *a == lower_token(*b))
    }
}

impl AsRef<str> for HeaderName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<[u8]> for HeaderName {
    fn as_ref(&self) -> &[u8] {
        self.as_str().as_bytes()
    }
}

impl Borrow<str> for HeaderName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for HeaderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for HeaderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}

impl From<&Self> for HeaderName {
    fn from(source: &Self) -> Self {
        source.clone()
    }
}

impl_try_from_bytes!(HeaderName, InvalidHeaderName, HeaderName::from_bytes;
    &str => |s| s.as_bytes(),
    &String => |s| s.as_bytes(),
    &[u8] => |s| s,
    String => |s| s.as_bytes(),
    Vec<u8> => |s| &s,
);

impl_str_eq!(HeaderName, |self, other| self
    .matches_ignoring_case(other.as_bytes()));
impl_simple_error!(InvalidHeaderName, "invalid HTTP header name");

#[derive(Clone)]
pub struct HeaderValue {
    bytes: Bytes,
    is_sensitive: bool,
}

pub struct InvalidHeaderValue {
    _private: (),
}

#[derive(Debug)]
pub struct ToStrError {
    _private: (),
}

const fn is_visible_ascii(byte: u8) -> bool {
    byte >= 32 && byte < 127 || byte == b'\t'
}

const fn is_valid_value(byte: u8) -> bool {
    byte >= 32 && byte != 127 || byte == b'\t'
}

impl HeaderValue {
    pub const fn from_static(source: &'static str) -> Self {
        let bytes = source.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            assert!(
                is_visible_ascii(bytes[at]),
                "HeaderValue::from_static with invalid bytes"
            );
            at += 1;
        }
        Self {
            bytes: Bytes::from_static(bytes),
            is_sensitive: false,
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(source: &str) -> Result<Self, InvalidHeaderValue> {
        Self::from_bytes(source.as_bytes())
    }

    pub fn from_name(name: HeaderName) -> Self {
        name.into()
    }

    pub fn from_bytes(source: &[u8]) -> Result<Self, InvalidHeaderValue> {
        if !source.iter().copied().all(is_valid_value) {
            return Err(InvalidHeaderValue { _private: () });
        }
        Ok(Self {
            bytes: Bytes::copy_from_slice(source),
            is_sensitive: false,
        })
    }

    pub fn from_maybe_shared<T: AsRef<[u8]>>(source: T) -> Result<Self, InvalidHeaderValue> {
        Self::from_bytes(source.as_ref())
    }

    pub fn to_str(&self) -> Result<&str, ToStrError> {
        let bytes = self.as_bytes();
        if !bytes.iter().copied().all(is_visible_ascii) {
            return Err(ToStrError { _private: () });
        }
        str::from_utf8(bytes).map_err(|_| ToStrError { _private: () })
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub const fn set_sensitive(&mut self, sensitive: bool) {
        self.is_sensitive = sensitive;
    }

    pub const fn is_sensitive(&self) -> bool {
        self.is_sensitive
    }
}

impl AsRef<[u8]> for HeaderValue {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl fmt::Debug for HeaderValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_sensitive {
            return f.write_str("Sensitive");
        }
        f.write_str("\"")?;
        for &byte in self.as_bytes() {
            if byte == b'"' {
                f.write_str("\\\"")?;
            } else if is_visible_ascii(byte) {
                write!(f, "{}", byte as char)?;
            } else {
                write!(f, "\\x{byte:x}")?;
            }
        }
        f.write_str("\"")
    }
}

impl From<HeaderName> for HeaderValue {
    fn from(name: HeaderName) -> Self {
        Self {
            bytes: Bytes::copy_from_slice(name.as_str().as_bytes()),
            is_sensitive: false,
        }
    }
}

macro_rules! from_integers {
    ($($integer:ty),*) => {$(
        impl From<$integer> for HeaderValue {
            fn from(number: $integer) -> Self {
                Self { bytes: Bytes::from(number.to_string()), is_sensitive: false }
            }
        }
    )*};
}
from_integers!(u16, i16, u32, i32, u64, i64, usize, isize);

impl From<&Self> for HeaderValue {
    fn from(source: &Self) -> Self {
        source.clone()
    }
}

impl_try_from_bytes!(HeaderValue, InvalidHeaderValue, HeaderValue::from_bytes;
    &str => |s| s.as_bytes(),
    &String => |s| s.as_bytes(),
    &[u8] => |s| s,
    String => |s| s.as_bytes(),
    Vec<u8> => |s| &s,
);

impl_simple_error!(InvalidHeaderValue, "failed to parse header value");

impl fmt::Display for ToStrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("failed to convert header to a str")
    }
}
impl Error for ToStrError {}

impl hash::Hash for HeaderValue {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.as_bytes().hash(state);
    }
}

impl PartialEq for HeaderValue {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}
impl Eq for HeaderValue {}

impl PartialOrd for HeaderValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeaderValue {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

macro_rules! compare_bytes {
    ($($other:ty => |$v:ident| $bytes:expr),* $(,)?) => {$(
        impl PartialEq<$other> for HeaderValue {
            fn eq(&self, $v: &$other) -> bool { self.as_bytes() == $bytes }
        }
        impl PartialEq<HeaderValue> for $other {
            fn eq(&self, other: &HeaderValue) -> bool { let $v = self; $bytes == other.as_bytes() }
        }
        impl PartialOrd<$other> for HeaderValue {
            fn partial_cmp(&self, $v: &$other) -> Option<Ordering> { self.as_bytes().partial_cmp($bytes) }
        }
        impl PartialOrd<HeaderValue> for $other {
            fn partial_cmp(&self, other: &HeaderValue) -> Option<Ordering> { let $v = self; $bytes.partial_cmp(other.as_bytes()) }
        }
    )*};
}

compare_bytes!(
    str => |v| v.as_bytes(),
    [u8] => |v| v,
    String => |v| v.as_bytes(),
);

impl PartialEq<HeaderValue> for &str {
    fn eq(&self, other: &HeaderValue) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialOrd<HeaderValue> for &str {
    fn partial_cmp(&self, other: &HeaderValue) -> Option<Ordering> {
        self.as_bytes().partial_cmp(other.as_bytes())
    }
}

impl PartialEq<HeaderValue> for &HeaderValue {
    fn eq(&self, other: &HeaderValue) -> bool {
        **self == *other
    }
}

impl<'a, T: ?Sized> PartialEq<&'a T> for HeaderValue
where
    Self: PartialEq<T>,
{
    fn eq(&self, other: &&'a T) -> bool {
        *self == **other
    }
}

#[derive(Clone)]
struct Bucket<T> {
    key: HeaderName,
    values: Vec<T>,
}

#[derive(Clone)]
pub struct HeaderMap<T = HeaderValue> {
    buckets: Vec<Bucket<T>>,
}

mod sealed {
    pub trait Sealed {}
}

pub trait AsHeaderName: sealed::Sealed {
    #[doc(hidden)]
    fn position<T>(&self, map: &HeaderMap<T>) -> Option<usize>;
}

pub trait IntoHeaderName: sealed::Sealed {
    #[doc(hidden)]
    fn into_name(self) -> HeaderName;
}

macro_rules! impl_as_header_name {
    ($($ty:ty => |$self:ident, $map:ident| $body:expr),+ $(,)?) => {
        $(
            impl sealed::Sealed for $ty {}
            impl AsHeaderName for $ty {
                fn position<T>(&$self, $map: &HeaderMap<T>) -> Option<usize> { $body }
            }
        )+
    };
}

impl_as_header_name!(
    HeaderName => |self, map| map.position_of(self),
    &HeaderName => |self, map| map.position_of(self),
    &str => |self, map| map.position_ignoring_case(self.as_bytes()),
    String => |self, map| map.position_ignoring_case(self.as_bytes()),
    &String => |self, map| map.position_ignoring_case(self.as_bytes()),
);

impl IntoHeaderName for HeaderName {
    fn into_name(self) -> HeaderName {
        self
    }
}

impl IntoHeaderName for &HeaderName {
    fn into_name(self) -> HeaderName {
        self.clone()
    }
}

impl IntoHeaderName for &'static str {
    fn into_name(self) -> HeaderName {
        HeaderName::from_bytes(self.as_bytes()).expect("static str is invalid name")
    }
}

impl<T> Default for HeaderMap<T> {
    fn default() -> Self {
        Self {
            buckets: Vec::new(),
        }
    }
}

impl HeaderMap {
    pub fn new() -> Self {
        Self::default()
    }
}

impl<T> HeaderMap<T> {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buckets: Vec::with_capacity(capacity),
        }
    }

    fn position_of(&self, key: &HeaderName) -> Option<usize> {
        self.buckets.iter().position(|b| b.key == *key)
    }

    fn position_ignoring_case(&self, key: &[u8]) -> Option<usize> {
        self.buckets
            .iter()
            .position(|b| b.key.matches_ignoring_case(key))
    }

    pub fn len(&self) -> usize {
        self.buckets.iter().map(|b| b.values.len()).sum()
    }

    pub const fn keys_len(&self) -> usize {
        self.buckets.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }

    pub fn clear(&mut self) {
        self.buckets.clear();
    }

    pub const fn capacity(&self) -> usize {
        self.buckets.capacity()
    }

    pub fn reserve(&mut self, additional: usize) {
        self.buckets.reserve(additional);
    }

    pub fn get<K: AsHeaderName>(&self, key: K) -> Option<&T> {
        key.position(self).map(|at| &self.buckets[at].values[0])
    }

    pub fn get_mut<K: AsHeaderName>(&mut self, key: K) -> Option<&mut T> {
        key.position(self).map(|at| &mut self.buckets[at].values[0])
    }

    pub fn get_all<K: AsHeaderName>(&self, key: K) -> GetAll<'_, T> {
        GetAll {
            values: key
                .position(self)
                .map_or(&[], |at| &self.buckets[at].values),
        }
    }

    pub fn contains_key<K: AsHeaderName>(&self, key: K) -> bool {
        key.position(self).is_some()
    }

    pub fn iter(&self) -> Iter<'_, T> {
        Iter {
            buckets: self.buckets.iter(),
            current: None,
        }
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, T> {
        IterMut {
            buckets: self.buckets.iter_mut(),
            current: None,
        }
    }

    pub fn keys(&self) -> Keys<'_, T> {
        Keys {
            buckets: self.buckets.iter(),
        }
    }

    pub fn values(&self) -> Values<'_, T> {
        Values { inner: self.iter() }
    }

    pub fn values_mut(&mut self) -> ValuesMut<'_, T> {
        ValuesMut {
            inner: self.iter_mut(),
        }
    }

    pub fn drain(&mut self) -> Drain<'_, T> {
        Drain {
            buckets: self.buckets.drain(..),
            current: None,
        }
    }

    pub fn entry<K: IntoHeaderName>(&mut self, key: K) -> Entry<'_, T> {
        let key = key.into_name();
        match self.position_of(&key) {
            Some(at) => Entry::Occupied(OccupiedEntry { map: self, at }),
            None => Entry::Vacant(VacantEntry { map: self, key }),
        }
    }

    pub fn insert<K: IntoHeaderName>(&mut self, key: K, value: T) -> Option<T> {
        let key = key.into_name();
        match self.position_of(&key) {
            Some(at) => {
                let values = &mut self.buckets[at].values;
                values.truncate(1);
                Some(std::mem::replace(&mut values[0], value))
            }
            None => {
                self.push(key, value);
                None
            }
        }
    }

    pub fn append<K: IntoHeaderName>(&mut self, key: K, value: T) -> bool {
        let key = key.into_name();
        match self.position_of(&key) {
            Some(at) => {
                self.buckets[at].values.push(value);
                true
            }
            None => {
                self.push(key, value);
                false
            }
        }
    }

    fn push(&mut self, key: HeaderName, value: T) -> usize {
        self.buckets.push(Bucket {
            key,
            values: vec![value],
        });
        self.buckets.len() - 1
    }

    pub fn remove<K: AsHeaderName>(&mut self, key: K) -> Option<T> {
        key.position(self)
            .map(|at| self.buckets.swap_remove(at).values.swap_remove(0))
    }
}

impl<T> IntoIterator for HeaderMap<T> {
    type Item = (Option<HeaderName>, T);
    type IntoIter = IntoIter<T>;

    fn into_iter(self) -> IntoIter<T> {
        IntoIter {
            buckets: self.buckets.into_iter(),
            current: None,
        }
    }
}

impl<'a, T> IntoIterator for &'a HeaderMap<T> {
    type Item = (&'a HeaderName, &'a T);
    type IntoIter = Iter<'a, T>;

    fn into_iter(self) -> Iter<'a, T> {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut HeaderMap<T> {
    type Item = (&'a HeaderName, &'a mut T);
    type IntoIter = IterMut<'a, T>;

    fn into_iter(self) -> IterMut<'a, T> {
        self.iter_mut()
    }
}

impl<T> FromIterator<(HeaderName, T)> for HeaderMap<T> {
    fn from_iter<I: IntoIterator<Item = (HeaderName, T)>>(items: I) -> Self {
        let mut map = Self::default();
        map.extend(items);
        map
    }
}

impl<T> Extend<(HeaderName, T)> for HeaderMap<T> {
    fn extend<I: IntoIterator<Item = (HeaderName, T)>>(&mut self, items: I) {
        for (key, value) in items {
            self.append(key, value);
        }
    }
}

impl<T> Extend<(Option<HeaderName>, T)> for HeaderMap<T> {
    fn extend<I: IntoIterator<Item = (Option<HeaderName>, T)>>(&mut self, items: I) {
        let mut last = None;
        for (key, value) in items {
            match key {
                Some(key) => {
                    let at = match self.position_of(&key) {
                        Some(at) => {
                            let values = &mut self.buckets[at].values;
                            values.clear();
                            values.push(value);
                            at
                        }
                        None => self.push(key, value),
                    };
                    last = Some(at);
                }
                None => self.buckets[last.expect("expected a header name, but got None")]
                    .values
                    .push(value),
            }
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for HeaderMap<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<T: PartialEq> PartialEq for HeaderMap<T> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.keys().all(|k| self.get_all(k) == other.get_all(k))
    }
}
impl<T: Eq> Eq for HeaderMap<T> {}

impl<K: AsHeaderName, T> Index<K> for HeaderMap<T> {
    type Output = T;

    fn index(&self, key: K) -> &T {
        self.get(key).expect("no entry found for key")
    }
}

pub type ValueIter<'a, T> = slice::Iter<'a, T>;
pub type ValueIterMut<'a, T> = slice::IterMut<'a, T>;

pub struct GetAll<'a, T> {
    values: &'a [T],
}

impl<'a, T> GetAll<'a, T> {
    pub fn iter(&self) -> ValueIter<'a, T> {
        self.values.iter()
    }
}

impl<'a, T> IntoIterator for GetAll<'a, T> {
    type Item = &'a T;
    type IntoIter = ValueIter<'a, T>;

    fn into_iter(self) -> ValueIter<'a, T> {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &GetAll<'a, T> {
    type Item = &'a T;
    type IntoIter = ValueIter<'a, T>;

    fn into_iter(self) -> ValueIter<'a, T> {
        self.iter()
    }
}

impl<T: PartialEq> PartialEq for GetAll<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}

impl<T: fmt::Debug> fmt::Debug for GetAll<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.values).finish()
    }
}

pub struct Iter<'a, T> {
    buckets: slice::Iter<'a, Bucket<T>>,
    current: Option<(&'a HeaderName, slice::Iter<'a, T>)>,
}

impl<'a, T> Iterator for Iter<'a, T> {
    type Item = (&'a HeaderName, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((key, values)) = &mut self.current
                && let Some(value) = values.next()
            {
                return Some((*key, value));
            }
            let bucket = self.buckets.next()?;
            self.current = Some((&bucket.key, bucket.values.iter()));
        }
    }
}
impl<T> iter::FusedIterator for Iter<'_, T> {}

pub struct IterMut<'a, T> {
    buckets: slice::IterMut<'a, Bucket<T>>,
    current: Option<(&'a HeaderName, slice::IterMut<'a, T>)>,
}

impl<'a, T> Iterator for IterMut<'a, T> {
    type Item = (&'a HeaderName, &'a mut T);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((key, values)) = &mut self.current
                && let Some(value) = values.next()
            {
                return Some((*key, value));
            }
            let bucket = self.buckets.next()?;
            self.current = Some((&bucket.key, bucket.values.iter_mut()));
        }
    }
}

pub struct Keys<'a, T> {
    buckets: slice::Iter<'a, Bucket<T>>,
}

impl<'a, T> Iterator for Keys<'a, T> {
    type Item = &'a HeaderName;

    fn next(&mut self) -> Option<&'a HeaderName> {
        self.buckets.next().map(|b| &b.key)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.buckets.size_hint()
    }
}
impl<T> ExactSizeIterator for Keys<'_, T> {}

pub struct Values<'a, T> {
    inner: Iter<'a, T>,
}

impl<'a, T> Iterator for Values<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<&'a T> {
        self.inner.next().map(|(_, v)| v)
    }
}

pub struct ValuesMut<'a, T> {
    inner: IterMut<'a, T>,
}

impl<'a, T> Iterator for ValuesMut<'a, T> {
    type Item = &'a mut T;

    fn next(&mut self) -> Option<&'a mut T> {
        self.inner.next().map(|(_, v)| v)
    }
}

fn next_owned<T>(
    buckets: &mut impl Iterator<Item = Bucket<T>>,
    current: &mut Option<vec::IntoIter<T>>,
) -> Option<(Option<HeaderName>, T)> {
    if let Some(value) = current.as_mut().and_then(Iterator::next) {
        return Some((None, value));
    }
    let bucket = buckets.next()?;
    let mut values = bucket.values.into_iter();
    let first = values.next()?;
    *current = Some(values);
    Some((Some(bucket.key), first))
}

pub struct Drain<'a, T> {
    buckets: vec::Drain<'a, Bucket<T>>,
    current: Option<vec::IntoIter<T>>,
}

impl<T> Iterator for Drain<'_, T> {
    type Item = (Option<HeaderName>, T);

    fn next(&mut self) -> Option<Self::Item> {
        next_owned(&mut self.buckets, &mut self.current)
    }
}

pub struct IntoIter<T> {
    buckets: vec::IntoIter<Bucket<T>>,
    current: Option<vec::IntoIter<T>>,
}

impl<T> Iterator for IntoIter<T> {
    type Item = (Option<HeaderName>, T);

    fn next(&mut self) -> Option<Self::Item> {
        next_owned(&mut self.buckets, &mut self.current)
    }
}

pub enum Entry<'a, T: 'a> {
    Occupied(OccupiedEntry<'a, T>),
    Vacant(VacantEntry<'a, T>),
}

pub struct OccupiedEntry<'a, T> {
    map: &'a mut HeaderMap<T>,
    at: usize,
}

pub struct VacantEntry<'a, T> {
    map: &'a mut HeaderMap<T>,
    key: HeaderName,
}

impl<'a, T> Entry<'a, T> {
    pub fn or_insert(self, default: T) -> &'a mut T {
        self.or_insert_with(|| default)
    }

    pub fn or_insert_with<F: FnOnce() -> T>(self, default: F) -> &'a mut T {
        self.or_insert_with_key(|_| default())
    }

    pub fn or_insert_with_key<F: FnOnce(&HeaderName) -> T>(self, default: F) -> &'a mut T {
        match self {
            Self::Occupied(e) => e.into_mut(),
            Self::Vacant(e) => {
                let value = default(&e.key);
                e.insert(value)
            }
        }
    }

    pub fn key(&self) -> &HeaderName {
        match self {
            Self::Occupied(e) => e.key(),
            Self::Vacant(e) => e.key(),
        }
    }
}

impl<'a, T> VacantEntry<'a, T> {
    pub const fn key(&self) -> &HeaderName {
        &self.key
    }

    pub fn into_key(self) -> HeaderName {
        self.key
    }

    pub fn insert(self, value: T) -> &'a mut T {
        let at = self.map.push(self.key, value);
        &mut self.map.buckets[at].values[0]
    }

    pub fn insert_entry(self, value: T) -> OccupiedEntry<'a, T> {
        let at = self.map.push(self.key, value);
        OccupiedEntry { map: self.map, at }
    }
}

impl<'a, T> OccupiedEntry<'a, T> {
    pub fn key(&self) -> &HeaderName {
        &self.map.buckets[self.at].key
    }

    pub fn get(&self) -> &T {
        &self.map.buckets[self.at].values[0]
    }

    pub fn get_mut(&mut self) -> &mut T {
        &mut self.map.buckets[self.at].values[0]
    }

    pub fn into_mut(self) -> &'a mut T {
        &mut self.map.buckets[self.at].values[0]
    }

    pub fn insert(&mut self, value: T) -> T {
        let values = &mut self.map.buckets[self.at].values;
        values.truncate(1);
        std::mem::replace(&mut values[0], value)
    }

    pub fn append(&mut self, value: T) {
        self.map.buckets[self.at].values.push(value);
    }

    pub fn remove(self) -> T {
        self.remove_entry().1
    }

    pub fn remove_entry(self) -> (HeaderName, T) {
        let mut bucket = self.map.buckets.swap_remove(self.at);
        (bucket.key, bucket.values.swap_remove(0))
    }

    pub fn iter(&self) -> ValueIter<'_, T> {
        self.map.buckets[self.at].values.iter()
    }

    pub fn iter_mut(&mut self) -> ValueIterMut<'_, T> {
        self.map.buckets[self.at].values.iter_mut()
    }
}
