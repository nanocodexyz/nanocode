use crate::egress::wire::Secret;
use nanocode_bytes::Bytes;
use nanocode_http::{
    server::{BodyStream, Incoming},
    types::header::{self, HeaderMap, HeaderName, HeaderValue},
};
use nanocode_platform::timeout;
use nanocode_sync::stream::unfold;
use nanocode_sys::base64::STANDARD;
use std::{cmp::Reverse, io, sync::Arc, time::Duration};

const MIN_MASKED: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Injecting {
    Swap { prefix: &'static str },
    Set,
}

#[must_use]
pub fn masks(value: &str) -> Vec<Vec<u8>> {
    let mut forms = vec![value.as_bytes().to_vec()];
    if let Some((_, token)) = value.trim().rsplit_once([' ', '\t'])
        && token.len() >= 8
    {
        forms.push(token.as_bytes().to_vec());
    }
    let escaped: Vec<Vec<u8>> = forms
        .iter()
        .flat_map(|f| [json_escape(f, true), json_escape(f, false)])
        .collect();
    forms.extend(escaped);
    forms.retain(|f| f.len() >= MIN_MASKED);
    forms.sort_by_key(|f| Reverse(f.len()));
    forms.dedup();
    forms
}

fn json_escape(bytes: &[u8], slash: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'"' => out.extend_from_slice(b"\\\""),
            b'/' if slash => out.extend_from_slice(b"\\/"),
            0..=0x1f => out.extend_from_slice(format!("\\u{b:04x}").as_bytes()),
            _ => out.push(b),
        }
    }
    out
}

pub fn mask(bytes: &mut [u8], forms: &[Vec<u8>]) {
    bytes.copy_from_slice(&Redactions::stars(forms).redact(bytes));
}

#[derive(Clone, Default)]
pub struct Redactions {
    pairs: Arc<[(Vec<u8>, Vec<u8>)]>,
}

impl Redactions {
    pub fn new(pairs: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>) -> Self {
        let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = pairs
            .into_iter()
            .filter(|(v, _)| v.len() >= MIN_MASKED)
            .collect();
        let escaped: Vec<_> = pairs
            .iter()
            .flat_map(|(v, r)| [true, false].map(|s| (json_escape(v, s), json_escape(r, s))))
            .filter(|(v, _)| !pairs.iter().any(|(raw, _)| raw == v))
            .collect();
        pairs.extend(escaped);
        Self::longest_first(pairs)
    }

    #[must_use]
    pub fn masking(value: &str) -> Self {
        Self::stars(&masks(value))
    }

    fn stars(forms: &[Vec<u8>]) -> Self {
        Self::longest_first(
            forms
                .iter()
                .map(|f| (f.clone(), vec![b'*'; f.len()]))
                .collect(),
        )
    }

    fn longest_first(mut pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Self {
        pairs.sort_by_key(|(v, _)| Reverse(v.len()));
        pairs.dedup_by(|a, b| a.0 == b.0);
        Self {
            pairs: pairs.into(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    #[must_use]
    pub fn redact(&self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        let mut at = 0;
        'scan: while at < bytes.len() {
            for (value, replacement) in self.pairs.iter() {
                if bytes[at..].starts_with(value) {
                    out.extend_from_slice(replacement);
                    at += value.len();
                    continue 'scan;
                }
            }
            out.push(bytes[at]);
            at += 1;
        }
        out
    }

    fn held(&self, bytes: &[u8]) -> usize {
        self.pairs
            .iter()
            .filter_map(|(v, _)| {
                (1..v.len().min(bytes.len() + 1))
                    .rev()
                    .find(|&len| bytes.ends_with(&v[..len]))
            })
            .max()
            .unwrap_or(0)
    }
}

#[derive(Default)]
pub struct Masker {
    redactions: Redactions,
    carry: Vec<u8>,
}

impl Masker {
    #[must_use]
    pub fn new(forms: &[Vec<u8>]) -> Self {
        Self::replacing(Redactions::stars(forms))
    }

    #[must_use]
    pub const fn replacing(redactions: Redactions) -> Self {
        Self {
            redactions,
            carry: Vec::new(),
        }
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<u8> {
        self.carry.extend_from_slice(data);
        self.carry = self.redactions.redact(&self.carry);
        let keep = self.redactions.held(&self.carry);
        self.carry.drain(..self.carry.len() - keep).collect()
    }

    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.carry)
    }
}

#[must_use]
pub fn substitute(
    headers: &mut HeaderMap,
    secrets: &[&Secret],
    injecting: Injecting,
) -> Redactions {
    let prefix = match injecting {
        Injecting::Set => {
            for s in secrets {
                if let (Ok(name), Ok(mut val)) = (
                    HeaderName::try_from(s.header.as_str()),
                    HeaderValue::try_from(s.value.as_str()),
                ) {
                    val.set_sensitive(true);
                    headers.insert(name, val);
                }
            }
            let forms: Vec<Vec<u8>> = secrets.iter().flat_map(|s| masks(&s.value)).collect();
            return Redactions::stars(&forms);
        }
        Injecting::Swap { prefix } => prefix,
    };
    let mut names: Vec<HeaderName> = secrets
        .iter()
        .filter_map(|s| HeaderName::try_from(s.header.as_str()).ok())
        .collect();
    names.dedup();
    let mut written = Vec::new();
    for name in names {
        let own: Vec<&Secret> = secrets
            .iter()
            .copied()
            .filter(|s| s.header.eq_ignore_ascii_case(name.as_str()))
            .collect();
        let Some(current) = headers
            .get(&name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
        else {
            continue;
        };
        let replaced = swap(&current, &own, prefix).or_else(|| {
            let encoded = current
                .strip_prefix("Basic ")
                .filter(|_| name == header::AUTHORIZATION)?
                .trim();
            let decoded = String::from_utf8(STANDARD.decode(encoded).ok()?).ok()?;
            let payload = STANDARD.encode(swap(&decoded, &own, prefix)?);
            written.push((payload.clone(), encoded.to_owned()));
            Some(format!("Basic {payload}"))
        });
        if let Some(replaced) = replaced
            && let Ok(mut value) = HeaderValue::try_from(replaced.as_str())
        {
            value.set_sensitive(true);
            headers.insert(name, value);
            written.push((replaced, current));
        }
    }
    Redactions::new(
        secrets
            .iter()
            .map(|s| (s.value.as_str(), s.placeholder.as_str()))
            .chain(written.iter().map(|(s, o)| (s.as_str(), o.as_str())))
            .map(|(v, o)| (v.as_bytes().to_vec(), o.as_bytes().to_vec())),
    )
}

pub(crate) fn headers(headers: &mut HeaderMap, pairs: &Redactions) {
    for value in headers.values_mut() {
        let redacted = pairs.redact(value.as_bytes());
        if redacted != value.as_bytes()
            && let Ok(clean) = HeaderValue::from_bytes(&redacted)
        {
            *value = clean;
        }
    }
}

pub(crate) fn reason(reason: &mut Option<String>, pairs: &Redactions) {
    let Some(text) = reason.as_deref() else {
        return;
    };
    let redacted = pairs.redact(text.as_bytes());
    if redacted == text.as_bytes() {
        return;
    }
    let printable = redacted
        .iter()
        .all(|b| matches!(b, b'\t' | b' ' | b'!'..=b'~' | 0x80..));
    *reason = String::from_utf8(redacted).ok().filter(|_| printable);
}

pub(crate) fn body(inner: Incoming, pairs: Redactions, idle: Duration) -> BodyStream {
    let start = (Some(inner), Masker::replacing(pairs.clone()));
    Box::pin(unfold(start, move |(mut stream, mut masker)| {
        let pairs = pairs.clone();
        async move {
            loop {
                let Some(inner) = stream.as_mut() else {
                    let carry = masker.finish();
                    return (!carry.is_empty())
                        .then(|| (Ok(Bytes::from(pairs.redact(&carry))), (None, masker)));
                };
                let Ok(next) = timeout(idle, inner.chunk()).await else {
                    let err = io::Error::other("the host sent nothing in time");
                    return Some((Err(err.into()), (None, Masker::default())));
                };
                let data = match next {
                    Ok(None) => {
                        stream = None;
                        continue;
                    }
                    Err(error) => return Some((Err(error.into()), (None, Masker::default()))),
                    Ok(Some(data)) => data,
                };
                if pairs.is_empty() {
                    return Some((Ok(data), (stream, masker)));
                }
                let out = masker.push(&data);
                if !out.is_empty() {
                    return Some((Ok(Bytes::from(out)), (stream, masker)));
                }
            }
        }
    }))
}

fn swap(text: &str, secrets: &[&Secret], prefix: &str) -> Option<String> {
    let (mut out, mut rest, mut changed) = (String::with_capacity(text.len()), text, false);
    while let Some(at) = rest.find(prefix) {
        out.push_str(&rest[..at]);
        let after = &rest[at + prefix.len()..];
        let len = after
            .bytes()
            .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
            .count();
        let token = &rest[at..at + prefix.len() + len];
        match secrets.iter().find(|s| s.placeholder == token) {
            Some(s) => {
                out.push_str(&s.value);
                changed = true;
            }
            None => out.push_str(token),
        }
        rest = &after[len..];
    }
    out.push_str(rest);
    changed.then_some(out)
}
