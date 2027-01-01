#[cfg(feature = "format-idna")]
use std::ops::RangeInclusive;
use std::{
    error::Error,
    net::{Ipv4Addr, Ipv6Addr},
};

use serde_json::Value;
#[cfg(feature = "format-idna")]
use unicode_normalization::UnicodeNormalization;

use crate::{regex::Regex, uri};

#[derive(Clone, Copy)]
pub struct Format {
    pub name: &'static str,
    pub func: fn(v: &Value) -> Result<(), Box<dyn Error>>,
}

pub(crate) fn get_format(name: &str) -> Option<Format> {
    let (name, func): (&'static str, fn(&Value) -> Result<(), Box<dyn Error>>) = match name {
        "regex" => ("regex", |v| {
            check_str(v, |s| Regex::new(s).map(|_| ()).map_err(Into::into))
        }),
        "ipv4" => ("ipv4", |v| {
            check_str(v, |s| s.parse::<Ipv4Addr>().map(|_| ()).map_err(Into::into))
        }),
        "ipv6" => ("ipv6", |v| {
            check_str(v, |s| s.parse::<Ipv6Addr>().map(|_| ()).map_err(Into::into))
        }),
        "hostname" => ("hostname", |v| {
            check_bool(v, is_valid_hostname, "invalid hostname")
        }),
        "idn-hostname" => ("idn-hostname", |v| {
            check_bool(v, is_valid_idn_hostname, "invalid IDN hostname")
        }),
        "email" => ("email", |v| check_bool(v, is_valid_email, "invalid email")),
        "idn-email" => ("idn-email", |v| {
            check_bool(v, is_valid_idn_email, "invalid IDN email")
        }),
        "date" => ("date", |v| check_str(v, check_date)),
        "time" => ("time", |v| check_str(v, check_time)),
        "date-time" => ("date-time", |v| check_str(v, check_date_time)),
        "duration" => ("duration", |v| {
            check_bool(v, is_valid_duration, "invalid duration")
        }),
        "json-pointer" => ("json-pointer", |v| check_str(v, check_json_pointer)),
        "relative-json-pointer" => ("relative-json-pointer", |v| {
            check_str(v, check_relative_json_pointer)
        }),
        "uuid" => ("uuid", |v| check_str(v, check_uuid)),
        "uri" => ("uri", |v| {
            check_str(v, |s| {
                if !uri::parse(s, uri::Syntax::UriReference)?.has_scheme {
                    return Err("relative url".into());
                }
                Ok(())
            })
        }),
        "iri" => ("iri", |v| {
            check_str(v, |s| {
                uri::parse(s, uri::Syntax::Iri)
                    .map(|_| ())
                    .map_err(Into::into)
            })
        }),
        "uri-reference" => ("uri-reference", |v| {
            check_str(v, |s| {
                uri::parse(s, uri::Syntax::UriReference)
                    .map(|_| ())
                    .map_err(Into::into)
            })
        }),
        "iri-reference" => ("iri-reference", |v| {
            check_str(v, |s| {
                uri::parse(s, uri::Syntax::IriReference)
                    .map(|_| ())
                    .map_err(Into::into)
            })
        }),
        "uri-template" => ("uri-template", |v| {
            check_bool(v, is_valid_uri_template, "invalid URI template")
        }),
        _ => return None,
    };
    Some(Format { name, func })
}

pub(crate) fn validate_legacy_hostname(v: &Value) -> Result<(), Box<dyn Error>> {
    check_bool(v, is_valid_ascii_hostname, "invalid hostname")
}

fn check_str(
    v: &Value,
    f: impl FnOnce(&str) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    match v {
        Value::String(s) => f(s),
        _ => Ok(()),
    }
}

fn check_bool(v: &Value, f: fn(&str) -> bool, msg: &'static str) -> Result<(), Box<dyn Error>> {
    check_str(v, |s| if f(s) { Ok(()) } else { Err(msg.into()) })
}

fn matches_char(s: &str, index: usize, ch: char) -> bool {
    s.is_char_boundary(index) && s[index..].starts_with(ch)
}

fn check_date(s: &str) -> Result<(), Box<dyn Error>> {
    if s.len() != 10 {
        return Err("must be 10 characters long".into());
    }
    if !matches_char(s, 4, '-') || !matches_char(s, 7, '-') {
        return Err("missing hyphen in correct place".into());
    }
    let mut ymd = s.splitn(3, '-').filter_map(|t| t.parse::<usize>().ok());
    let (Some(y), Some(m), Some(d)) = (ymd.next(), ymd.next(), ymd.next()) else {
        return Err("non-positive year/month/day".into());
    };
    if !matches!(m, 1..=12) {
        return Err(format!("{m} months in year").into());
    }
    if !matches!(d, 1..=31) {
        return Err(format!("{d} days in month").into());
    }
    match m {
        2 => {
            let feb_days = if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) {
                29
            } else {
                28
            };
            if d > feb_days {
                return Err(format!("february has {feb_days} days only").into());
            }
        }
        4 | 6 | 9 | 11 if d > 30 => return Err("month has 30 days only".into()),
        _ => {}
    }
    Ok(())
}

fn check_time(mut str: &str) -> Result<(), Box<dyn Error>> {
    if str.len() < 9 {
        return Err("less than 9 characters long".into());
    }
    if !matches_char(str, 2, ':') || !matches_char(str, 5, ':') {
        return Err("missing colon in correct place".into());
    }
    if !str.is_char_boundary(8) {
        return Err("contains non-ascii char".into());
    }
    let mut hms = str[..8]
        .splitn(3, ':')
        .filter_map(|t| t.parse::<usize>().ok());
    let (Some(mut h), Some(mut m), Some(s)) = (hms.next(), hms.next(), hms.next()) else {
        return Err("non-positive hour/min/sec".into());
    };
    if h > 23 || m > 59 || s > 60 {
        return Err("hour/min/sec out of range".into());
    }
    str = &str[8..];
    if let Some(rem) = str.strip_prefix('.') {
        let n = rem.chars().take_while(char::is_ascii_digit).count();
        if n == 0 {
            return Err("no digits in second fraction".into());
        }
        str = &rem[n..];
    }
    if str != "z" && str != "Z" {
        if str.len() != 6 {
            return Err("offset must be 6 characters long".into());
        }
        let sign: isize = match str.as_bytes()[0] {
            b'+' => -1,
            b'-' => 1,
            _ => return Err("offset must begin with plus/minus".into()),
        };
        str = &str[1..];
        if !matches_char(str, 2, ':') {
            return Err("missing colon in offset at correct place".into());
        }
        let mut zhm = str.splitn(2, ':').filter_map(|t| t.parse::<usize>().ok());
        let (Some(zh), Some(zm)) = (zhm.next(), zhm.next()) else {
            return Err("non-positive hour/min in offset".into());
        };
        if zh > 23 || zm > 59 {
            return Err("hour/min in offset out of range".into());
        }
        let mut hm = (h * 60 + m) as isize + sign * (zh * 60 + zm) as isize;
        if hm < 0 {
            hm += 24 * 60;
        }
        (h, m) = ((hm as usize) / 60, (hm as usize) % 60);
    }
    if !(s < 60 || (h == 23 && m == 59)) {
        return Err("invalid leap second".into());
    }
    Ok(())
}

fn check_date_time(s: &str) -> Result<(), Box<dyn Error>> {
    if s.len() < 20 {
        return Err("less than 20 characters long".into());
    }
    if !s.is_char_boundary(10) || !s[10..].starts_with(['t', 'T']) {
        return Err("11th character must be t or T".into());
    }
    check_date(&s[..10]).map_err(|e| format!("invalid date element: {e}"))?;
    check_time(&s[11..]).map_err(|e| format!("invalid time element: {e}"))?;
    Ok(())
}

fn check_json_pointer(s: &str) -> Result<(), Box<dyn Error>> {
    if s.is_empty() {
        return Ok(());
    }
    if !s.starts_with('/') {
        return Err("not starting with slash".into());
    }
    for token in s.split('/').skip(1) {
        let mut chars = token.chars();
        while let Some(ch) = chars.next() {
            if ch == '~' {
                if !matches!(chars.next(), Some('0' | '1')) {
                    return Err("~ must be followed by 0 or 1".into());
                }
            } else if !matches!(ch, '\x00'..='\x2E' | '\x30'..='\x7D' | '\x7F'..='\u{10FFFF}') {
                return Err("contains disallowed character".into());
            }
        }
    }
    Ok(())
}

fn check_relative_json_pointer(s: &str) -> Result<(), Box<dyn Error>> {
    let n = s.chars().take_while(char::is_ascii_digit).count();
    if n == 0 {
        return Err("must start with non-negative integer".into());
    }
    if n > 1 && s.starts_with('0') {
        return Err("starts with zero".into());
    }
    let rem = &s[n..];
    if rem == "#" {
        return Ok(());
    }
    check_json_pointer(rem).map_err(|e| format!("invalid json-pointer element: {e}").into())
}

fn check_uuid(s: &str) -> Result<(), Box<dyn Error>> {
    const HEX_GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
    let mut i = 0;
    for group in s.split('-') {
        if i >= HEX_GROUPS.len() {
            return Err("more than 5 elements".into());
        }
        if group.len() != HEX_GROUPS[i] {
            return Err(format!(
                "element {} must be {} characters long",
                i + 1,
                HEX_GROUPS[i]
            )
            .into());
        }
        if let Some(ch) = group.chars().find(|c| !c.is_ascii_hexdigit()) {
            return Err(format!("non-hex character {ch:?}").into());
        }
        i += 1;
    }
    if i != HEX_GROUPS.len() {
        return Err("must have 5 elements".into());
    }
    Ok(())
}

const fn consume_pct(bytes: &[u8], i: &mut usize) -> bool {
    if *i + 2 < bytes.len()
        && bytes[*i + 1].is_ascii_hexdigit()
        && bytes[*i + 2].is_ascii_hexdigit()
    {
        *i += 3;
        true
    } else {
        false
    }
}

const fn parse_varchar(bytes: &[u8], i: &mut usize) -> bool {
    let start = *i;
    while *i < bytes.len() {
        if bytes[*i].is_ascii_alphanumeric() || bytes[*i] == b'_' {
            *i += 1;
        } else if bytes[*i] == b'%' {
            if !consume_pct(bytes, i) {
                return false;
            }
        } else {
            break;
        }
    }
    *i > start
}

const fn parse_varspec(bytes: &[u8], i: &mut usize) -> bool {
    if !parse_varchar(bytes, i) {
        return false;
    }
    while *i < bytes.len() && bytes[*i] == b'.' {
        *i += 1;
        if !parse_varchar(bytes, i) {
            return false;
        }
    }
    if *i < bytes.len() {
        match bytes[*i] {
            b':' => {
                *i += 1;
                if *i >= bytes.len() || !bytes[*i].is_ascii_digit() || bytes[*i] == b'0' {
                    return false;
                }
                *i += 1;
                let mut digits = 1;
                while *i < bytes.len() && bytes[*i].is_ascii_digit() && digits < 4 {
                    *i += 1;
                    digits += 1;
                }
            }
            b'*' => *i += 1,
            _ => {}
        }
    }
    true
}

const fn is_valid_uri_template(template: &str) -> bool {
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                i += 1;
                if i < bytes.len()
                    && matches!(
                        bytes[i],
                        b'+' | b'#'
                            | b'.'
                            | b'/'
                            | b';'
                            | b'?'
                            | b'&'
                            | b'='
                            | b','
                            | b'!'
                            | b'@'
                            | b'|'
                    )
                {
                    i += 1;
                }
                if !parse_varspec(bytes, &mut i) {
                    return false;
                }
                while i < bytes.len() && bytes[i] == b',' {
                    i += 1;
                    if !parse_varspec(bytes, &mut i) {
                        return false;
                    }
                }
                if i >= bytes.len() || bytes[i] != b'}' {
                    return false;
                }
                i += 1;
            }
            b'%' => {
                if !consume_pct(bytes, &mut i) {
                    return false;
                }
            }
            0x00..=0x20 | b'"' | b'\'' | b'<' | b'>' | b'\\' | b'^' | 0x60 | b'|' | b'}' | 0x7F => {
                return false;
            }
            _ => i += 1,
        }
    }
    true
}

fn is_valid_duration(duration: &str) -> bool {
    let bytes = duration.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'P' {
        return false;
    }
    let (mut i, mut has_time, mut has_weeks, mut seen, mut last_date, mut last_time) =
        (1, false, false, 0u8, 0, 0);
    while i < bytes.len() {
        if bytes[i] == b'T' {
            if has_time {
                return false;
            }
            has_time = true;
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start || i == bytes.len() {
            return false;
        }
        let unit = bytes[i];
        if !has_time {
            let Some(idx) = b"YMWD".iter().position(|&u| u == unit) else {
                return false;
            };
            if (unit == b'W' && seen != 0) || (unit != b'W' && has_weeks) {
                return false;
            }
            has_weeks |= unit == b'W';
            if idx < last_date || seen & (1 << idx) != 0 {
                return false;
            }
            seen |= 1 << idx;
            last_date = idx;
        } else {
            let Some(idx) = b"HMS".iter().position(|&u| u == unit) else {
                return false;
            };
            if idx < last_time || seen & (1 << (idx + 4)) != 0 {
                return false;
            }
            seen |= 1 << (idx + 4);
            last_time = idx;
        }
        i += 1;
    }
    seen != 0
        && (!has_time || seen & 0x70 != 0)
        && !(seen & 1 != 0 && seen & 8 != 0 && seen & 2 == 0)
        && !(seen & 16 != 0 && seen & 64 != 0 && seen & 32 == 0)
}

fn address_domain(address: &str) -> Option<&str> {
    let (display, email) = match address.rsplit_once(" <") {
        Some((left, right)) => (left.trim(), right.trim().strip_suffix('>')?),
        None => ("", address),
    };
    let (local, domain) = email.rsplit_once('@')?;
    if (display.is_empty() && local.starts_with('<')) || local.is_empty() || local.len() > 64 {
        return None;
    }
    let valid_local = if local.starts_with('"') && local.ends_with('"') {
        local.len() > 2 && is_quoted_content(&local[1..local.len() - 1])
    } else {
        local.split('.').all(is_atom)
    };
    if !valid_local || domain.is_empty() || domain.len() > 254 {
        return None;
    }
    let valid_domain = if domain.starts_with('[') && domain.ends_with(']') {
        domain[1..domain.len() - 1]
            .chars()
            .all(|c| matches!(c, '\x21'..='\x5A' | '\x5E'..='\x7E') || is_encoded_non_ascii(c))
    } else {
        domain.split('.').all(|l| {
            l.starts_with(char::is_alphanumeric)
                && l.ends_with(char::is_alphanumeric)
                && l.len() <= 63
                && is_atom(l)
        })
    };
    valid_domain.then_some(domain)
}

fn is_atom(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|c| {
            c.is_alphanumeric() || "!#$%&'*+-/=?^_\x60{|}~".contains(c) || is_encoded_non_ascii(c)
        })
}

const fn is_encoded_non_ascii(c: char) -> bool {
    let b = (c as u32).to_be_bytes();
    matches!(
        (b[0], b[1], b[2], b[3]),
        (0x00, 0x00, 0xC2..=0xDF, 0x80..=0xBF)
            | (0x00, 0xE0, 0xA0..=0xBF, 0x80..=0xBF)
            | (0x00, 0xE1..=0xEC, 0x80..=0xBF, 0x80..=0xBF)
            | (0x00, 0xED, 0x80..=0x9F, 0x80..=0xBF)
            | (0x00, 0xEE..=0xEF, 0x80..=0xBF, 0x80..=0xBF)
            | (0xF0, 0x90..=0xBF, 0x80..=0xBF, 0x80..=0xBF)
            | (0xF1..=0xF3, 0x80..=0xBF, 0x80..=0xBF, 0x80..=0xBF)
            | (0xF4, 0x80..=0x8F, 0x80..=0xBF, 0x80..=0xBF)
    )
}

fn is_quoted_content(text: &str) -> bool {
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if !chars.next().is_some_and(|n| matches!(n, '\x21'..='\x7E')) {
                return false;
            }
        } else if !(c == ' '
            || c == '\t'
            || matches!(c, '\x21' | '\x23'..='\x5B' | '\x5D'..='\x7E')
            || is_encoded_non_ascii(c))
        {
            return false;
        }
    }
    true
}

fn validate_email_domain(domain: &str, check_host: fn(&str) -> bool) -> bool {
    if let Some(ip) = domain.strip_prefix('[').and_then(|d| d.strip_suffix(']')) {
        if let Some(v6) = ip.strip_prefix("IPv6:") {
            v6.parse::<Ipv6Addr>().is_ok()
        } else {
            ip.parse::<Ipv4Addr>().is_ok()
        }
    } else {
        check_host(domain)
    }
}

fn is_valid_email_impl(email: &str, check_host: fn(&str) -> bool, allow_idn: bool) -> bool {
    if let Some(domain) = address_domain(email) {
        return validate_email_domain(domain, check_host);
    }
    if !allow_idn || email.is_ascii() {
        return false;
    }
    let masked: String = email
        .chars()
        .map(|c| if c.is_ascii() { c } else { 'a' })
        .collect();
    if address_domain(&masked).is_none() {
        return false;
    }
    email
        .rsplit_once('@')
        .is_some_and(|(_, domain)| validate_email_domain(domain, check_host))
}

fn is_valid_email(email: &str) -> bool {
    is_valid_email_impl(email, is_valid_hostname, false)
}

fn is_valid_idn_email(email: &str) -> bool {
    is_valid_email_impl(email, is_valid_idn_hostname, true)
}

fn is_valid_ascii_hostname(hostname: &str) -> bool {
    let bytes = hostname.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 253
        && !bytes.ends_with(b".")
        && bytes.split(|&b| b == b'.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with(b"-")
                && !l.ends_with(b"-")
                && l.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        })
}

fn is_valid_hostname(hostname: &str) -> bool {
    if !is_valid_ascii_hostname(hostname) {
        return false;
    }
    for label in hostname.as_bytes().split(|&b| b == b'.') {
        let is_puny = label.starts_with(b"xn--");
        if label.len() >= 4 && label[2] == b'-' && label[3] == b'-' && !is_puny {
            return false;
        }
        if is_puny {
            let payload = std::str::from_utf8(&label[4..]).expect("ASCII label");
            let Some(decoded) = nanocode_url::punycode::decode(payload) else {
                return false;
            };
            #[cfg(feature = "format-idna")]
            if !validate_unicode_label(&decoded) {
                return false;
            }
            #[cfg(not(feature = "format-idna"))]
            let _ = decoded;
        }
    }
    true
}

#[cfg(not(feature = "format-idna"))]
fn is_valid_idn_hostname(hostname: &str) -> bool {
    is_valid_hostname(hostname)
}

#[cfg(feature = "format-idna")]
mod idna {
    use super::*;

    #[derive(Clone, Copy, Eq, PartialEq)]
    enum Category {
        Other,
        Letter,
        NonspacingMark,
        SpacingMark,
        EnclosingMark,
        DecimalNumber,
    }

    const PAGE_INDEX: &[u8] = include_bytes!("unicode-index.bin");
    const CATEGORIES: &[u8] = include_bytes!("unicode-categories.bin");
    const IDN_FULL_STOPS: [char; 4] = ['.', '\u{3002}', '\u{FF0E}', '\u{FF61}'];
    const IDN_IGNORED: [char; 5] = ['\u{AD}', '\u{34F}', '\u{200B}', '\u{2060}', '\u{FEFF}'];
    const VIRAMAS: &[char] = &[
        '\u{094D}',
        '\u{09CD}',
        '\u{0A4D}',
        '\u{0ACD}',
        '\u{0B4D}',
        '\u{0BCD}',
        '\u{0C4D}',
        '\u{0CCD}',
        '\u{0D4D}',
        '\u{0DCA}',
        '\u{0E3A}',
        '\u{0F84}',
        '\u{1039}',
        '\u{1714}',
        '\u{1734}',
        '\u{17D2}',
        '\u{1A60}',
        '\u{1B44}',
        '\u{1BAA}',
        '\u{1BF2}',
        '\u{1BF3}',
        '\u{2D7F}',
        '\u{A806}',
        '\u{A8C4}',
        '\u{A953}',
        '\u{ABED}',
        '\u{10A3F}',
        '\u{11046}',
        '\u{1107F}',
        '\u{110B9}',
        '\u{11133}',
        '\u{111C0}',
        '\u{11235}',
        '\u{112EA}',
        '\u{1134D}',
        '\u{11442}',
        '\u{114C2}',
        '\u{115BF}',
        '\u{1163F}',
        '\u{116B6}',
        '\u{1172B}',
        '\u{11839}',
        '\u{119E0}',
        '\u{11A34}',
        '\u{11A47}',
        '\u{11A99}',
        '\u{11C3F}',
        '\u{11D44}',
        '\u{11D45}',
        '\u{11D97}',
    ];
    const RIGHT_TO_LEFT: &[RangeInclusive<char>] = &[
        '\u{590}'..='\u{8FF}',
        '\u{FB1D}'..='\u{FDFF}',
        '\u{FE70}'..='\u{FEFF}',
        '\u{10800}'..='\u{10FFF}',
        '\u{1E800}'..='\u{1EFFF}',
        '\u{200F}'..='\u{200F}',
        '\u{61C}'..='\u{61C}',
    ];
    const ARABIC_LETTERS: &[RangeInclusive<char>] = &[
        '\u{620}'..='\u{64A}',
        '\u{66E}'..='\u{6D3}',
        '\u{6FA}'..='\u{6FF}',
        '\u{750}'..='\u{77F}',
    ];
    const ARABIC_NUMBERS: &[RangeInclusive<char>] = &[
        '\u{600}'..='\u{605}',
        '\u{660}'..='\u{669}',
        '\u{66B}'..='\u{66C}',
        '\u{6DD}'..='\u{6DD}',
        '\u{8E2}'..='\u{8E2}',
        '\u{10E60}'..='\u{10E7E}',
    ];
    const EUROPEAN_NUMBERS: &[RangeInclusive<char>] = &['0'..='9', '\u{6F0}'..='\u{6F9}'];

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Dir {
        Left,
        Right,
        ArabicNum,
        EuropeanNum,
        Mark,
        Neutral,
    }

    fn category(value: char) -> Category {
        let cp = value as usize;
        let Some(&page) = PAGE_INDEX.get(cp >> 7) else {
            return Category::Other;
        };
        match CATEGORIES[usize::from(page) * 128 + (cp & 127)] {
            0 => Category::Other,
            1 => Category::Letter,
            2 => Category::NonspacingMark,
            3 => Category::SpacingMark,
            4 => Category::EnclosingMark,
            5 => Category::DecimalNumber,
            c => unreachable!("invalid Unicode category {c}"),
        }
    }

    fn in_ranges(ranges: &[RangeInclusive<char>], v: char) -> bool {
        ranges.iter().any(|r| r.contains(&v))
    }

    fn direction(v: char) -> Dir {
        if in_ranges(ARABIC_NUMBERS, v) {
            return Dir::ArabicNum;
        }
        if in_ranges(EUROPEAN_NUMBERS, v) {
            return Dir::EuropeanNum;
        }
        match category(v) {
            Category::NonspacingMark | Category::EnclosingMark => Dir::Mark,
            _ if in_ranges(RIGHT_TO_LEFT, v) => Dir::Right,
            Category::Letter | Category::SpacingMark | Category::DecimalNumber => Dir::Left,
            Category::Other => Dir::Neutral,
        }
    }

    pub(super) fn validate_unicode_label(label: &str) -> bool {
        let mut chars = label.chars().peekable();
        if chars.peek().is_some_and(|&c| {
            matches!(
                category(c),
                Category::SpacingMark | Category::NonspacingMark | Category::EnclosingMark
            )
        }) {
            return false;
        }
        let (mut prev, mut katakana_dot, mut cjk, mut arabic_d, mut ext_arabic_d) =
            (None, false, false, false, false);
        while let Some(c) = chars.next() {
            match c {
                '\u{200D}' if !prev.is_some_and(|p| VIRAMAS.contains(&p)) => return false,
                '\u{00B7}' if prev != Some('l') || chars.peek() != Some(&'l') => return false,
                '\u{0375}'
                    if !chars
                        .peek()
                        .is_some_and(|n| ('\u{0370}'..='\u{03FF}').contains(n)) =>
                {
                    return false;
                }
                '\u{05F3}' | '\u{05F4}'
                    if !prev.is_some_and(|p| ('\u{0590}'..='\u{05FF}').contains(&p)) =>
                {
                    return false;
                }
                '\u{30FB}' => katakana_dot = true,
                '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' | '\u{4E00}'..='\u{9FFF}' => {
                    cjk = true;
                }
                '\u{0660}'..='\u{0669}' => arabic_d = true,
                '\u{06F0}'..='\u{06F9}' => ext_arabic_d = true,
                '\u{0640}' | '\u{07FA}' | '\u{302E}' | '\u{302F}' | '\u{3031}' | '\u{3032}'
                | '\u{3033}' | '\u{3034}' | '\u{3035}' | '\u{303B}' => return false,
                '\u{200C}' | '\u{200D}' | '\u{00B7}' | '\u{0375}' | '\u{05F3}' | '\u{05F4}'
                | '\u{06FD}' | '\u{06FE}' | '\u{0F0B}' | '\u{3007}' => {}
                other
                    if !other.is_ascii()
                        && !matches!(
                            category(other),
                            Category::Letter
                                | Category::NonspacingMark
                                | Category::SpacingMark
                                | Category::DecimalNumber
                        ) =>
                {
                    return false;
                }
                _ => {}
            }
            prev = Some(c);
        }
        !((katakana_dot && !cjk) || (arabic_d && ext_arabic_d))
    }

    fn satisfies_bidi_rule(label: &str) -> bool {
        let dirs: Vec<Dir> = label.chars().map(direction).collect();
        let Some(first) = dirs.first() else {
            return true;
        };
        let last = dirs.iter().rev().find(|d| **d != Dir::Mark);
        match first {
            Dir::Right => {
                !dirs.contains(&Dir::Left)
                    && matches!(last, Some(Dir::Right | Dir::ArabicNum | Dir::EuropeanNum))
                    && !(dirs.contains(&Dir::ArabicNum) && dirs.contains(&Dir::EuropeanNum))
            }
            Dir::Left => {
                !dirs
                    .iter()
                    .any(|d| matches!(d, Dir::Right | Dir::ArabicNum))
                    && matches!(last, Some(Dir::Left | Dir::EuropeanNum))
            }
            _ => false,
        }
    }

    fn joins_arabic(mut chars: impl Iterator<Item = char>) -> bool {
        chars
            .find(|&v| category(v) != Category::NonspacingMark)
            .is_some_and(|v| in_ranges(ARABIC_LETTERS, v))
    }

    pub(super) fn is_valid_idn_hostname(hostname: &str) -> bool {
        let kept: String = hostname
            .chars()
            .filter(|v| !IDN_IGNORED.contains(v) && !('\u{FE00}'..='\u{FE0F}').contains(v))
            .collect();
        let unicode_host: String = if kept.is_ascii() {
            kept.to_ascii_lowercase()
        } else {
            kept.nfkc()
                .flat_map(char::to_lowercase)
                .collect::<String>()
                .nfc()
                .collect()
        };
        let mut ascii = String::with_capacity(hostname.len());
        for (i, label) in unicode_host.split(IDN_FULL_STOPS).enumerate() {
            if i > 0 {
                ascii.push('.');
            }
            if label.is_ascii() {
                ascii.push_str(label);
            } else {
                ascii.push_str("xn--");
                let Some(enc) = nanocode_url::punycode::encode(label) else {
                    return false;
                };
                ascii.push_str(&enc);
            }
        }
        if !is_valid_hostname(&ascii) {
            return false;
        }
        let mut labels = Vec::new();
        for label in ascii.split('.') {
            let unicode = match label.strip_prefix("xn--") {
                Some(payload) => match nanocode_url::punycode::decode(payload) {
                    Some(d) if !d.is_ascii() && d.nfc().eq(d.chars()) => d,
                    _ => return false,
                },
                None => label.to_owned(),
            };
            let chars: Vec<char> = unicode.chars().collect();
            let valid_hyphens = chars.first() != Some(&'-')
                && chars.last() != Some(&'-')
                && !(chars.get(2) == Some(&'-') && chars.get(3) == Some(&'-'));
            let valid_zwnj = chars.iter().enumerate().all(|(idx, &v)| {
                v != '\u{200C}'
                    || idx
                        .checked_sub(1)
                        .is_some_and(|p| VIRAMAS.contains(&chars[p]))
                    || (joins_arabic(chars[..idx].iter().rev().copied())
                        && joins_arabic(chars[idx + 1..].iter().copied()))
            });
            if unicode.is_empty()
                || !validate_unicode_label(&unicode)
                || !valid_hyphens
                || !valid_zwnj
            {
                return false;
            }
            labels.push(unicode);
        }
        let bidi = labels.iter().any(|l| {
            l.chars()
                .any(|v| matches!(direction(v), Dir::Right | Dir::ArabicNum))
        });
        !bidi || labels.iter().all(|l| satisfies_bidi_rule(l))
    }
}

#[cfg(feature = "format-idna")]
use idna::{is_valid_idn_hostname, validate_unicode_label};
