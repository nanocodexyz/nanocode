use crate::egress::{
    address::host_matches,
    sim::{Mutation, mutated},
};
use serde::{Deserialize, Serialize};

const FRAMING: [&str; 9] = [
    "connection",
    "content-length",
    "host",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
];

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Credential {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub secrets: Vec<Secret>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Secret {
    pub header: String,
    pub hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    pub placeholder: String,
    pub value: String,
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = if mutated(Mutation::DebugShowsValue) {
            self.value.as_str()
        } else {
            "<redacted>"
        };
        f.debug_struct("Secret")
            .field("header", &self.header)
            .field("hosts", &self.hosts)
            .field("name", &self.name)
            .field("paths", &self.paths)
            .field("placeholder", &self.placeholder)
            .field("value", &value)
            .finish()
    }
}

pub const EXACT_PATH: &str = "$";

#[must_use]
pub fn valid_path(entry: &str) -> bool {
    let path = entry.strip_suffix(EXACT_PATH).unwrap_or(entry);
    path == "/"
        || path.strip_prefix('/').is_some_and(|rest| {
            rest.split('/').all(|s| {
                !s.is_empty()
                    && s != "."
                    && s != ".."
                    && s.bytes()
                        .all(|b| b.is_ascii_graphic() && !b"$%;?#\\".contains(&b))
            })
        })
}

fn plain_segment(segment: &str) -> bool {
    if segment.is_empty() || segment.contains('\\') {
        return false;
    }
    let hex = |b: u8| char::from(b).to_digit(16);
    let mut bytes = segment.bytes();
    let mut out = Vec::with_capacity(segment.len());
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let (Some(hi), Some(lo)) = (bytes.next().and_then(hex), bytes.next().and_then(hex))
            else {
                return false;
            };
            out.push((hi * 16 + lo) as u8);
        } else {
            out.push(b);
        }
    }
    let name = out.split(|&b| b == b';').next().unwrap_or_default();
    !out.iter().any(|b| b"/\\%".contains(b)) && name != b"." && name != b".."
}

#[must_use]
pub fn path_reached(paths: &[String], target: &str) -> bool {
    if paths.is_empty() || mutated(Mutation::PathsIgnored) {
        return true;
    }
    let raw = target.split(['?', '#']).next().unwrap_or_default();
    let Some(rest) = raw.strip_prefix('/') else {
        return false;
    };
    let last = rest.split('/').count() - 1;
    if !mutated(Mutation::AmbiguityIgnored)
        && !rest
            .split('/')
            .enumerate()
            .all(|(i, s)| (i == last && s.is_empty()) || plain_segment(s))
    {
        return false;
    }
    let path = raw.to_ascii_lowercase();
    paths.iter().filter(|e| valid_path(e)).any(|entry| {
        let entry = entry.to_ascii_lowercase();
        if let Some(exact) = entry.strip_suffix(EXACT_PATH) {
            return path == exact;
        }
        let prefix = entry.strip_suffix('/').unwrap_or(&entry);
        path.strip_prefix(prefix).is_some_and(|rest| {
            rest.is_empty() || rest.starts_with('/') || rest.starts_with(".git/") || rest == ".git"
        })
    })
}

impl Grant {
    #[must_use]
    pub fn invalid_path(&self) -> Option<&str> {
        self.secrets
            .iter()
            .flat_map(|s| &s.paths)
            .find(|e| !valid_path(e))
            .map(String::as_str)
    }

    #[must_use]
    pub fn bound(&self, host: &str, path: &str) -> Vec<&Secret> {
        self.secrets
            .iter()
            .filter(|s| s.injects(host) && s.reaches(path))
            .collect()
    }

    #[must_use]
    pub fn set(&self, host: &str, path: &str) -> Vec<&Secret> {
        self.secrets
            .iter()
            .filter(|s| s.sets(host) && s.reaches(path))
            .take(1)
            .collect()
    }
}

impl Secret {
    #[must_use]
    pub fn reaches(&self, path: &str) -> bool {
        path_reached(&self.paths, path)
    }

    #[must_use]
    pub fn binds(&self, host: &str) -> Option<&str> {
        self.hosts
            .iter()
            .find(|p| binds(p, host))
            .map(String::as_str)
    }

    #[must_use]
    pub fn injects(&self, host: &str) -> bool {
        !self.header.is_empty() && !framing(&self.header) && self.binds(host).is_some()
    }

    #[must_use]
    pub fn sets(&self, host: &str) -> bool {
        !self.header.is_empty()
            && self
                .header
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
            && !self.value.bytes().any(|c| matches!(c, b'\r' | b'\n' | 0))
            && self
                .hosts
                .iter()
                .any(|p| !p.is_empty() && host_matches(p, host))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ca {
    pub cert: String,
    pub key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub callers: Vec<Calls>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Calls {
    pub called: Vec<Called>,
    pub caller: Credential,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Called {
    pub host: String,
    pub intercepted: bool,
    pub port: i32,
    pub refused: bool,
    pub requests: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
}

#[must_use]
pub fn binds(pattern: &str, host: &str) -> bool {
    !pattern.starts_with("*.") && host_matches(pattern, host)
}

#[must_use]
pub fn framing(header: &str) -> bool {
    let header = header.to_ascii_lowercase();
    FRAMING.contains(&header.as_str()) || header.starts_with("proxy-")
}

#[must_use]
pub fn valid_header(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !framing(name)
}

#[must_use]
pub fn valid_host(pattern: &str) -> bool {
    pattern.len() <= 253
        && pattern.contains('.')
        && pattern.parse::<std::net::Ipv4Addr>().is_err()
        && pattern.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        && !pattern
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_digit()))
}

#[must_use]
pub fn normalize_hosts<'a>(
    hosts: impl IntoIterator<Item = &'a str>,
    most: usize,
) -> Option<Vec<String>> {
    let mut hosts: Vec<String> = hosts
        .into_iter()
        .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
        .collect();
    hosts.sort();
    hosts.dedup();
    (!hosts.is_empty() && hosts.len() <= most && hosts.iter().all(|h| valid_host(h)))
        .then_some(hosts)
}
