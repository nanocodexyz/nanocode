use std::{fmt, net::Ipv6Addr};

const FLAG_PCT: u8 = 1;
const FLAG_UCS: u8 = 2;
const FLAG_IPRIV: u8 = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UriErrorKind {
    InvalidPercentEncodedOctet,
    UnexpectedChar,
    InvalidIpv6Address,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct UriError {
    index: usize,
    kind: UriErrorKind,
}

impl fmt::Display for UriError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self.kind {
            UriErrorKind::InvalidPercentEncodedOctet => "invalid percent-encoded octet at index ",
            UriErrorKind::UnexpectedChar => "unexpected character at index ",
            UriErrorKind::InvalidIpv6Address => "invalid IPv6 address at index ",
        };
        write!(f, "{msg}{}", self.index)
    }
}

impl std::error::Error for UriError {}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Syntax {
    UriReference,
    Iri,
    IriReference,
}

#[derive(Clone, Copy)]
struct Table {
    ascii: u128,
    flags: u8,
}

impl Table {
    const fn new(bytes: &[u8]) -> Self {
        let (mut ascii, mut i) = (0u128, 0);
        while i < bytes.len() {
            ascii |= 1 << bytes[i];
            i += 1;
        }
        Self { ascii, flags: 0 }
    }

    const fn or(mut self, other: Self) -> Self {
        self.ascii |= other.ascii;
        self.flags |= other.flags;
        self
    }

    const fn with(mut self, flag: u8) -> Self {
        self.flags |= flag;
        self
    }

    const fn allows_ascii(self, b: u8) -> bool {
        b < 128 && self.ascii & (1 << b) != 0
    }

    const fn allows_cp(self, cp: u32) -> bool {
        if cp < 128 {
            return self.ascii & (1 << cp) != 0;
        }
        (self.flags & FLAG_UCS != 0 && is_ucschar(cp))
            || (self.flags & FLAG_IPRIV != 0 && is_iprivate(cp))
    }
}

const fn is_ucschar(cp: u32) -> bool {
    matches!(cp, 0xA0..=0xD7FF | 0xF900..=0xFDCF | 0xFDF0..=0xFFEF)
        || (cp >= 0x1_0000 && cp <= 0xD_FFFF && (cp & 0xFFFF) < 0xFFFE)
        || (cp >= 0xE_1000 && cp <= 0xE_FFFD)
}

const fn is_iprivate(cp: u32) -> bool {
    (cp >= 0xE000 && cp <= 0xF8FF) || (cp >= 0xF_0000 && (cp & 0xFFFF) < 0xFFFE)
}

const ALPHA: Table = Table::new(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz");
const DIGIT: Table = Table::new(b"0123456789");
const HEXDIG: Table = DIGIT.or(Table::new(b"ABCDEFabcdef"));
const SCHEME: Table = ALPHA.or(DIGIT).or(Table::new(b"+-."));
const UNRESERVED: Table = ALPHA.or(DIGIT).or(Table::new(b"-._~"));
const SUB_DELIMS: Table = Table::new(b"!$&'()*+,;=");
const IPV_FUTURE: Table = UNRESERVED.or(SUB_DELIMS).or(Table::new(b":"));
const REG_NAME: Table = UNRESERVED.or(SUB_DELIMS).with(FLAG_PCT);
const USERINFO: Table = REG_NAME.or(Table::new(b":"));
const PCHAR: Table = USERINFO.or(Table::new(b"@"));
const PATH: Table = PCHAR.or(Table::new(b"/"));
const SEG_NO_COLON: Table = REG_NAME.or(Table::new(b"@"));
const QUERY: Table = PCHAR.or(Table::new(b"/?"));

pub(crate) struct Parsed {
    pub(crate) has_scheme: bool,
}

pub(crate) fn parse(text: &str, syntax: Syntax) -> Result<Parsed, UriError> {
    let mut p = Parser {
        text,
        bytes: text.as_bytes(),
        pos: 0,
        syntax,
        has_scheme: false,
    };
    p.parse_from_scheme()?;
    Ok(Parsed {
        has_scheme: p.has_scheme,
    })
}

const fn err<T>(index: usize, kind: UriErrorKind) -> Result<T, UriError> {
    Err(UriError { index, kind })
}

enum PathKind {
    General,
    AbsoluteOrEmpty,
    NoScheme,
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    syntax: Syntax,
    has_scheme: bool,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn read_str(&mut self, expected: &str) -> bool {
        if self.bytes[self.pos..].starts_with(expected.as_bytes()) {
            self.pos += expected.len();
            true
        } else {
            false
        }
    }

    const fn table(&self, base: Table, iri_flags: u8) -> Table {
        if matches!(self.syntax, Syntax::UriReference) {
            base
        } else {
            base.with(iri_flags)
        }
    }

    fn read(&mut self, table: Table) -> Result<bool, UriError> {
        let start = self.pos;
        self.read_with(table, |_, _| {})?;
        Ok(self.pos > start)
    }

    fn read_with(
        &mut self,
        table: Table,
        mut visit: impl FnMut(usize, u32),
    ) -> Result<(), UriError> {
        let mut i = self.pos;
        while i < self.bytes.len() {
            let b = self.bytes[i];
            if table.flags & FLAG_PCT != 0 && b == b'%' {
                let [hi, lo, ..] = self.bytes[i + 1..] else {
                    return err(i, UriErrorKind::InvalidPercentEncodedOctet);
                };
                if !(HEXDIG.allows_ascii(hi) && HEXDIG.allows_ascii(lo)) {
                    return err(i, UriErrorKind::InvalidPercentEncodedOctet);
                }
                i += 3;
            } else if table.flags & (FLAG_UCS | FLAG_IPRIV) != 0 {
                let c = self.text[i..].chars().next().unwrap();
                if !table.allows_cp(u32::from(c)) {
                    break;
                }
                visit(i, u32::from(c));
                i += c.len_utf8();
            } else {
                if !table.allows_ascii(b) {
                    break;
                }
                visit(i, u32::from(b));
                i += 1;
            }
        }
        self.pos = i;
        Ok(())
    }

    fn read_port(&mut self) {
        if self.read_str(":") {
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
    }

    fn read_ip_literal(&mut self) -> Result<bool, UriError> {
        if !self.read_str("[") {
            return Ok(false);
        }
        let start = self.pos;
        if matches!(self.peek(), Some(b'v' | b'V')) {
            self.pos += 1;
            if !(self.read(HEXDIG)? && self.read_str(".") && self.read(IPV_FUTURE)?) {
                return err(self.pos, UriErrorKind::UnexpectedChar);
            }
            if !self.read_str("]") {
                return err(self.pos, UriErrorKind::UnexpectedChar);
            }
            return Ok(true);
        }
        let Some(rel_end) = self.bytes[start..].iter().position(|&b| b == b']') else {
            return err(self.pos, UriErrorKind::UnexpectedChar);
        };
        if self.text[start..start + rel_end]
            .parse::<Ipv6Addr>()
            .is_err()
        {
            return err(start, UriErrorKind::InvalidIpv6Address);
        }
        self.pos = start + rel_end + 1;
        Ok(true)
    }

    fn parse_from_scheme(&mut self) -> Result<(), UriError> {
        self.read(SCHEME)?;
        if self.peek() == Some(b':') {
            if self.pos == 0 || !self.bytes[0].is_ascii_alphabetic() {
                return err(0, UriErrorKind::UnexpectedChar);
            }
            self.has_scheme = true;
            self.pos += 1;
            return if self.read_str("//") {
                self.parse_from_authority()
            } else {
                self.parse_from_path(PathKind::General)
            };
        }
        if matches!(self.syntax, Syntax::Iri) {
            return err(self.pos, UriErrorKind::UnexpectedChar);
        }
        if self.pos == 0 && self.read_str("//") {
            return self.parse_from_authority();
        }
        self.parse_from_path(PathKind::NoScheme)
    }

    fn parse_from_authority(&mut self) -> Result<(), UriError> {
        let (mut colons, mut last_colon, start) = (0, 0, self.pos);
        self.read_with(self.table(USERINFO, FLAG_UCS), |i, cp| {
            if cp == u32::from(b':') {
                colons += 1;
                last_colon = i;
            }
        })?;
        if self.peek() == Some(b'@') {
            self.pos += 1;
            if !self.read_ip_literal()? {
                self.read(self.table(REG_NAME, FLAG_UCS))?;
            }
            self.read_port();
        } else if self.pos == start {
            if self.read_ip_literal()? {
                self.read_port();
            }
        } else if colons == 1 {
            if let Some(off) = self.bytes[last_colon + 1..self.pos]
                .iter()
                .position(|b| !b.is_ascii_digit())
            {
                return err(last_colon + 1 + off, UriErrorKind::UnexpectedChar);
            }
        } else if colons > 1 {
            return err(last_colon, UriErrorKind::UnexpectedChar);
        }
        self.parse_from_path(PathKind::AbsoluteOrEmpty)
    }

    fn parse_from_path(&mut self, kind: PathKind) -> Result<(), UriError> {
        let path = self.table(PATH, FLAG_UCS);
        match kind {
            PathKind::General => {
                self.read(path)?;
            }
            PathKind::AbsoluteOrEmpty => {
                let start = self.pos;
                if self.read(path)? && self.bytes[start] != b'/' {
                    return err(start, UriErrorKind::UnexpectedChar);
                }
            }
            PathKind::NoScheme => {
                self.read(self.table(SEG_NO_COLON, FLAG_UCS))?;
                if self.peek() == Some(b':') {
                    return err(self.pos, UriErrorKind::UnexpectedChar);
                }
                self.read(path)?;
            }
        }
        if self.read_str("?") {
            self.read(self.table(QUERY, FLAG_UCS | FLAG_IPRIV))?;
        }
        if self.read_str("#") {
            self.read(self.table(QUERY, FLAG_UCS))?;
        }
        if self.pos < self.bytes.len() {
            return err(self.pos, UriErrorKind::UnexpectedChar);
        }
        Ok(())
    }
}
