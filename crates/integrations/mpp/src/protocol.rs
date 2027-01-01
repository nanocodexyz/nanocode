use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use nanocode_http::header::{HeaderMap, HeaderValue, WWW_AUTHENTICATE};
use nanocode_tempo::base64;
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use super::error::Fault;

pub const METHOD_NAME: &str = "tempo";
pub const INTENT_CHARGE: &str = "charge";
pub const INTENT_SESSION: &str = "session";
pub(crate) const PAYMENT_SCHEME: &str = "Payment";
pub(crate) const PAYMENT_AUTHORIZATION_HEADER: &str = "Payment-Authorization";
pub(crate) const PAYMENT_RECEIPT_HEADER: &str = "payment-receipt";
pub(crate) const ACCEPT_PAYMENT_HEADER: &str = "Accept-Payment";
const MAX_TOKEN_LEN: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Encoded(String);

impl Encoded {
    pub(crate) fn from_raw(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub(crate) fn raw(&self) -> &str {
        &self.0
    }

    pub fn decode<T: DeserializeOwned>(&self) -> Result<T, Fault> {
        serde_json::from_slice(&decode_url(&self.0)?)
            .map_err(|e| inv(format!("Failed to decode base64url JSON: {e}")))
    }
}

pub(crate) fn decode_url(s: &str) -> Result<Vec<u8>, Fault> {
    let norm: String = s
        .chars()
        .filter(|&c| c != '=')
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            c => c,
        })
        .collect();
    base64::decode_url(&norm).map_err(|e| Fault::Config(format!("Invalid base64url: {e}")))
}

#[derive(Debug, Clone)]
pub struct Challenge {
    pub(crate) id: String,
    pub(crate) realm: String,
    pub(crate) method: String,
    pub intent: String,
    pub request: Encoded,
    pub(crate) expires: Option<String>,
    pub description: Option<String>,
    pub(crate) digest: Option<String>,
    pub(crate) opaque: Option<Encoded>,
    pub(crate) header: Option<String>,
}

impl<'de> Deserialize<'de> for Challenge {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let w = ChallengeEcho::deserialize(d)?;
        if !valid_method(&w.method) {
            return Err(serde::de::Error::custom(
                "invalid method name: must start with a lowercase ASCII letter and contain only lowercase letters, digits, colons, underscores, or hyphens",
            ));
        }
        Self {
            id: w.id,
            realm: w.realm,
            method: w.method,
            intent: w.intent,
            request: w.request,
            expires: w.expires,
            description: w.description,
            digest: w.digest,
            opaque: w.opaque,
            header: w.header,
        }
        .validated()
        .map_err(serde::de::Error::custom)
    }
}

impl Challenge {
    fn validated(mut self) -> Result<Self, Fault> {
        if self.id.is_empty() {
            return Err(inv("Empty 'id' parameter"));
        }
        if self.intent.is_empty() || self.intent.contains('|') {
            return Err(inv(format!("Invalid intent: \"{}\".", self.intent)));
        }
        serde_json::from_slice::<Map<String, Value>>(&decode_url(self.request.raw())?)
            .map_err(|e| inv(format!("Invalid JSON in request field: {e}")))?;
        if self.digest.as_deref().is_some_and(|d| !valid_digest(d)) {
            return Err(inv("Invalid digest format"));
        }
        if self
            .expires
            .as_deref()
            .is_some_and(|e| unix_seconds(e).is_none())
        {
            return Err(inv("Invalid expires timestamp"));
        }
        if self
            .opaque
            .as_ref()
            .is_some_and(|o| decode_url(o.raw()).is_err())
        {
            return Err(inv("Invalid opaque: expected base64url"));
        }
        self.header = match self.header.as_deref() {
            None => None,
            Some(n) if n.is_empty() || n.eq_ignore_ascii_case("Authorization") => None,
            Some(n) if n.eq_ignore_ascii_case(PAYMENT_AUTHORIZATION_HEADER) => Some(n.to_owned()),
            Some(_) => {
                return Err(inv(
                    "Unsupported credential header: must be Payment-Authorization",
                ));
            }
        };
        Ok(self)
    }

    pub(crate) fn credential_header(&self) -> &str {
        self.header
            .as_deref()
            .filter(|h| h.eq_ignore_ascii_case(PAYMENT_AUTHORIZATION_HEADER))
            .unwrap_or("Authorization")
    }

    pub(crate) fn is_expired(&self) -> bool {
        self.expires
            .as_deref()
            .is_some_and(|e| unix_seconds(e).is_none_or(|at| at <= now_seconds()))
    }

    pub(crate) fn expires_at(&self) -> Option<i64> {
        unix_seconds(self.expires.as_deref()?)
    }

    pub(crate) fn to_echo(&self) -> ChallengeEcho {
        ChallengeEcho {
            id: self.id.clone(),
            realm: self.realm.clone(),
            method: self.method.clone(),
            intent: self.intent.clone(),
            request: self.request.clone(),
            expires: self.expires.clone(),
            description: self.description.clone(),
            digest: self.digest.clone(),
            opaque: self.opaque.clone(),
            header: self.header.clone(),
        }
    }

    pub(crate) fn request_value(&self) -> Option<Value> {
        self.request.decode::<Value>().ok()
    }

    pub fn amount(&self) -> Option<u128> {
        self.request_value()?.get("amount")?.as_str()?.parse().ok()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChallengeEcho {
    pub(crate) id: String,
    pub(crate) realm: String,
    pub(crate) method: String,
    pub(crate) intent: String,
    pub(crate) request: Encoded,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expires: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opaque: Option<Encoded>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) header: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credential {
    pub(crate) challenge: ChallengeEcho,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<String>,
    pub(crate) payload: Value,
}

impl Credential {
    pub(crate) const fn with_source(
        challenge: ChallengeEcho,
        source: String,
        payload: Value,
    ) -> Self {
        Self {
            challenge,
            source: Some(source),
            payload,
        }
    }

    pub(crate) fn did(chain_id: u64, address: &str) -> String {
        format!("did:pkh:eip155:{chain_id}:{address}")
    }

    pub(crate) fn payload_str(&self, field: &str) -> Option<&str> {
        self.payload.get(field)?.as_str()
    }

    pub(crate) fn is_hash(&self) -> bool {
        self.payload_str("type") == Some("hash") && self.payload_str("hash").is_some()
    }

    pub(crate) fn authorization(&self) -> Result<String, Fault> {
        Ok(format!(
            "{PAYMENT_SCHEME} {}",
            base64::encode_url(serde_json::to_string(self)?.as_bytes())
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub(crate) status: String,
    pub(crate) method: String,
    pub(crate) timestamp: String,
    pub reference: String,
    #[serde(rename = "externalId", skip_serializing_if = "Option::is_none")]
    pub(crate) external_id: Option<String>,
    #[serde(rename = "subscriptionId", skip_serializing_if = "Option::is_none")]
    pub(crate) subscription_id: Option<String>,
    #[serde(
        rename = "fundingCurrency",
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) funding_currency: Option<String>,
    #[serde(flatten)]
    pub(crate) extensions: Map<String, Value>,
}

fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

impl Receipt {
    pub(crate) fn is_success(&self) -> bool {
        self.status == "success"
    }

    pub(crate) fn parse(header: &str) -> Result<Self, Fault> {
        let r: Self = serde_json::from_slice(&decode_url(header.trim())?)
            .map_err(|e| Fault::InvalidReceipt(format!("Invalid receipt JSON: {e}")))?;
        if !r.is_success() {
            return Err(Fault::InvalidReceipt(format!(
                "Invalid receipt JSON: unknown variant `{}`, expected `success`",
                r.status
            )));
        }
        if unix_seconds(&r.timestamp).is_none() {
            return Err(Fault::InvalidReceipt(
                "Invalid timestamp format: expected ISO 8601".into(),
            ));
        }
        Ok(r)
    }

    pub fn from_value(v: Value) -> Option<Self> {
        serde_json::from_value::<Self>(v)
            .ok()
            .filter(Self::is_success)
    }

    pub fn extension(&self, key: &str) -> Option<&str> {
        self.extensions.get(key)?.as_str()
    }
}

pub(crate) fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn digits(s: &str) -> Option<u32> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

pub(crate) fn unix_seconds(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let part = |r: Range<usize>| digits(s.get(r)?);
    let (yr, mo, dy) = (i64::from(part(0..4)?), part(5..7)?, part(8..10)?);
    let (hr, mn, sc) = (part(11..13)?, part(14..16)?, part(17..19)?);
    let max_d = match mo {
        2 if (yr % 4 == 0 && yr % 100 != 0) || yr % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if dy == 0 || dy > max_d || hr > 23 || mn > 59 || sc > 60 {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let len = frac.bytes().take_while(u8::is_ascii_digit).count();
        if len == 0 {
            return None;
        }
        rest = &frac[len..];
    }
    let off = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            if rest.len() != 6 || rest.as_bytes()[3] != b':' {
                return None;
            }
            let (oh, om) = (digits(&rest[1..3])?, digits(&rest[4..6])?);
            if oh > 23 || om > 59 {
                return None;
            }
            sign * (i64::from(oh) * 3_600 + i64::from(om) * 60)
        }
    };
    let y = if mo <= 2 { yr - 1 } else { yr };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((i64::from(mo) + 9) % 12) + 2) / 5 + i64::from(dy) - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(days * 86_400 + i64::from(hr) * 3_600 + i64::from(mn) * 60 + i64::from(sc.min(59)) - off)
}

fn inv(reason: impl Into<String>) -> Fault {
    Fault::InvalidChallenge(Some(reason.into()))
}

fn valid_digest(d: &str) -> bool {
    let Some(v) = d.strip_prefix("sha-256=") else {
        return false;
    };
    let v = v
        .strip_prefix(':')
        .and_then(|s| s.strip_suffix(':'))
        .unwrap_or(v);
    !v.is_empty()
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_' | b'='))
}

fn valid_method(m: &str) -> bool {
    let mut cs = m.chars();
    matches!(cs.next(), Some(c) if c.is_ascii_lowercase())
        && cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, ':' | '_' | '-'))
}

enum Token<'a> {
    Scheme(&'a str),
    Param(&'a str, Cow<'a, str>),
    Word,
}

struct Tokenizer<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> Tokenizer<'a> {
    fn seek(&self, from: usize, stop: impl Fn(u8) -> bool) -> usize {
        self.s.as_bytes()[from..]
            .iter()
            .position(|&b| stop(b))
            .map_or(self.s.len(), |o| from + o)
    }

    fn value(&mut self) -> Result<Cow<'a, str>, Fault> {
        let b = self.s.as_bytes();
        let st = self.seek(self.pos, |c| !c.is_ascii_whitespace());
        if b.get(st) != Some(&b'"') {
            self.pos = self.seek(st, |c| c == b',' || c.is_ascii_whitespace());
            return Ok(Cow::Borrowed(&self.s[st..self.pos]));
        }
        let (st, mut out, mut seg, mut i) = (st + 1, String::new(), st + 1, st + 1);
        loop {
            match b.get(i) {
                Some(b'"') => break,
                Some(b'\\') => {
                    out.push_str(&self.s[seg..i]);
                    i += 1;
                    if let Some((c, next)) = unicode_escape(self.s, i) {
                        out.push(c);
                        i = next;
                    } else if let Some(c) = self.s[i..].chars().next() {
                        out.push(c);
                        i += c.len_utf8();
                    }
                    seg = i;
                }
                Some(_) => i += 1,
                None => {
                    self.pos = b.len();
                    return Err(inv("Unterminated quoted-string"));
                }
            }
        }
        self.pos = i + 1;
        let tail = &self.s[seg..i];
        if seg == st {
            return Ok(Cow::Borrowed(tail));
        }
        out.push_str(tail);
        Ok(Cow::Owned(out))
    }
}

impl<'a> Iterator for Tokenizer<'a> {
    type Item = Result<Token<'a>, Fault>;

    fn next(&mut self) -> Option<Self::Item> {
        let b = self.s.as_bytes();
        let first = self.pos == 0;
        let mut elem = first;
        while let Some(&c) = b.get(self.pos) {
            if c == b',' {
                elem = true;
            } else if !c.is_ascii_whitespace() {
                break;
            }
            self.pos += 1;
        }
        if self.pos == b.len() {
            return None;
        }
        let st = self.pos;
        let sep = |at| matches!(b.get(at), Some(b' ' | b'\t'));
        let end = self.seek(st, |c| c == b'=' || c.is_ascii_whitespace());
        let eq = self.seek(end, |c| !c.is_ascii_whitespace());
        if b.get(eq) == Some(&b'=') && !(first && sep(end)) {
            let name = &self.s[st..end];
            self.pos = eq + 1;
            return Some(self.value().map(|v| Token::Param(name, v)));
        }
        let end = b[st..end]
            .iter()
            .position(|&c| c == b',')
            .map_or(end, |o| st + o);
        self.pos = end;
        Some(Ok(if elem && sep(end) {
            Token::Scheme(&self.s[st..end])
        } else {
            Token::Word
        }))
    }
}

fn unicode_escape(s: &str, at: usize) -> Option<(char, usize)> {
    let hex4 = |i: usize| {
        (s.as_bytes().get(i) == Some(&b'u'))
            .then(|| s.get(i + 1..i + 5))
            .flatten()
            .filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|d| u16::from_str_radix(d, 16).ok())
            .map(|u| (u, i + 5))
    };
    let (u, next) = hex4(at)?;
    if !(0xD800..=0xDFFF).contains(&u) {
        return char::from_u32(u32::from(u)).map(|c| (c, next));
    }
    if (0xD800..=0xDBFF).contains(&u)
        && s.as_bytes().get(next) == Some(&b'\\')
        && let Some((lo, after)) = hex4(next + 1)
        && (0xDC00..=0xDFFF).contains(&lo)
    {
        return char::from_u32(
            0x1_0000 + ((u32::from(u) - 0xD800) << 10) + (u32::from(lo) - 0xDC00),
        )
        .map(|c| (c, after));
    }
    Some((char::REPLACEMENT_CHARACTER, next))
}

fn read_challenge(t: &mut Tokenizer<'_>) -> Result<Challenge, Fault> {
    let mut p = HashMap::new();
    loop {
        let pos = t.pos;
        let Token::Param(name, val) = (match t.next().transpose()? {
            Some(tok @ Token::Param(..)) => tok,
            _ => {
                t.pos = pos;
                break;
            }
        }) else {
            unreachable!()
        };
        let key = name.to_ascii_lowercase();
        if key == "request" && val.len() > MAX_TOKEN_LEN {
            return Err(inv(format!(
                "Request parameter exceeds maximum length of {MAX_TOKEN_LEN} bytes"
            )));
        }
        if p.insert(key, val.into_owned()).is_some() {
            return Err(inv(format!("Duplicate parameter: {name}")));
        }
    }
    let mut req = |k| {
        p.remove(k)
            .ok_or_else(|| inv(format!("Missing '{k}' field")))
    };
    let (id, realm, method) = (req("id")?, req("realm")?, req("method")?);
    if !valid_method(&method) {
        return Err(inv(format!(
            "Invalid method: \"{method}\". Must match method-name ABNF."
        )));
    }
    Challenge {
        id,
        realm,
        method,
        intent: req("intent")?,
        request: Encoded::from_raw(req("request")?),
        expires: p.remove("expires"),
        description: p.remove("description"),
        digest: p.remove("digest"),
        opaque: p.remove("opaque").map(Encoded::from_raw),
        header: p.remove("header"),
    }
    .validated()
}

pub(crate) fn challenges<'a>(values: impl IntoIterator<Item = &'a [u8]>) -> Vec<Challenge> {
    let mut out = Vec::new();
    for v in values {
        let txt = match std::str::from_utf8(v) {
            Ok(s) if s.is_ascii() => Cow::Borrowed(s),
            _ => Cow::Owned(v.iter().copied().map(char::from).collect()),
        };
        let mut t = Tokenizer { s: &txt, pos: 0 };
        while let Some(Ok(tok)) = t.next() {
            if matches!(tok, Token::Scheme(s) if s.eq_ignore_ascii_case(PAYMENT_SCHEME)) {
                out.extend(read_challenge(&mut t).ok());
            }
        }
    }
    out
}

pub(crate) fn response_challenges(headers: &HeaderMap) -> Vec<Challenge> {
    challenges(
        headers
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .map(HeaderValue::as_bytes),
    )
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Preference {
    pub(crate) method: String,
    pub(crate) intent: String,
    pub(crate) q: f32,
    pub(crate) index: usize,
}

fn pref_token(t: &str, method: bool) -> bool {
    !t.is_empty()
        && (t == "*"
            || t.chars().all(|c| {
                c.is_ascii_lowercase()
                    || c.is_ascii_digit()
                    || c == '-'
                    || (method && matches!(c, ':' | '_'))
            }))
}

fn preference(part: &str, index: usize) -> Option<Preference> {
    let (tok, params) = part
        .split_once(';')
        .map_or((part.trim(), None), |(t, p)| (t.trim(), Some(p.trim())));
    let (method, intent) = tok.split_once('/')?;
    if !pref_token(method, true) || !pref_token(intent, false) {
        return None;
    }
    let mut q = 1.0;
    for param in params
        .into_iter()
        .flat_map(|p| p.split(';'))
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let (n, v) = param
            .split_once('=')
            .map(|(n, v)| (n.trim(), v.trim()))
            .filter(|(n, v)| {
                !n.is_empty()
                    && n.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    && !v.is_empty()
                    && !v.contains(char::is_whitespace)
            })?;
        if n.eq_ignore_ascii_case("q") {
            let (w, f) = v.split_once('.').unwrap_or((v, ""));
            let ok = f.len() <= 3
                && match w {
                    "0" => f.bytes().all(|b| b.is_ascii_digit()),
                    "1" => f.bytes().all(|b| b == b'0'),
                    _ => false,
                };
            if !ok {
                return None;
            }
            q = if w == "1" {
                1.0
            } else {
                let th = (0..3).fold(0u16, |a, i| {
                    a * 10 + u16::from(f.as_bytes().get(i).map_or(0, |b| b - b'0'))
                });
                f32::from(th) / 1000.0
            };
        }
    }
    Some(Preference {
        method: method.to_owned(),
        intent: intent.to_owned(),
        q,
        index,
    })
}

pub(crate) fn preferences(header: &str) -> Option<Vec<Preference>> {
    header
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .enumerate()
        .map(|(i, p)| preference(p, i))
        .collect::<Option<Vec<_>>>()
        .filter(|v| !v.is_empty())
}

pub(crate) fn rank<'a>(challenges: &[&'a Challenge], prefs: &[Preference]) -> Vec<&'a Challenge> {
    let mut scored: Vec<_> = challenges
        .iter()
        .enumerate()
        .filter_map(|(i, &c)| {
            let q = prefs
                .iter()
                .filter(|e| {
                    (e.method == "*" || e.method == c.method)
                        && (e.intent == "*" || e.intent == c.intent)
                })
                .map(|e| {
                    (
                        e.q,
                        u8::from(e.method != "*") + u8::from(e.intent != "*"),
                        e.index,
                    )
                })
                .reduce(|b, a| {
                    if a.1 > b.1
                        || (a.1 == b.1
                            && (a.0 > b.0 || ((a.0 - b.0).abs() < f32::EPSILON && a.2 < b.2)))
                    {
                        a
                    } else {
                        b
                    }
                })?
                .0;
            (q > 0.0).then_some((i, q, c))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    scored.into_iter().map(|(_, _, c)| c).collect()
}
