use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Ordering;

pub(super) const LANGS: [&str; 45] = [
    "en", "de", "fr", "es", "it", "pt", "nl", "ja", "zh", "ko", "ru", "pl", "tr", "ar", "hi", "id",
    "vi", "th", "sv", "da", "nb", "fi", "cs", "el", "he", "uk", "ro", "hu", "bn", "fa", "ms", "ta",
    "ca", "sk", "bg", "hr", "sr", "lt", "lv", "et", "sl", "fil", "sw", "ur", "no",
];

pub(super) const NONE: u8 = u8::MAX;

const VAL_BLOCK: usize = 1024;

static DATA: &[u8] = include_bytes!("dndata.bin");

fn u16_at(off: usize) -> u16 {
    u16::from_le_bytes([DATA[off], DATA[off + 1]])
}

fn u32_at(off: usize) -> u32 {
    u32::from_le_bytes([DATA[off], DATA[off + 1], DATA[off + 2], DATA[off + 3]])
}

fn read_varint(buf: &[u8], pos: &mut usize) -> u32 {
    let mut val = 0u32;
    let mut shift = 0u32;
    loop {
        let b = buf[*pos];
        *pos += 1;
        val |= u32::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return val;
        }
        shift += 7;
    }
}

fn unzigzag(n: u32) -> i64 {
    i64::from(n >> 1) ^ -i64::from(n & 1)
}

pub(super) fn decode_lz4(src: &[u8], out_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(out_len);
    let mut pos = 0usize;
    while pos < src.len() {
        let token = src[pos];
        pos += 1;
        let mut lit_len = usize::from(token >> 4);
        if lit_len == 15 {
            loop {
                let b = src[pos];
                pos += 1;
                lit_len += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        out.extend_from_slice(&src[pos..pos + lit_len]);
        pos += lit_len;
        if pos >= src.len() {
            break;
        }
        let dist = usize::from(u16::from_le_bytes([src[pos], src[pos + 1]]));
        pos += 2;
        let mut match_len = usize::from(token & 15) + 4;
        if (token & 15) == 15 {
            loop {
                let b = src[pos];
                pos += 1;
                match_len += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        for _ in 0..match_len {
            let b = out[out.len() - dist];
            out.push(b);
        }
    }
    out
}

fn find_key(key: &str) -> Option<u32> {
    let count = u32_at(0) as usize;
    let offsets_off = u32_at(4) as usize;
    let data_off = u32_at(8) as usize;
    let target = key.as_bytes();
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = usize::midpoint(lo, hi);
        let s = usize::from(u16_at(offsets_off + mid * 2));
        let e = usize::from(u16_at(offsets_off + (mid + 1) * 2));
        match DATA[data_off + s..data_off + e].cmp(target) {
            Ordering::Equal => return Some(mid as u32),
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
        }
    }
    None
}

fn value_string(val_id: u32) -> String {
    let idx = val_id as usize;
    let blk = idx / VAL_BLOCK;
    let in_blk = idx % VAL_BLOCK;
    let dir = u32_at(16) as usize + blk * 12;
    let off = u32_at(dir) as usize;
    let comp_len = u32_at(dir + 4) as usize;
    let raw_len = u32_at(dir + 8) as usize;
    let raw = decode_lz4(&DATA[off..off + comp_len], raw_len);
    let mut start = 0usize;
    let mut seen = 0usize;
    for (i, &b) in raw.iter().enumerate() {
        if b == b'\n' {
            if seen == in_blk {
                return String::from_utf8(raw[start..i].to_vec()).unwrap_or_default();
            }
            seen += 1;
            start = i + 1;
        }
    }
    String::from_utf8(raw[start..].to_vec()).unwrap_or_default()
}

pub(super) fn lookup(table: u8, key: &str) -> Option<String> {
    if table == NONE {
        return None;
    }
    let want_key = find_key(key)?;
    let dir = u32_at(24) as usize + usize::from(table) * 12;
    let off = u32_at(dir) as usize;
    let comp_len = u32_at(dir + 4) as usize;
    let raw_len = u32_at(dir + 8) as usize;
    let raw = decode_lz4(&DATA[off..off + comp_len], raw_len);
    let mut pos = 0usize;
    let count = read_varint(&raw, &mut pos);
    let mut cur_key = 0u32;
    let mut cur_val = 0i64;
    for i in 0..count {
        let kd = read_varint(&raw, &mut pos);
        let vd = read_varint(&raw, &mut pos);
        cur_key = if i == 0 { kd } else { cur_key + 1 + kd };
        cur_val += unzigzag(vd);
        if cur_key == want_key {
            return Some(value_string(cur_val as u32));
        }
        if cur_key > want_key {
            return None;
        }
    }
    None
}

pub(super) fn tables(locale: &str) -> (u8, u8) {
    let mut p = locale.split('-');
    let lang = p.next().unwrap_or("en");
    let rest: Vec<&str> = p.collect();
    let script = rest.iter().find(|s| s.len() == 4).copied().unwrap_or("");
    let region = rest
        .iter()
        .find(|s| s.len() == 2 || s.len() == 3)
        .copied()
        .unwrap_or("");
    let base = match lang {
        "de" => 1,
        "fr" => 2,
        "es" => 3,
        "it" => 4,
        "pt" => 5,
        "nl" => 6,
        "ja" => 7,
        "zh" => 8,
        "ko" => 9,
        "ru" => 10,
        "pl" => 11,
        "tr" => 12,
        "ar" => 13,
        "hi" => 14,
        "id" => 15,
        "vi" => 16,
        "th" => 17,
        "sv" => 18,
        "da" => 19,
        "nb" => 20,
        "fi" => 21,
        "cs" => 22,
        "el" => 23,
        "he" => 24,
        "uk" => 25,
        "ro" => 26,
        "hu" => 27,
        "bn" => 28,
        "fa" => 29,
        "ms" => 30,
        "ta" => 31,
        "ca" => 32,
        "sk" => 33,
        "bg" => 34,
        "hr" => 35,
        "sr" => 36,
        "lt" => 37,
        "lv" => 38,
        "et" => 39,
        "sl" => 40,
        "fil" => 41,
        "sw" => 42,
        "ur" => 43,
        "no" => 20,
        _ => 0,
    };
    let overlay = match (lang, script, region) {
        ("zh", "Hant", _) | ("zh", "", "TW" | "HK" | "MO") => 44,
        ("es", _, "MX") => 48,
        ("de", _, "AT") => 50,
        ("pt", _, r) if !r.is_empty() && r != "BR" => 45,
        ("en", _, r)
            if !r.is_empty()
                && !matches!(r, "US" | "AS" | "GU" | "MH" | "MP" | "PR" | "UM" | "VI") =>
        {
            46
        }
        ("es", _, r) if !r.is_empty() && !matches!(r, "ES" | "EA" | "IC" | "GQ" | "PH") => 47,
        ("fr", _, "CA") => 49,
        ("sr", "Latn", _) => 51,
        _ => NONE,
    };
    (overlay, base)
}
