use super::dndata::decode_lz4;
use super::numtext::S;
use alloc::string::String;
use core::cmp::Ordering;

const STR_BLOCK: usize = 512;

const T_UNIT: usize = 0;
const T_PER: usize = 1;
const T_COMPOUND: usize = 2;
const T_PERCENT_PER: usize = 3;
const T_REGIONAL: usize = 4;
const T_COMPACT: usize = 5;
const T_COMPACT_GAP: usize = 6;
const T_RELATIVE: usize = 7;
const T_RELATIVE_AUTO: usize = 8;
const T_LISTS: usize = 9;
const T_RANGES: usize = 10;
const T_PLURAL_RANGES: usize = 11;
const T_CURRENCY_NAMES: usize = 12;
const T_CURRENCY_SYMBOLS: usize = 13;

static DATA: &[u8] = include_bytes!("numdata.bin");

fn u16_at(off: usize) -> u16 {
    u16::from_le_bytes([DATA[off], DATA[off + 1]])
}

fn u32_at(off: usize) -> u32 {
    u32::from_le_bytes([DATA[off], DATA[off + 1], DATA[off + 2], DATA[off + 3]])
}

fn read_varint(buf: &[u8], pos: &mut usize) -> u16 {
    let mut val = 0u32;
    let mut shift = 0u32;
    loop {
        let b = buf[*pos];
        *pos += 1;
        val |= u32::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return val as u16;
        }
        shift += 7;
    }
}

fn read_varint_usize(buf: &[u8], pos: &mut usize) -> usize {
    let mut val = 0usize;
    let mut shift = 0u32;
    loop {
        let b = buf[*pos];
        *pos += 1;
        val |= usize::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return val;
        }
        shift += 7;
    }
}

fn key_id(s: &str) -> Option<u16> {
    let count = u32_at(0) as usize;
    let idx_off = u32_at(4) as usize;
    let strs_off = u32_at(8) as usize;
    let target = s.as_bytes();
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = usize::midpoint(lo, hi);
        let ent = idx_off + mid * 5;
        let off = usize::from(u16_at(ent));
        let len = usize::from(DATA[ent + 2]);
        match DATA[strs_off + off..strs_off + off + len].cmp(target) {
            Ordering::Equal => return Some(u16_at(ent + 3)),
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
        }
    }
    None
}

pub(super) fn text(id: u16) -> String {
    if id == 0 {
        return String::new();
    }
    let idx = usize::from(id);
    let blk = idx / STR_BLOCK;
    let in_blk = idx % STR_BLOCK;
    let dir = u32_at(16) as usize + blk * 12;
    let off = u32_at(dir) as usize;
    let comp_len = u32_at(dir + 4) as usize;
    let raw_len = u32_at(dir + 8) as usize;
    let raw = decode_lz4(&DATA[off..off + comp_len], raw_len);
    let blk_count = if blk + 1 < u32_at(12) as usize {
        STR_BLOCK
    } else {
        19934 - blk * STR_BLOCK
    };
    let mut pos = 0usize;
    let mut str_off = 0usize;
    let mut str_len = 0usize;
    for j in 0..blk_count {
        let len = read_varint_usize(&raw, &mut pos);
        if j < in_blk {
            str_off += len;
        } else if j == in_blk {
            str_len = len;
        }
    }
    let start = pos + str_off;
    String::from_utf8(raw[start..start + str_len].to_vec()).unwrap_or_default()
}

fn find_group(table: usize, locale: u16) -> Option<(usize, usize)> {
    let tdir = u32_at(20) as usize + table * 8;
    let gcount = u32_at(tdir) as usize;
    let goff = u32_at(tdir + 4) as usize;
    for i in 0..gcount {
        let g = goff + i * 8;
        if u16_at(g) == locale {
            return Some((u32_at(g + 2) as usize, usize::from(u16_at(g + 6))));
        }
    }
    None
}

fn has_locale(table: usize, locale: &str) -> bool {
    key_id(locale).is_some_and(|l| find_group(table, l).is_some())
}

fn read_plurals(pos: &mut usize, mask: u8) -> [S; 6] {
    let mut out = [S(0); 6];
    for (i, slot) in out.iter_mut().enumerate() {
        if mask & (1 << i) != 0 {
            *slot = S(read_varint(DATA, pos));
        }
    }
    out
}

pub(super) fn has_unit_locale(locale: &str) -> bool {
    has_locale(T_UNIT, locale)
}

pub(super) fn unit_pattern(locale: &str, unit: &str, disp: u8) -> Option<[S; 6]> {
    let l = key_id(locale)?;
    let u = key_id(unit)?;
    let (mut pos, rows) = find_group(T_UNIT, l)?;
    for _ in 0..rows {
        let ru = read_varint(DATA, &mut pos);
        let rd = DATA[pos];
        pos += 1;
        let mask = DATA[pos];
        pos += 1;
        let pl = read_plurals(&mut pos, mask);
        if ru == u && rd == disp {
            return Some(pl);
        }
    }
    None
}

pub(super) fn per_pattern(locale: &str, unit: &str, disp: u8) -> Option<S> {
    let l = key_id(locale)?;
    let u = key_id(unit)?;
    let (mut pos, rows) = find_group(T_PER, l)?;
    for _ in 0..rows {
        let ru = read_varint(DATA, &mut pos);
        let rd = DATA[pos];
        pos += 1;
        let pat = read_varint(DATA, &mut pos);
        if ru == u && rd == disp {
            return Some(S(pat));
        }
    }
    None
}

pub(super) fn has_compound_locale(locale: &str) -> bool {
    has_locale(T_COMPOUND, locale)
}

pub(super) fn compound_pattern(locale: &str, unit: &str, disp: u8) -> Option<[S; 6]> {
    let l = key_id(locale)?;
    let u = key_id(unit)?;
    let (mut pos, rows) = find_group(T_COMPOUND, l)?;
    for _ in 0..rows {
        let ru = read_varint(DATA, &mut pos);
        let rd = DATA[pos];
        pos += 1;
        let mask = DATA[pos];
        pos += 1;
        let pl = read_plurals(&mut pos, mask);
        if ru == u && rd == disp {
            return Some(pl);
        }
    }
    None
}

pub(super) fn has_percent_per_locale(locale: &str) -> bool {
    has_locale(T_PERCENT_PER, locale)
}

pub(super) fn percent_per(locale: &str, disp: u8) -> Option<[S; 6]> {
    let l = key_id(locale)?;
    let (mut pos, rows) = find_group(T_PERCENT_PER, l)?;
    for _ in 0..rows {
        let rd = DATA[pos];
        pos += 1;
        let mask = DATA[pos];
        pos += 1;
        let pl = read_plurals(&mut pos, mask);
        if rd == disp {
            return Some(pl);
        }
    }
    None
}

pub(super) fn has_regional_table(table: &str, key: &str) -> bool {
    let Some(t) = key_id(table) else {
        return false;
    };
    let Some(k) = key_id(key) else {
        return false;
    };
    let Some((mut pos, rows)) = find_group(T_REGIONAL, t) else {
        return false;
    };
    for _ in 0..rows {
        if read_varint(DATA, &mut pos) == k {
            return true;
        }
    }
    false
}

pub(super) fn has_compact_locale(locale: &str) -> bool {
    has_locale(T_COMPACT, locale)
}

pub(super) fn compact_pattern(locale: &str, long: bool, mag: u8) -> Option<(u8, [S; 6], S)> {
    let l = key_id(locale)?;
    let (mut pos, rows) = find_group(T_COMPACT, l)?;
    for _ in 0..rows {
        let rmag = DATA[pos];
        let rdiv = DATA[pos + 1];
        let mask = DATA[pos + 2];
        pos += 3;
        let rlong = mask & (1 << 6) != 0;
        let pl = read_plurals(&mut pos, mask);
        let one = if mask & (1 << 7) != 0 {
            S(read_varint(DATA, &mut pos))
        } else {
            S(0)
        };
        if rlong == long && rmag == mag {
            return Some((rdiv, pl, one));
        }
    }
    None
}

pub(super) fn compact_percent_gap(locale: &str) -> Option<S> {
    let l = key_id(locale)?;
    let (mut pos, rows) = find_group(T_COMPACT_GAP, l)?;
    if rows == 0 {
        return None;
    }
    Some(S(read_varint(DATA, &mut pos)))
}

pub(super) fn relative(locale: &str, unit: u8, style: u8, dir: u8, cat: &str) -> Option<S> {
    let l = key_id(locale)?;
    let c = key_id(cat)?;
    let want = (unit << 3) | (style << 1) | dir;
    let (mut pos, rows) = find_group(T_RELATIVE, l)?;
    for _ in 0..rows {
        let packed = DATA[pos];
        pos += 1;
        let rc = read_varint(DATA, &mut pos);
        let pat = read_varint(DATA, &mut pos);
        if packed == want && rc == c {
            return Some(S(pat));
        }
    }
    None
}

pub(super) fn has_relative_auto_locale(locale: &str) -> bool {
    has_locale(T_RELATIVE_AUTO, locale)
}

pub(super) fn relative_auto(locale: &str, unit: u8, style: u8, offset: i8) -> Option<S> {
    let l = key_id(locale)?;
    let want = (unit << 2) | style;
    let (mut pos, rows) = find_group(T_RELATIVE_AUTO, l)?;
    for _ in 0..rows {
        let packed = DATA[pos];
        let roff = DATA[pos + 1] as i8;
        pos += 2;
        let pat = read_varint(DATA, &mut pos);
        if packed == want && roff == offset {
            return Some(S(pat));
        }
    }
    None
}

pub(super) fn has_list_locale(locale: &str) -> bool {
    has_locale(T_LISTS, locale)
}

pub(super) fn list_pattern(locale: &str, ty: u8, style: u8) -> Option<[S; 4]> {
    let l = key_id(locale)?;
    let want = (ty << 2) | style;
    let (mut pos, rows) = find_group(T_LISTS, l)?;
    for _ in 0..rows {
        let packed = DATA[pos];
        pos += 1;
        let arr = [
            S(read_varint(DATA, &mut pos)),
            S(read_varint(DATA, &mut pos)),
            S(read_varint(DATA, &mut pos)),
            S(read_varint(DATA, &mut pos)),
        ];
        if packed == want {
            return Some(arr);
        }
    }
    None
}

pub(super) fn has_range_locale(locale: &str) -> bool {
    has_locale(T_RANGES, locale)
}

pub(super) fn range_row(locale: &str) -> Option<(S, S)> {
    let l = key_id(locale)?;
    let (mut pos, rows) = find_group(T_RANGES, l)?;
    if rows == 0 {
        return None;
    }
    let sep = S(read_varint(DATA, &mut pos));
    let approx = S(read_varint(DATA, &mut pos));
    Some((sep, approx))
}

pub(super) fn first_range_approx() -> S {
    let tdir = u32_at(20) as usize + T_RANGES * 8;
    let goff = u32_at(tdir + 4) as usize;
    let mut pos = u32_at(goff + 2) as usize;
    let _sep = read_varint(DATA, &mut pos);
    S(read_varint(DATA, &mut pos))
}

pub(super) fn plural_range(lang: &str, a: &str, b: &str) -> Option<&'static str> {
    let l = key_id(lang)?;
    let ka = key_id(a)?;
    let kb = key_id(b)?;
    let (mut pos, rows) = find_group(T_PLURAL_RANGES, l)?;
    for _ in 0..rows {
        let ra = read_varint(DATA, &mut pos);
        let rb = read_varint(DATA, &mut pos);
        let out = read_varint(DATA, &mut pos);
        if ra == ka && rb == kb {
            return match text(out).as_str() {
                "zero" => Some("zero"),
                "one" => Some("one"),
                "two" => Some("two"),
                "few" => Some("few"),
                "many" => Some("many"),
                "other" => Some("other"),
                _ => None,
            };
        }
    }
    None
}

pub(super) fn currency_name(locale: &str, code: &str) -> Option<[S; 6]> {
    let l = key_id(locale)?;
    let c = key_id(code)?;
    let (mut pos, rows) = find_group(T_CURRENCY_NAMES, l)?;
    for _ in 0..rows {
        let rc = read_varint(DATA, &mut pos);
        let mask = DATA[pos];
        pos += 1;
        let pl = read_plurals(&mut pos, mask);
        if rc == c {
            return Some(pl);
        }
    }
    None
}

pub(super) fn currency_symbol(locale: &str, code: &str) -> Option<(S, S)> {
    let l = key_id(locale)?;
    let c = key_id(code)?;
    let (mut pos, rows) = find_group(T_CURRENCY_SYMBOLS, l)?;
    for _ in 0..rows {
        let rc = read_varint(DATA, &mut pos);
        let flags = DATA[pos];
        pos += 1;
        let sym = if flags & 1 != 0 {
            rc
        } else {
            read_varint(DATA, &mut pos)
        };
        let nar = if flags & 2 != 0 {
            sym
        } else if flags & 4 != 0 {
            rc
        } else {
            read_varint(DATA, &mut pos)
        };
        if rc == c {
            return Some((S(sym), S(nar)));
        }
    }
    None
}
