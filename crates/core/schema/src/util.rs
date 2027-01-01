use std::{
    borrow::{Borrow, Cow},
    cmp::Ordering,
    collections::{HashMap, hash_map::DefaultHasher},
    fmt::Display,
    hash::{Hash, Hasher},
    str::FromStr,
};

use nanocode_url::Url;
use serde_json::{Number, Value};

use crate::CompileError;

fn hex_val(byte: u8) -> Option<u8> {
    char::from(byte).to_digit(16).map(|d| d as u8)
}

fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some((hi, lo)) = bytes
                .get(i + 1)
                .and_then(|&b| hex_val(b))
                .zip(bytes.get(i + 2).and_then(|&b| hex_val(b)))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub(crate) struct JsonPointer(pub(crate) String);

impl JsonPointer {
    pub(crate) fn escape(token: &str) -> Cow<'_, str> {
        if token.contains(['~', '/']) {
            token.replace('~', "~0").replace('/', "~1").into()
        } else {
            token.into()
        }
    }

    pub(crate) fn unescape(mut tok: &str) -> Result<Cow<'_, str>, ()> {
        let Some(mut tilde) = tok.find('~') else {
            return Ok(Cow::Borrowed(tok));
        };
        let mut s = String::with_capacity(tok.len());
        loop {
            s.push_str(&tok[..tilde]);
            tok = &tok[tilde + 1..];
            match tok.chars().next() {
                Some('1') => s.push('/'),
                Some('0') => s.push('~'),
                _ => return Err(()),
            }
            tok = &tok[1..];
            let Some(i) = tok.find('~') else {
                s.push_str(tok);
                return Ok(Cow::Owned(s));
            };
            tilde = i;
        }
    }

    pub(crate) fn lookup<'a>(
        &self,
        mut v: &'a Value,
        v_url: &Url,
    ) -> Result<&'a Value, CompileError> {
        for tok in self.0.split('/').skip(1) {
            let Ok(tok) = Self::unescape(tok) else {
                return Err(CompileError::InvalidJsonPointer(UrlFrag::format(
                    v_url,
                    self.as_str(),
                )));
            };
            match v {
                Value::Object(obj) if let Some(val) = obj.get(tok.as_ref()) => v = val,
                Value::Array(arr)
                    if let Ok(i) = usize::from_str(tok.as_ref())
                        && let Some(item) = arr.get(i) =>
                {
                    v = item;
                }
                _ => {
                    return Err(CompileError::JsonPointerNotFound(UrlFrag::format(
                        v_url,
                        self.as_str(),
                    )));
                }
            }
        }
        Ok(v)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
    pub(crate) const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(crate) fn concat(&self, next: &Self) -> Self {
        Self(format!("{}{}", self.0, next.0))
    }
    pub(crate) fn append(&self, tok: &str) -> Self {
        Self(format!("{}/{}", self, Self::escape(tok)))
    }
    pub(crate) fn append2(&self, t1: &str, t2: &str) -> Self {
        Self(format!(
            "{}/{}/{}",
            self,
            Self::escape(t1),
            Self::escape(t2)
        ))
    }
}

impl Display for JsonPointer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl Borrow<str> for JsonPointer {
    fn borrow(&self) -> &str {
        &self.0
    }
}
impl From<&str> for JsonPointer {
    fn from(v: &str) -> Self {
        Self(v.into())
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub(crate) struct Anchor(pub(crate) String);

impl Display for Anchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl Borrow<str> for Anchor {
    fn borrow(&self) -> &str {
        &self.0
    }
}
impl From<&str> for Anchor {
    fn from(v: &str) -> Self {
        Self(v.into())
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum Fragment {
    Anchor(Anchor),
    JsonPointer(JsonPointer),
}

impl Fragment {
    pub(crate) fn split(s: &str) -> Result<(&str, Self), CompileError> {
        let (u, frag) = split(s);
        let frag =
            String::from_utf8(percent_decode(frag)).map_err(|src| CompileError::ParseUrlError {
                url: s.to_string(),
                src: src.utf8_error().into(),
            })?;
        let frag = if frag.is_empty() || frag.starts_with('/') {
            Self::JsonPointer(JsonPointer(frag))
        } else {
            Self::Anchor(Anchor(frag))
        };
        Ok((u, frag))
    }

    pub(crate) fn encode(frag: &str) -> String {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut out = String::with_capacity(frag.len());
        for &b in frag.as_bytes() {
            if b.is_ascii_control() || b >= 0x80 || b"% \"<>\x60".contains(&b) {
                out.push('%');
                out.push(char::from(HEX[usize::from(b >> 4)]));
                out.push(char::from(HEX[usize::from(b & 0x0F)]));
            } else {
                out.push(char::from(b));
            }
        }
        out
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Anchor(s) => &s.0,
            Self::JsonPointer(s) => &s.0,
        }
    }
}

#[derive(Clone)]
pub(crate) struct UrlFrag {
    pub(crate) url: Url,
    pub(crate) frag: Fragment,
}

impl UrlFrag {
    pub(crate) fn absolute(input: &str) -> Result<Self, CompileError> {
        let (u, frag) = Fragment::split(input)?;
        let url = Url::parse(u).map_err(|e| CompileError::ParseUrlError {
            url: u.to_owned(),
            src: e.into(),
        })?;
        Ok(Self { url, frag })
    }

    pub(crate) fn join(url: &Url, input: &str) -> Result<Self, CompileError> {
        let (input, frag) = Fragment::split(input)?;
        let url = if input.is_empty() {
            url.clone()
        } else {
            url.join(input).map_err(|e| CompileError::ParseUrlError {
                url: input.to_string(),
                src: e.into(),
            })?
        };
        Ok(Self { url, frag })
    }

    pub(crate) fn format(url: &Url, frag: &str) -> String {
        if frag.is_empty() {
            url.to_string()
        } else {
            format!("{}#{}", url, Fragment::encode(frag))
        }
    }
}

impl Display for UrlFrag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.url, Fragment::encode(self.frag.as_str()))
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub(crate) struct UrlPtr {
    pub(crate) url: Url,
    pub(crate) ptr: JsonPointer,
}

impl UrlPtr {
    pub(crate) fn lookup<'a>(&self, doc: &'a Value) -> Result<&'a Value, CompileError> {
        self.ptr.lookup(doc, &self.url)
    }

    pub(crate) fn format(&self, tok: &str) -> String {
        format!(
            "{}#{}/{}",
            self.url,
            Fragment::encode(self.ptr.as_str()),
            Fragment::encode(JsonPointer::escape(tok).as_ref()),
        )
    }
}

impl Display for UrlPtr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.url, Fragment::encode(self.ptr.as_str()))
    }
}

pub(crate) fn compare_num(left: &Number, right: &Number) -> Ordering {
    let as_i128 = |n: &Number| {
        n.as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
    };
    match (as_i128(left), as_i128(right)) {
        (Some(l), Some(r)) => l.cmp(&r),
        (Some(l), None) => compare_int_float(l, right.as_f64().unwrap()),
        (None, Some(r)) => compare_int_float(r, left.as_f64().unwrap()).reverse(),
        (None, None) => left
            .as_f64()
            .unwrap()
            .partial_cmp(&right.as_f64().unwrap())
            .unwrap(),
    }
}

pub(crate) fn compare_count(count: usize, limit: &Number) -> Ordering {
    compare_num(&Number::from(count), limit)
}

fn compare_int_float(integer: i128, float: f64) -> Ordering {
    const I128_BOUND: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    assert!(!float.is_nan());
    if float >= I128_BOUND {
        return Ordering::Less;
    }
    if float < -I128_BOUND {
        return Ordering::Greater;
    }
    let whole = float.trunc();
    match integer.cmp(&(whole as i128)) {
        Ordering::Equal => whole.partial_cmp(&float).expect("a number"),
        ord => ord,
    }
}

pub(crate) fn multiple_of(value: &Number, divisor: &Number) -> bool {
    let (mut num, ve) = decimal_parts(value);
    let (mut den, de) = decimal_parts(divisor);
    if num == 0 {
        return true;
    }
    let (mut a, mut b) = (num, den);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    num /= a;
    den /= a;
    let shift = ve - de;
    if shift >= 0 {
        for factor in [2, 5] {
            let mut avail = shift;
            while avail > 0 && den % factor == 0 {
                den /= factor;
                avail -= 1;
            }
        }
        den == 1
    } else {
        if den != 1 {
            return false;
        }
        let mut req = -shift;
        while req > 0 && num % 10 == 0 {
            num /= 10;
            req -= 1;
        }
        req == 0
    }
}

fn decimal_parts(number: &Number) -> (u128, i32) {
    let text = number.to_string();
    let text = text.strip_prefix('-').unwrap_or(&text);
    let (mantissa, mut exp) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().unwrap()),
        None => (text, 0),
    };
    let (mut coeff, mut frac) = (0u128, false);
    for b in mantissa.bytes() {
        if b == b'.' {
            frac = true;
        } else {
            coeff = coeff * 10 + u128::from(b - b'0');
            exp -= i32::from(frac);
        }
    }
    (coeff, exp)
}

pub(crate) fn is_integer(v: &Value) -> bool {
    matches!(v, Value::Number(n) if n.is_i64() || n.is_u64() || n.as_f64().is_some_and(|f| f.fract() == 0.0))
}

pub(crate) fn quote<T: AsRef<str> + std::fmt::Debug + ?Sized>(s: &T) -> String {
    let s = format!("{s:?}").replace(r#"\""#, "\"").replace('\'', r"\'");
    format!("'{}'", &s[1..s.len() - 1])
}

pub(crate) fn join_iter<T: IntoIterator>(iterable: T, sep: &str) -> String
where
    T::Item: Display,
{
    iterable
        .into_iter()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join(sep)
}

pub(crate) fn escape(token: &str) -> Cow<'_, str> {
    JsonPointer::escape(token)
}

pub(crate) fn split(url: &str) -> (&str, &str) {
    url.split_once('#').unwrap_or((url, ""))
}

pub(crate) fn equals(v1: &Value, v2: &Value) -> bool {
    match (v1, v2) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(b1), Value::Bool(b2)) => b1 == b2,
        (Value::Number(n1), Value::Number(n2)) => compare_num(n1, n2).is_eq(),
        (Value::String(s1), Value::String(s2)) => s1 == s2,
        (Value::Array(a1), Value::Array(a2)) => {
            a1.len() == a2.len() && a1.iter().zip(a2).all(|(e1, e2)| equals(e1, e2))
        }
        (Value::Object(o1), Value::Object(o2)) => {
            o1.len() == o2.len()
                && o1
                    .iter()
                    .all(|(k, v1)| o2.get(k).is_some_and(|v2| equals(v1, v2)))
        }
        _ => false,
    }
}

pub(crate) fn duplicates(arr: &[Value]) -> Option<(usize, usize)> {
    let len = arr.len();
    if len <= 20 {
        for i in 0..len.saturating_sub(1) {
            for j in i + 1..len {
                if equals(&arr[i], &arr[j]) {
                    return Some((i, j));
                }
            }
        }
    } else {
        let mut seen = HashMap::with_capacity(len);
        for (i, item) in arr.iter().enumerate() {
            if let Some(j) = seen.insert(HashedValue(item), i) {
                return Some((j, i));
            }
        }
    }
    None
}

struct HashedValue<'a>(&'a Value);

impl PartialEq for HashedValue<'_> {
    fn eq(&self, other: &Self) -> bool {
        equals(self.0, other.0)
    }
}
impl Eq for HashedValue<'_> {}

impl Hash for HashedValue<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self.0 {
            Value::Null => state.write_u32(3_221_225_473),
            Value::Bool(b) => b.hash(state),
            Value::Number(num) => {
                if let Some(n) = num.as_f64() {
                    (if n == 0.0 { 0.0f64 } else { n }).to_bits().hash(state);
                } else if let Some(n) = num.as_u64() {
                    n.hash(state);
                } else if let Some(n) = num.as_i64() {
                    n.hash(state);
                }
            }
            Value::String(s) => s.hash(state),
            Value::Array(arr) => arr.iter().for_each(|i| HashedValue(i).hash(state)),
            Value::Object(obj) => {
                let hash = obj.iter().fold(0u64, |acc, (k, v)| {
                    let mut h = DefaultHasher::default();
                    k.hash(&mut h);
                    HashedValue(v).hash(&mut h);
                    acc ^ h.finish()
                });
                state.write_u64(hash);
            }
        }
    }
}
