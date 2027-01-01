use std::hash::{Hash, Hasher};

use memchr::memchr;

use super::case_fold::case_fold;
use super::entities;
use super::parse::HtmlScanGuard;
use super::{Alignment, BlockQuoteKind, CowStr, HeadingLevel, LinkType};

pub(super) const CODE_INDENT_COLUMNS: usize = 4;
pub(super) const BLOCK_INDENT_COLUMNS_MAX: usize = 3;
pub(super) type NewlineHandler<'a> = Option<&'a dyn Fn(&[u8]) -> usize>;

const HTML_TAGS: &[u8] = b" address article aside base basefont blockquote body caption center col colgroup dd details dialog dir div dl dt fieldset figcaption figure footer form frame frameset h1 h2 h3 h4 h5 h6 head header hr html iframe legend li link main menu menuitem nav noframes ol optgroup option p param search section summary table tbody td tfoot th thead title tr track ul ";

const PUNCTUATION_RANGES: [u32; 335] = [
    0x28408, 0x2ac01, 0x2b803, 0x2d000, 0x2d802, 0x2ec00, 0x2fc00, 0x35c00, 0x3dc00, 0xb0803,
    0xb480d, 0xb9406, 0xbb400, 0xbbc10, 0xdd400, 0xdf800, 0xe1001, 0xe1c00, 0xfd800, 0x120800,
    0x156805, 0x162401, 0x163402, 0x16f800, 0x170000, 0x170c00, 0x171800, 0x17cc01, 0x181809,
    0x186c00, 0x187402, 0x19a803, 0x1b5000, 0x1b7800, 0x1ba400, 0x1bf401, 0x1c000d, 0x1fd803,
    0x1ff801, 0x20c00e, 0x217800, 0x222000, 0x259001, 0x25c000, 0x27c801, 0x27e801, 0x27f400,
    0x29d800, 0x2bc001, 0x2dc000, 0x2fcc07, 0x31dc00, 0x31fc00, 0x321000, 0x353c00, 0x35e400,
    0x37d000, 0x38fc00, 0x393c00, 0x396801, 0x3c0416, 0x3c6805, 0x3cd000, 0x3cd800, 0x3ce000,
    0x3ce803, 0x3e1400, 0x3ef807, 0x3f1c05, 0x3f380c, 0x412805, 0x427801, 0x43ec00, 0x4d8008,
    0x4e4009, 0x500000, 0x59b401, 0x5a6c01, 0x5bac02, 0x5cd401, 0x5f5002, 0x5f6003, 0x60000a,
    0x650000, 0x651001, 0x677821, 0x687801, 0x6a8006, 0x6aa005, 0x6d6810, 0x6dd00a, 0x6ff003,
    0x70ec04, 0x71f801, 0x730007, 0x734c00, 0x7ef400, 0x7efc02, 0x7f3402, 0x7f7402, 0x7fb402,
    0x7ff401, 0x804017, 0x80c02e, 0x81e804, 0x822804, 0x828020, 0x840001, 0x840c03, 0x842001,
    0x845000, 0x845802, 0x847805, 0x849400, 0x849c00, 0x84a400, 0x84b800, 0x84e801, 0x850004,
    0x852803, 0x853c00, 0x862801, 0x864296, 0x91000a, 0x92704d, 0x940275, 0x9e53df, 0xadd81f,
    0xae5c68, 0xb39405, 0xb3e403, 0xb3f801, 0xb5c000, 0xb8002e, 0xb8c02d, 0xba0019, 0xba6c58,
    0xbc00d5, 0xbfc00f, 0xc00403, 0xc02018, 0xc0c000, 0xc0d801, 0xc0f402, 0xc26c01, 0xc28000,
    0xc3ec00, 0xc64001, 0xc65809, 0xc70023, 0xc7bc00, 0xc8001e, 0xc8a81d, 0xc94000, 0xc9801f,
    0xca2826, 0xcb013f, 0x137003f, 0x2924036, 0x293f801, 0x2983402, 0x299cc00, 0x299f800,
    0x29bc805, 0x29c0016, 0x29c8001, 0x29e2401, 0x2a0a003, 0x2a0d803, 0x2a1d003, 0x2a33801,
    0x2a3e002, 0x2a3f000, 0x2a4b801, 0x2a57c00, 0x2a7040c, 0x2a77801, 0x2a97003, 0x2a9dc02,
    0x2ab7801, 0x2abc001, 0x2ad6c00, 0x2ada801, 0x2afac00, 0x3eca400, 0x3eec810, 0x3f4f811,
    0x3f73c00, 0x3f7f003, 0x3f84009, 0x3f8c022, 0x3f95012, 0x3f9a003, 0x3fc040e, 0x3fc6806,
    0x3fcec05, 0x3fd6c0a, 0x3ff8006, 0x3ffa006, 0x3fff001, 0x4040002, 0x404dc08, 0x405e410,
    0x4063002, 0x406400c, 0x4068000, 0x407402c, 0x40e7c00, 0x40f4000, 0x415bc00, 0x4215c00,
    0x421dc01, 0x4247c00, 0x424fc00, 0x4294008, 0x429fc00, 0x42b2000, 0x42bc006, 0x42ce406,
    0x42e6403, 0x43ab400, 0x43d5404, 0x43e1803, 0x4411c06, 0x442ec01, 0x442f803, 0x4450003,
    0x445d001, 0x4471403, 0x4473400, 0x4476c00, 0x4477402, 0x448e005, 0x44aa400, 0x4512c04,
    0x4516801, 0x4517400, 0x4531800, 0x4570416, 0x4590402, 0x459800c, 0x45ae400, 0x45cf003,
    0x460ec00, 0x4651002, 0x4678800, 0x468fc07, 0x46a6802, 0x46a7804, 0x46c0009, 0x4710404,
    0x471c001, 0x47bdc01, 0x47d0c0c, 0x47f541c, 0x47ffc00, 0x491c004, 0x4bfc401, 0x5a9b801,
    0x5abd400, 0x5acdc08, 0x5ad1001, 0x5ba5c03, 0x5bf8800, 0x6f27000, 0x6f27c00, 0x73d4073,
    0x74000f5, 0x7440026, 0x744a43b, 0x745a802, 0x7460c01, 0x746301d, 0x746b83c, 0x7480041,
    0x7491400, 0x74c0056, 0x75b0400, 0x75b6c00, 0x75bec00, 0x75c5400, 0x75cd400, 0x75d3c00,
    0x75dbc00, 0x75e2400, 0x75ea400, 0x75f0c00, 0x76001ff, 0x768dc03, 0x769b407, 0x769d80d,
    0x76a1406, 0x7853c00, 0x78bfc00, 0x7a57801, 0x7b2b000, 0x7b2c000, 0x7b4b800, 0x7bbc001,
    0x7c0002b, 0x7c0c063, 0x7c2800e, 0x7c2c40e, 0x7c3040e, 0x7c34424, 0x7c434a0, 0x7c7981c,
    0x7c8402b, 0x7c90008, 0x7c94001, 0x7c98005, 0x7cc03d7, 0x7db7010, 0x7dbc00c, 0x7dc0076,
    0x7ddec5e, 0x7df800b, 0x7dfc000, 0x7e0000b, 0x7e04037, 0x7e14009, 0x7e18027, 0x7e2401d,
    0x7e2c001, 0x7e40153, 0x7e9800d, 0x7e9c00c, 0x7ea0008, 0x7ea402d, 0x7eafc06, 0x7eb380d,
    0x7eb8008, 0x7ebc008, 0x7ec0092, 0x7ee5036,
];

pub(super) fn is_punctuation(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_punctuation();
    }
    let code = u32::from(ch);
    let pos = PUNCTUATION_RANGES.partition_point(|&e| (e >> 10) + (e & 0x3ff) < code);
    PUNCTUATION_RANGES
        .get(pos)
        .is_some_and(|&e| (e >> 10) <= code)
}

#[derive(Clone, Debug)]
pub(super) struct LinkLabel<'a>(pub(super) CowStr<'a>);

fn fold_label(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match case_fold(ch) {
            Some(m) => out.push_str(m),
            None => out.push(ch),
        }
    }
    out
}

impl PartialEq for LinkLabel<'_> {
    fn eq(&self, other: &Self) -> bool {
        if self.0.is_ascii() && other.0.is_ascii() {
            self.0.eq_ignore_ascii_case(&other.0)
        } else {
            fold_label(&self.0) == fold_label(&other.0)
        }
    }
}

impl Eq for LinkLabel<'_> {}

impl Hash for LinkLabel<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        if self.0.is_ascii() {
            self.0
                .bytes()
                .for_each(|b| state.write_u8(b.to_ascii_lowercase()));
        } else {
            fold_label(&self.0).bytes().for_each(|b| state.write_u8(b));
        }
        state.write_u8(0xff);
    }
}

pub(super) fn scan_link_label_rest<'t>(
    text: &'t str,
    on_nl: &dyn Fn(&[u8]) -> Option<usize>,
    in_table: bool,
) -> Option<(usize, CowStr<'t>)> {
    let bytes = text.as_bytes();
    let (mut i, mut mark, mut cps, mut only_ws, mut label) = (0, 0, 0, true, String::new());
    while cps < 1000 {
        match *bytes.get(i)? {
            b'[' => return None,
            b']' => {
                if only_ws {
                    return None;
                }
                let trim = [' ', '\r', '\n', '\t'];
                let s = if mark == 0 {
                    text[..i].trim_matches(trim).into()
                } else {
                    label.push_str(&text[mark..i]);
                    label.trim_matches(trim).to_owned().into()
                };
                return Some((i + 1, s));
            }
            b'|' if in_table && i != 0 && bytes[i - 1] == b'\\' => {
                label.push_str(&text[mark..i - 1]);
                label.push('|');
                (i, only_ws, mark) = (i + 1, false, i + 1);
            }
            b'\\' if in_table && bytes.get(i + 1) == Some(&b'|') => {
                label.push_str(&text[mark..i]);
                label.push('|');
                (i, cps, only_ws, mark) = (i + 2, cps + 1, false, i + 2);
            }
            b'\\' if bytes.get(i + 1)?.is_ascii_punctuation() => {
                (i, cps, only_ws) = (i + 2, cps + 2, false)
            }
            b if is_ascii_whitespace(b) => {
                let (mut ws, mut broke, ws_start) = (0, false, i);
                while i < bytes.len() && is_ascii_whitespace(bytes[i]) {
                    if let Some(eol) = scan_eol(&bytes[i..]) {
                        if broke {
                            return None;
                        }
                        broke = true;
                        i += eol;
                        i += on_nl(&bytes[i..])?;
                        ws += 2;
                    } else {
                        ws += 1 + usize::from(bytes[i] != b' ');
                        i += 1;
                    }
                }
                if ws > 1 {
                    label.push_str(&text[mark..ws_start]);
                    label.push(' ');
                    (mark, cps) = (i, cps + i - ws_start);
                } else {
                    cps += 1;
                }
            }
            b => (only_ws, i, cps) = (false, i + 1, cps + usize::from(!b.is_ascii())),
        }
    }
    None
}

#[derive(Clone)]
pub(super) struct LineStart<'a> {
    bytes: &'a [u8],
    pub(super) index: usize,
    tab_start: usize,
    pub(super) spaces_remaining: usize,
    min_tb_offset: usize,
}

impl<'a> LineStart<'a> {
    pub(super) const fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            index: 0,
            tab_start: 0,
            spaces_remaining: 0,
            min_tb_offset: 0,
        }
    }

    pub(super) fn scan_space(&mut self, wanted: usize) -> bool {
        self.scan_space_up_to(wanted) == wanted
    }

    pub(super) fn scan_space_up_to(&mut self, wanted: usize) -> usize {
        let from_rem = self.spaces_remaining.min(wanted);
        self.spaces_remaining -= from_rem;
        let mut left = wanted - from_rem;
        while left > 0 && self.index < self.bytes.len() {
            match self.bytes[self.index] {
                b' ' => (self.index, left) = (self.index + 1, left - 1),
                b'\t' => {
                    let spaces = 4 - (self.index - self.tab_start) % 4;
                    self.index += 1;
                    self.tab_start = self.index;
                    let take = spaces.min(left);
                    (left, self.spaces_remaining) = (left - take, spaces - take);
                }
                _ => break,
            }
        }
        wanted - left
    }

    pub(super) fn scan_all_space(&mut self) {
        self.spaces_remaining = 0;
        self.index += scan_while(&self.bytes[self.index..], |b| b == b' ' || b == b'\t');
    }

    pub(super) fn is_at_end_of_line(&self) -> bool {
        self.bytes
            .get(self.index)
            .is_none_or(|&b| b == b'\r' || b == b'\n')
    }

    pub(super) fn scan_blockquote_tag(&mut self) -> Option<BlockQuoteKind> {
        let rest = self.bytes.get(self.index..)?.strip_prefix(b"[!")?;
        for (name, kind) in [
            (b"note".as_slice(), BlockQuoteKind::Note),
            (b"tip", BlockQuoteKind::Tip),
            (b"important", BlockQuoteKind::Important),
            (b"warning", BlockQuoteKind::Warning),
            (b"caution", BlockQuoteKind::Caution),
        ] {
            if rest.len() > name.len()
                && rest[..name.len()].eq_ignore_ascii_case(name)
                && rest[name.len()] == b']'
                && let Some(nl) = scan_blank_line(&rest[name.len() + 1..])
            {
                self.index += name.len() + 3 + nl;
                return Some(kind);
            }
        }
        None
    }

    pub(super) fn scan_blockquote_marker(&mut self) -> bool {
        if self.bytes.get(self.index) != Some(&b'>') {
            return false;
        }
        self.index += 1;
        let _ = self.scan_space(1);
        true
    }

    pub(super) fn scan_list_marker(&mut self, indent: usize) -> Option<(u8, u64, usize)> {
        let save = self.clone();
        let &byte = self.bytes.get(self.index)?;
        let (marker, start_num, mut item_indent) = if matches!(byte, b'-' | b'+' | b'*') {
            if self.index >= self.min_tb_offset {
                self.min_tb_offset = scan_thematic_break(&self.bytes[self.index..]).err()?;
            }
            self.index += 1;
            (byte, 0, indent + 2)
        } else if byte.is_ascii_digit() {
            let (digits, num) = parse_digits(&self.bytes[self.index..], 9, 10);
            let &delim = self
                .bytes
                .get(self.index + digits)
                .filter(|b| matches!(b, b'.' | b')'))?;
            self.index += digits + 1;
            (delim, num as u64, indent + digits + 2)
        } else {
            return None;
        };
        if !(self.scan_space(1) || self.is_at_end_of_line()) {
            *self = save;
            return None;
        }
        if scan_blank_line(&self.bytes[self.index..]).is_none() {
            let post_save = self.clone();
            let post = self.scan_space_up_to(CODE_INDENT_COLUMNS);
            if post < CODE_INDENT_COLUMNS {
                item_indent += post;
            } else {
                *self = post_save;
            }
        }
        Some((marker, start_num, item_indent))
    }

    pub(super) fn scan_task_list_marker(&mut self) -> Option<bool> {
        let save = self.clone();
        self.scan_space_up_to(BLOCK_INDENT_COLUMNS_MAX);
        if let Some(&[b'[', mark, b']', ws, ..]) = self.bytes.get(self.index..)
            && is_ascii_whitespace(ws)
            && let Some(checked) = match mark {
                b'x' | b'X' => Some(true),
                b if is_ascii_whitespace_no_newline(b) => Some(false),
                _ => None,
            }
        {
            self.index += 3;
            return Some(checked);
        }
        *self = save;
        None
    }
}

pub(super) const fn is_ascii_whitespace(b: u8) -> bool {
    matches!(b, 0x09..=0x0d | b' ')
}

pub(super) const fn is_ascii_whitespace_no_newline(b: u8) -> bool {
    matches!(b, b'\t' | 0x0b | 0x0c | b' ')
}

pub(super) fn scan_while(data: &[u8], mut pred: impl FnMut(u8) -> bool) -> usize {
    data.iter().take_while(|&&b| pred(b)).count()
}

pub(super) fn scan_rev_while(data: &[u8], mut pred: impl FnMut(u8) -> bool) -> usize {
    data.iter().rev().take_while(|&&b| pred(b)).count()
}

pub(super) fn scan_repeat(data: &[u8], byte: u8) -> usize {
    scan_while(data, |b| b == byte)
}

pub(super) fn scan_ws(data: &[u8]) -> usize {
    scan_while(data, is_ascii_whitespace_no_newline)
}

pub(super) const fn scan_eol(bytes: &[u8]) -> Option<usize> {
    match *bytes {
        [] => Some(0),
        [b'\n', ..] => Some(1),
        [b'\r', b'\n', ..] => Some(2),
        [b'\r', ..] => Some(1),
        _ => None,
    }
}

pub(super) fn scan_blank_line(bytes: &[u8]) -> Option<usize> {
    let i = scan_ws(bytes);
    scan_eol(&bytes[i..]).map(|n| i + n)
}

pub(super) fn scan_nextline(bytes: &[u8]) -> usize {
    memchr(b'\n', bytes).map_or(bytes.len(), |off| off + 1)
}

pub(super) fn scan_closing_code_fence(bytes: &[u8], fence: u8, len: usize) -> Option<usize> {
    if bytes.is_empty() {
        return Some(0);
    }
    let n = scan_repeat(bytes, fence);
    let cursor = n + scan_repeat(&bytes[n..], b' ');
    (n >= len)
        .then(|| scan_eol(&bytes[cursor..]).map(|_| cursor))
        .flatten()
}

pub(super) fn scan_thematic_break(bytes: &[u8]) -> Result<usize, usize> {
    let Some(&byte) = bytes
        .first()
        .filter(|b| bytes.len() >= 3 && matches!(b, b'*' | b'-' | b'_'))
    else {
        return Err(0);
    };
    let (mut count, mut i) = (0, 0);
    while i < bytes.len() {
        match bytes[i] {
            b'\n' | b'\r' => {
                i += scan_eol(&bytes[i..]).unwrap_or(0);
                break;
            }
            b if b == byte => count += 1,
            b' ' | b'\t' => {}
            _ => return Err(i),
        }
        i += 1;
    }
    if count >= 3 { Ok(i) } else { Err(i) }
}

pub(super) fn scan_atx_heading(data: &[u8]) -> Option<HeadingLevel> {
    const LEVELS: [HeadingLevel; 6] = [
        HeadingLevel::H1,
        HeadingLevel::H2,
        HeadingLevel::H3,
        HeadingLevel::H4,
        HeadingLevel::H5,
        HeadingLevel::H6,
    ];
    let n = scan_repeat(data, b'#');
    data.get(n)
        .copied()
        .is_none_or(is_ascii_whitespace)
        .then(|| LEVELS.get(n.wrapping_sub(1)).copied())
        .flatten()
}

pub(super) fn scan_setext_heading(data: &[u8]) -> Option<(usize, HeadingLevel)> {
    let byte = *data.first()?;
    let level = match byte {
        b'=' => HeadingLevel::H1,
        b'-' => HeadingLevel::H2,
        _ => return None,
    };
    let i = 1 + scan_repeat(&data[1..], byte);
    Some((i + scan_blank_line(&data[i..])?, level))
}

pub(super) fn scan_table_head(data: &[u8]) -> (usize, Vec<Alignment>) {
    let mut ls = LineStart::new(data);
    if ls.scan_space_up_to(CODE_INDENT_COLUMNS) == CODE_INDENT_COLUMNS || ls.index == data.len() {
        return (0, Vec::new());
    }
    let mut i = ls.index;
    let (mut cols, mut active) = (Vec::new(), Alignment::None);
    let (mut start_col, mut pipe, mut hyphen, mut col_hyphen) = (true, false, false, false);
    if data[i] == b'|' {
        (i, pipe) = (i + 1, true);
    }
    for &b in &data[i..] {
        if let Some(eol) = scan_eol(&data[i..]) {
            i += eol;
            break;
        }
        match b {
            b' ' => {}
            b':' => {
                active = match (start_col, active) {
                    (true, Alignment::None) => Alignment::Left,
                    (false, Alignment::Left) => Alignment::Center,
                    (false, Alignment::None) => Alignment::Right,
                    _ => active,
                };
                start_col = false;
            }
            b'-' => (start_col, hyphen, col_hyphen) = (false, true, true),
            b'|' if col_hyphen => {
                cols.push(active);
                (active, start_col, pipe, col_hyphen) = (Alignment::None, true, true, false);
            }
            _ => return (0, Vec::new()),
        }
        i += 1;
    }
    if !start_col {
        cols.push(active);
    }
    if pipe && hyphen {
        (i, cols)
    } else {
        (0, Vec::new())
    }
}

pub(super) fn scan_code_fence(data: &[u8]) -> Option<(usize, u8)> {
    let &b = data.first().filter(|b| matches!(b, b'`' | b'~'))?;
    let n = 1 + scan_repeat(&data[1..], b);
    (n >= 3 && (b != b'`' || !data[n..n + scan_nextline(&data[n..])].contains(&b'`')))
        .then_some((n, b))
}

fn parse_digits(bytes: &[u8], limit: usize, radix: u32) -> (usize, usize) {
    let (mut count, mut acc) = (0, 0_usize);
    for &b in bytes.iter().take(limit) {
        let Some(next) = char::from(b)
            .to_digit(radix)
            .and_then(|d| acc.checked_mul(radix as usize)?.checked_add(d as usize))
        else {
            break;
        };
        (acc, count) = (next, count + 1);
    }
    (count, acc)
}

pub(super) fn scan_entity(bytes: &[u8]) -> (usize, Option<CowStr<'static>>) {
    if bytes.get(1) == Some(&b'#') {
        let hex = bytes.get(2).is_some_and(|b| b.eq_ignore_ascii_case(&b'x'));
        let start = 2 + usize::from(hex);
        let (count, code) = parse_digits(
            &bytes[start..],
            if hex { 6 } else { 7 },
            if hex { 16 } else { 10 },
        );
        let end = start + count;
        if count == 0 || bytes.get(end) != Some(&b';') {
            return (0, None);
        }
        let ch = (code != 0)
            .then(|| u32::try_from(code).ok().and_then(char::from_u32))
            .flatten()
            .unwrap_or(char::REPLACEMENT_CHARACTER);
        return (end + 1, Some(ch.into()));
    }
    let end = 1 + scan_while(&bytes[1..], |b| b.is_ascii_alphanumeric());
    if bytes.get(end) == Some(&b';')
        && let Some(val) = entities::entity(&bytes[1..end])
    {
        return (end + 1, Some(val.into()));
    }
    (0, None)
}

pub(super) fn scan_link_destination(
    data: &str,
    start: usize,
    max_nest: usize,
) -> Option<(usize, &str)> {
    let bytes = &data.as_bytes()[start..];
    if bytes.first() == Some(&b'<') {
        let mut i = 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\n' | b'\r' | b'<' => return None,
                b'>' => return Some((i + 1, &data[start + 1..start + i])),
                b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 1,
                _ => {}
            }
            i += 1;
        }
        return None;
    }
    let (mut i, mut nest) = (0, 0);
    while i < bytes.len() {
        match bytes[i] {
            0x0..=0x20 => break,
            b'(' if nest > max_nest => return None,
            b'(' => nest += 1,
            b')' if nest == 0 => break,
            b')' => nest -= 1,
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 1,
            _ => {}
        }
        i += 1;
    }
    (nest == 0).then(|| (i, &data[start..start + i]))
}

pub(super) fn scan_title<'t>(
    text: &'t str,
    start: usize,
    in_table: bool,
    on_nl: impl Fn(&[u8], usize) -> Option<Option<usize>>,
) -> Option<(usize, CowStr<'t>)> {
    let bytes = text.as_bytes();
    let &open = bytes
        .get(start)
        .filter(|b| matches!(b, b'\'' | b'"' | b'('))?;
    let close = if open == b'(' { b')' } else { open };
    let (mut i, mut mark, mut buf) = (start + 1, start + 1, None::<String>);
    while let Some(&byte) = bytes.get(i) {
        if byte == close {
            let raw: CowStr<'t> = match buf {
                Some(mut b) => {
                    b.push_str(&text[mark..i]);
                    b.into()
                }
                None => text[mark..i].into(),
            };
            return Some((i - start + 1, unescape(raw, in_table)));
        }
        if byte == open {
            return None;
        }
        if matches!(byte, b'\n' | b'\r') {
            if let Some(next_i) = on_nl(bytes, i)? {
                let b = buf.get_or_insert_with(String::new);
                b.push_str(&text[mark..i]);
                b.push('\n');
                (i, mark) = (next_i, next_i);
                continue;
            }
            i += 1;
        } else if byte == b'\\' {
            i += 1 + usize::from(bytes.get(i + 1).is_some_and(|&b| b != b'\r' && b != b'\n'));
        } else {
            i += 1;
        }
    }
    None
}

struct HtmlScanner<'a> {
    data: &'a [u8],
    i: usize,
    on_nl: NewlineHandler<'a>,
    buf: Vec<u8>,
    last: usize,
}

impl HtmlScanner<'_> {
    fn nl(&mut self, eol: usize) -> Option<()> {
        let handler = (eol > 0).then_some(self.on_nl)??;
        self.i += eol;
        let skipped = handler(&self.data[self.i..]);
        assert!(skipped <= self.data.len() - self.i);
        if skipped > 0 {
            self.buf.extend(&self.data[self.last..self.i]);
            self.last = self.i + skipped;
            self.i += skipped;
        }
        Some(())
    }

    fn ws(&mut self) -> Option<()> {
        while self.i < self.data.len() && is_ascii_whitespace(self.data[self.i]) {
            if let Some(eol) = scan_eol(&self.data[self.i..]) {
                self.nl(eol)?;
            } else {
                self.i += 1;
            }
        }
        Some(())
    }

    fn attr(&mut self) -> Option<()> {
        let (&first, tail) = self.data[self.i..].split_first()?;
        if !(first.is_ascii_alphabetic() || matches!(first, b'_' | b':')) {
            return None;
        }
        self.i += 1 + scan_while(tail, |b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b));
        let (saved_i, saved_len, saved_last) = (self.i, self.buf.len(), self.last);
        self.ws()?;
        if self.data.get(self.i) != Some(&b'=') {
            self.buf.truncate(saved_len);
            (self.i, self.last) = (saved_i, saved_last);
            return Some(());
        }
        self.i += 1;
        self.ws()?;
        match *self.data.get(self.i)? {
            quote @ (b'"' | b'\'') => {
                self.i += 1;
                while self.i < self.data.len() {
                    if self.data[self.i] == quote {
                        self.i += 1;
                        return Some(());
                    }
                    if let Some(eol) = scan_eol(&self.data[self.i..]) {
                        self.nl(eol)?;
                    } else {
                        self.i += 1;
                    }
                }
                None
            }
            b' ' | b'=' | b'>' | b'<' | b'`' | b'\n' | b'\r' => None,
            _ => {
                self.i += scan_while(&self.data[self.i..], |b| !b"'\" =><`\n\r".contains(&b));
                Some(())
            }
        }
    }
}

pub(super) fn scan_html_block_inner(
    data: &[u8],
    on_nl: NewlineHandler<'_>,
) -> Option<(Vec<u8>, usize)> {
    let close = usize::from(data.get(1) == Some(&b'/'));
    let len = scan_while(&data[1 + close..], |b| b.is_ascii_alphabetic());
    if len == 0 {
        return None;
    }
    let start = 1 + close + len;
    let mut s = HtmlScanner {
        data,
        i: start + scan_while(&data[start..], |b| b.is_ascii_alphanumeric() || b == b'-'),
        on_nl,
        buf: Vec::new(),
        last: 0,
    };
    if close == 0 {
        loop {
            let prev = s.i;
            while let Some(eol) = {
                s.i += scan_ws(&s.data[s.i..]);
                scan_eol(&s.data[s.i..])
            } {
                s.nl(eol)?;
            }
            if matches!(s.data.get(s.i), Some(b'/' | b'>')) {
                break;
            }
            if prev == s.i {
                return None;
            }
            s.attr()?;
        }
    }
    s.i += scan_ws(&s.data[s.i..]);
    if close == 0 {
        s.i += usize::from(s.data.get(s.i) == Some(&b'/'));
    }
    if s.data.get(s.i) != Some(&b'>') {
        return None;
    }
    s.i += 1;
    if !s.buf.is_empty() {
        s.buf.extend(&s.data[s.last..s.i]);
    }
    Some((s.buf, s.i))
}

pub(super) fn unescape<'a, I: Into<CowStr<'a>>>(input: I, in_table: bool) -> CowStr<'a> {
    let input = input.into();
    let bytes = input.as_bytes();
    let (mut result, mut mark, mut i) = (String::new(), 0, 0);
    while i < bytes.len() {
        match bytes[i..] {
            [b'\\', b'\\', b'|', ..] if in_table => {
                result.push_str(&input[mark..i]);
                (mark, i) = (i + 2, i + 3);
            }
            [b'\\', next, ..] if next.is_ascii_punctuation() => {
                result.push_str(&input[mark..i]);
                (mark, i) = (i + 1, i + 2);
            }
            [b'&', ..] => match scan_entity(&bytes[i..]) {
                (n, Some(val)) => {
                    result.push_str(&input[mark..i]);
                    result.push_str(&val);
                    (i, mark) = (i + n, i + n);
                }
                _ => i += 1,
            },
            [b'\r', ..] => {
                result.push_str(&input[mark..i]);
                (i, mark) = (i + 1, i + 1);
            }
            _ => i += 1,
        }
    }
    if mark == 0 {
        input
    } else {
        result.push_str(&input[mark..]);
        result.into()
    }
}

pub(super) fn get_html_end_tag(bytes: &[u8]) -> Option<&'static str> {
    for (beg, end) in [
        (b"pre".as_slice(), "</pre>"),
        (b"style", "</style>"),
        (b"script", "</script>"),
        (b"textarea", "</textarea>"),
    ] {
        if bytes.len() < beg.len() {
            break;
        }
        if bytes[..beg.len()].eq_ignore_ascii_case(beg)
            && bytes
                .get(beg.len())
                .is_none_or(|&b| is_ascii_whitespace(b) || b == b'>')
        {
            return Some(end);
        }
    }
    for (beg, end) in [
        (b"!--".as_slice(), "-->"),
        (b"?", "?>"),
        (b"![CDATA[", "]]>"),
    ] {
        if bytes.starts_with(beg) {
            return Some(end);
        }
    }
    (bytes.len() > 1 && bytes[0] == b'!' && bytes[1].is_ascii_alphabetic()).then_some(">")
}

pub(super) fn starts_html_block_type_6(data: &[u8]) -> bool {
    let tail = &data[usize::from(data.first() == Some(&b'/'))..];
    let n = scan_while(tail, |b| b.is_ascii_alphanumeric());
    if n == 0 || n > 10 {
        return false;
    }
    let mut needle = [b' '; 12];
    for (dst, &src) in needle[1..=n].iter_mut().zip(&tail[..n]) {
        *dst = src.to_ascii_lowercase();
    }
    let rest = &tail[n..];
    HTML_TAGS.windows(n + 2).any(|w| w == &needle[..n + 2])
        && (rest.is_empty()
            || matches!(rest[0], b' ' | b'\t' | b'\r' | b'\n' | b'>')
            || rest.starts_with(b"/>"))
}

pub(super) fn scan_autolink(text: &str, start: usize) -> Option<(usize, CowStr<'_>, LinkType)> {
    let bytes = &text.as_bytes()[start..];
    let scheme = scan_while(bytes, |b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+')
    });
    if bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && (2..=32).contains(&scheme)
        && bytes.get(scheme) == Some(&b':')
    {
        let rest = &bytes[scheme + 1..];
        let body = scan_while(rest, |b| b > b' ' && b != b'<' && b != b'>');
        if rest.get(body) == Some(&b'>') {
            let end = scheme + 1 + body;
            return Some((
                start + end + 1,
                text[start..start + end].into(),
                LinkType::Autolink,
            ));
        }
    }
    let local = scan_while(bytes, |b| {
        b.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_`{|}~-".contains(&b)
    });
    if local == 0 || bytes.get(local) != Some(&b'@') {
        return None;
    }
    let mut i = local + 1;
    loop {
        let len = scan_while(&bytes[i..], |b| b.is_ascii_alphanumeric() || b == b'-');
        if len == 0 || len > 63 || bytes[i] == b'-' || bytes[i + len - 1] == b'-' {
            return None;
        }
        i += len;
        if bytes.get(i) != Some(&b'.') {
            break;
        }
        i += 1;
    }
    (bytes.get(i) == Some(&b'>')).then(|| {
        (
            start + i + 1,
            text[start..start + i].into(),
            LinkType::Email,
        )
    })
}

pub(super) fn scan_inline_html_special(
    bytes: &[u8],
    i: usize,
    guard: &mut HtmlScanGuard,
) -> Option<usize> {
    if bytes[i] == b'?' {
        if i + 1 <= guard.processing {
            return None;
        }
        let mut p = i + 1;
        while let Some(off) = memchr(b'?', &bytes[p..]) {
            p += off + 1;
            if bytes.get(p) == Some(&b'>') {
                return Some(p + 1);
            }
        }
        guard.processing = p;
        return None;
    }
    let mut p = i + 2;
    match *bytes.get(i + 1)? {
        b'-' if p > guard.comment && bytes.get(p) == Some(&b'-') => {
            p -= 1;
            while let Some(off) = memchr(b'-', &bytes[p..]) {
                p += off + 1;
                guard.comment = p;
                if bytes.get(p..p + 2) == Some(b"->") {
                    return Some(p + 2);
                }
            }
            None
        }
        b'[' if bytes[p..].starts_with(b"CDATA[") && p > guard.cdata => {
            p = memchr(b']', &bytes[p + 6..]).map_or(bytes.len(), |off| p + 6 + off);
            let close = scan_repeat(&bytes[p..], b']');
            p += close;
            if close > 0 && bytes.get(p) == Some(&b'>') {
                Some(p + 1)
            } else {
                guard.cdata = p;
                None
            }
        }
        b if b.is_ascii_alphabetic() && p > guard.declaration => {
            p = memchr(b'>', &bytes[p..]).map_or(bytes.len(), |off| p + off);
            if bytes.get(p) == Some(&b'>') {
                Some(p + 1)
            } else {
                guard.declaration = p;
                None
            }
        }
        _ => None,
    }
}
