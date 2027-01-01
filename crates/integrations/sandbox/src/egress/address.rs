use nanocode_sync::{Atom, Signal};
use std::{
    collections::HashMap,
    error::Error,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str::FromStr,
};

const fn v4(a: u8, b: u8, c: u8, d: u8, bits: u8) -> Cidr {
    Cidr {
        network: IpAddr::V4(Ipv4Addr::new(a, b, c, d)),
        bits,
    }
}

const fn v6(a: u16, b: u16, c: u16, bits: u8) -> Cidr {
    Cidr {
        network: IpAddr::V6(Ipv6Addr::new(a, b, c, 0, 0, 0, 0, 0)),
        bits,
    }
}

pub const SPECIAL: [Cidr; 26] = [
    v4(0, 0, 0, 0, 8),
    v4(10, 0, 0, 0, 8),
    v4(100, 64, 0, 0, 10),
    v4(127, 0, 0, 0, 8),
    v4(169, 254, 0, 0, 16),
    v4(172, 16, 0, 0, 12),
    v4(192, 0, 0, 0, 24),
    v4(192, 0, 2, 0, 24),
    v4(192, 88, 99, 0, 24),
    v4(192, 168, 0, 0, 16),
    v4(198, 18, 0, 0, 15),
    v4(198, 51, 100, 0, 24),
    v4(203, 0, 113, 0, 24),
    v4(224, 0, 0, 0, 4),
    v4(240, 0, 0, 0, 4),
    v6(0x64, 0xff9b, 1, 48),
    v6(0x100, 0, 0, 64),
    v6(0x2001, 0, 0, 23),
    v6(0x2001, 0xdb8, 0, 32),
    v6(0x2002, 0, 0, 16),
    v6(0x3fff, 0, 0, 20),
    v6(0x5f00, 0, 0, 16),
    v6(0xfc00, 0, 0, 7),
    v6(0xfe80, 0, 0, 10),
    v6(0xfec0, 0, 0, 10),
    v6(0xff00, 0, 0, 8),
];

const GLOBAL_UNICAST: Cidr = v6(0x2000, 0, 0, 3);
pub(super) const TAILNET_SUFFIX: &str = ".ts.net";

#[must_use]
pub const fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => !special(IpAddr::V4(v4)),
        IpAddr::V6(v6) => match embedded(v6) {
            Some(v4) => !special(IpAddr::V4(v4)),
            None => GLOBAL_UNICAST.covers(address) && !special(address),
        },
    }
}

const fn special(address: IpAddr) -> bool {
    let mut i = 0;
    while i < SPECIAL.len() {
        if SPECIAL[i].covers(address) {
            return true;
        }
        i += 1;
    }
    false
}

const fn embedded(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    match v6.segments() {
        [0, 0, 0, 0, 0, 0 | 0xffff, hi, lo] | [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => {
            Some(Ipv4Addr::from_bits(((hi as u32) << 16) | lo as u32))
        }
        _ => None,
    }
}

#[must_use]
pub fn reachable(address: IpAddr, deny: &[Cidr]) -> bool {
    is_public(address) && !deny.iter().any(|c| c.contains(address))
}

pub(super) enum Literal {
    Address(IpAddr),
    Name,
    Malformed,
}

pub(super) fn literal(host: &str) -> Literal {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(v6) = bare
        .split_once('%')
        .map_or(bare, |(a, _)| a)
        .parse::<Ipv6Addr>()
    {
        return Literal::Address(IpAddr::V6(v6));
    }
    let parts: Vec<&str> = bare.strip_suffix('.').unwrap_or(bare).split('.').collect();
    fn hex(p: &str) -> Option<&str> {
        p.strip_prefix("0x").or_else(|| p.strip_prefix("0X"))
    }
    if !parts.iter().all(|p| {
        hex(p).map_or_else(
            || !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()),
            |d| d.bytes().all(|b| b.is_ascii_hexdigit()),
        )
    }) {
        return Literal::Name;
    }
    let parsed = (|| {
        let vals = parts
            .iter()
            .map(|p| {
                let (d, r) = match hex(p) {
                    Some(h) => (h, 16),
                    None => match p.strip_prefix('0') {
                        Some(o) if !o.is_empty() => (o, 8),
                        _ => (*p, 10),
                    },
                };
                (!d.is_empty())
                    .then(|| u32::from_str_radix(d, r).ok())
                    .flatten()
            })
            .collect::<Option<Vec<u32>>>()?;
        let (last, lead) = vals.split_last()?;
        let width = 32u32
            .checked_sub(8u32.checked_mul(u32::try_from(lead.len()).ok()?)?)
            .filter(|&w| w >= 8)?;
        if lead.iter().any(|&v| v > 255) || last.checked_shr(width).unwrap_or(0) != 0 {
            return None;
        }
        let hi = lead
            .iter()
            .fold(0u32, |a, v| (a << 8) | v)
            .checked_shl(width)
            .unwrap_or(0);
        Some(Ipv4Addr::from_bits(hi | last))
    })();
    parsed.map_or(Literal::Malformed, |v4| Literal::Address(IpAddr::V4(v4)))
}

#[must_use]
pub fn host_matches(pattern: &str, host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    pattern.strip_prefix("*.").map_or_else(
        || host == pattern,
        |d| {
            host.strip_suffix(d)
                .is_some_and(|p| p.len() > 1 && p.ends_with('.'))
        },
    )
}

#[must_use]
pub fn tailnet_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let bare = host.strip_prefix("*.").unwrap_or(&host);
    bare.ends_with(TAILNET_SUFFIX) || TAILNET_SUFFIX.strip_prefix('.') == Some(bare)
}

#[must_use]
pub fn valid_pattern(host: &str) -> bool {
    let bare = host.strip_prefix("*.").unwrap_or(host);
    !bare.is_empty()
        && bare.len() <= 253
        && bare
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    network: IpAddr,
    bits: u8,
}

impl Cidr {
    #[must_use]
    pub const fn contains(&self, address: IpAddr) -> bool {
        if self.covers(address) {
            return true;
        }
        match address {
            IpAddr::V6(v6) => match embedded(v6) {
                Some(v4) => self.covers(IpAddr::V4(v4)),
                None => false,
            },
            IpAddr::V4(_) => false,
        }
    }

    const fn covers(&self, address: IpAddr) -> bool {
        let p = self.bits as u32;
        match (address, self.network) {
            (IpAddr::V4(a), IpAddr::V4(n)) => {
                let m = match u32::MAX.checked_shl(32 - p) {
                    Some(m) => m,
                    None => 0,
                };
                a.to_bits() & m == n.to_bits() & m
            }
            (IpAddr::V6(a), IpAddr::V6(n)) => {
                let m = match u128::MAX.checked_shl(128 - p) {
                    Some(m) => m,
                    None => 0,
                };
                a.to_bits() & m == n.to_bits() & m
            }
            _ => false,
        }
    }
}

impl FromStr for Cidr {
    type Err = NotCidr;

    fn from_str(text: &str) -> Result<Self, NotCidr> {
        let not = |cause: Option<Box<dyn Error + Send + Sync>>| NotCidr {
            text: text.to_owned(),
            cause,
        };
        let (net, bits) = text.split_once('/').unwrap_or((text, ""));
        let network: IpAddr = net.parse().map_err(|e| not(Some(Box::new(e))))?;
        let most: u8 = if network.is_ipv4() { 32 } else { 128 };
        let bits = if bits.is_empty() {
            most
        } else {
            bits.parse().map_err(|e| not(Some(Box::new(e))))?
        };
        if bits > most {
            return Err(not(None));
        }
        if let IpAddr::V6(v6) = network
            && let Some(v4) = v6.to_ipv4_mapped()
        {
            return Ok(Self {
                network: IpAddr::V4(v4),
                bits: bits.checked_sub(96).ok_or_else(|| not(None))?,
            });
        }
        Ok(Self { network, bits })
    }
}

#[derive(Debug)]
pub struct NotCidr {
    text: String,
    cause: Option<Box<dyn Error + Send + Sync>>,
}

impl fmt::Display for NotCidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} is not a CIDR", self.text)
    }
}

impl Error for NotCidr {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.cause.as_deref().map(|c| c as &(dyn Error + 'static))
    }
}

#[derive(Clone)]
pub struct Holder {
    pub name: String,
    pub addresses: Vec<IpAddr>,
}

#[derive(Default)]
pub struct Addresses {
    held: Atom<Option<HashMap<String, Holder>>>,
    synced: Signal,
}

impl Addresses {
    #[must_use]
    pub fn name(&self, address: IpAddr) -> Option<String> {
        let address = address.to_canonical();
        self.held.read(|held| {
            let mut owners = held
                .as_ref()?
                .values()
                .filter(|h| h.addresses.contains(&address))
                .map(|h| &h.name);
            let owner = owners.next()?;
            owners.next().is_none().then(|| owner.clone())
        })
    }

    pub fn listed(&self, held: impl IntoIterator<Item = (String, Holder)>, most: usize) {
        let map = held
            .into_iter()
            .map(|(k, h)| (k, canonical(h)))
            .take(most)
            .collect();
        self.held.set(Some(map));
        self.synced.fire();
    }

    pub fn changed(&self, key: &str, holder: Option<Holder>, most: usize) {
        let holder = holder.map(canonical);
        self.held.update(|held| {
            let Some(held) = held else { return };
            match holder.clone() {
                Some(h) if held.len() < most || held.contains_key(key) => {
                    drop(held.insert(key.to_owned(), h));
                }
                _ => drop(held.remove(key)),
            }
        });
    }

    pub fn lost(&self) {
        self.held.set(None);
    }

    pub async fn synced(&self) {
        self.synced.wait().await;
    }
}

fn canonical(mut h: Holder) -> Holder {
    for ip in &mut h.addresses {
        *ip = ip.to_canonical();
    }
    h
}
