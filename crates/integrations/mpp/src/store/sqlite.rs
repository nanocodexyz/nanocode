use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 16] = b"SQLite format 3\0";
const INT_SIZES: [usize; 7] = [0, 1, 2, 3, 4, 6, 8];

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

struct Db {
    file: Vec<u8>,
    frames: HashMap<u32, Vec<u8>>,
    page_bytes: usize,
    usable: usize,
    pages: usize,
}

fn u32_be(b: &[u8], i: usize) -> Result<u32, String> {
    Ok(u32::from_be_bytes(
        b.get(i..i + 4)
            .ok_or_else(|| format!("truncated at byte {i}"))?
            .try_into()
            .unwrap(),
    ))
}

fn u16_be(b: &[u8], i: usize) -> Result<usize, String> {
    Ok(usize::from(u16::from_be_bytes(
        b.get(i..i + 2)
            .ok_or("cell pointer past its page")?
            .try_into()
            .unwrap(),
    )))
}

fn cksum(data: &[u8], be: bool, (mut s0, mut s1): (u32, u32)) -> (u32, u32) {
    let rd = |b: [u8; 4]| {
        if be {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        }
    };
    for c in data.as_chunks::<8>().0 {
        s0 = s0
            .wrapping_add(rd([c[0], c[1], c[2], c[3]]))
            .wrapping_add(s1);
        s1 = s1
            .wrapping_add(rd([c[4], c[5], c[6], c[7]]))
            .wrapping_add(s0);
    }
    (s0, s1)
}

fn read_opt(p: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(p) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

fn wal_frames(wal: &[u8], page_bytes: usize) -> Result<HashMap<u32, Vec<u8>>, String> {
    let mut out = HashMap::new();
    if wal.len() < 32 {
        return Ok(out);
    }
    let be = match u32_be(wal, 0)? {
        0x377f_0683 => true,
        0x377f_0682 => false,
        _ => return Ok(out),
    };
    if usize::try_from(u32_be(wal, 8)?).ok() != Some(page_bytes) {
        return Ok(out);
    }
    let salts = (u32_be(wal, 16)?, u32_be(wal, 20)?);
    let mut sums = cksum(&wal[..24], be, (0, 0));
    if sums != (u32_be(wal, 24)?, u32_be(wal, 28)?) {
        return Ok(out);
    }
    let (mut pend, fbytes, mut at) = (HashMap::new(), 24 + page_bytes, 32);
    while at + fbytes <= wal.len() {
        let (h, p) = (&wal[at..at + 24], &wal[at + 24..at + fbytes]);
        if (u32_be(h, 8)?, u32_be(h, 12)?) != salts {
            break;
        }
        sums = cksum(p, be, cksum(&h[..8], be, sums));
        if sums != (u32_be(h, 16)?, u32_be(h, 20)?) {
            break;
        }
        pend.insert(u32_be(h, 0)?, p.to_vec());
        if u32_be(h, 4)? != 0 {
            out.extend(pend.drain());
        }
        at += fbytes;
    }
    Ok(out)
}

impl Db {
    fn open(path: &Path) -> Result<Option<Self>, String> {
        let Some(file) = read_opt(path)? else {
            return Ok(None);
        };
        let mut wp = path.as_os_str().to_owned();
        wp.push("-wal");
        let wal = read_opt(&PathBuf::from(wp))?.unwrap_or_default();
        let marker = if file.len() >= 100 {
            if &file[..16] != MAGIC {
                return Err("not a SQLite database".into());
            }
            usize::from(u16::from_be_bytes([file[16], file[17]]))
        } else if wal.len() >= 32 {
            usize::try_from(u32_be(&wal, 8)?).map_err(|e| e.to_string())?
        } else {
            return Ok(None);
        };
        let pb = if marker == 1 { 65_536 } else { marker };
        if !(512..=65_536).contains(&pb) || !pb.is_power_of_two() {
            return Err(format!("invalid page size {marker}"));
        }
        let frames = wal_frames(&wal, pb)?;
        let mut db = Self {
            file,
            frames,
            page_bytes: pb,
            usable: pb,
            pages: 0,
        };
        let first = db.page(1)?.to_vec();
        if first.len() < 100 || &first[..16] != MAGIC {
            return Err("not a SQLite database".into());
        }
        db.usable = pb - usize::from(first[20]);
        if !matches!(u32_be(&first, 56)?, 0 | 1) {
            return Err(format!("unsupported text encoding {}", u32_be(&first, 56)?));
        }
        let last = db.frames.keys().copied().max().unwrap_or(0);
        db.pages = (db.file.len() / pb).max(usize::try_from(last).map_err(|e| e.to_string())?);
        Ok(Some(db))
    }

    fn page(&self, n: u32) -> Result<&[u8], String> {
        if let Some(p) = self.frames.get(&n) {
            return Ok(p);
        }
        let i = usize::try_from(n)
            .ok()
            .and_then(|v| v.checked_sub(1))
            .ok_or_else(|| format!("invalid page number {n}"))?;
        self.file
            .get(i * self.page_bytes..(i + 1) * self.page_bytes)
            .ok_or_else(|| format!("page {n} is past the end of the file"))
    }

    fn payload(&self, page: &[u8], at: usize, total: usize) -> Result<Vec<u8>, String> {
        let (u, max_l) = (self.usable, self.usable - 35);
        if total <= max_l {
            return page
                .get(at..at + total)
                .map(<[u8]>::to_vec)
                .ok_or_else(|| "cell runs past its page".into());
        }
        let min_l = (u - 12) * 32 / 255 - 23;
        let cand = min_l + (total - min_l) % (u - 4);
        let loc = if cand <= max_l { cand } else { min_l };
        let mut out = page
            .get(at..at + loc)
            .ok_or("cell runs past its page")?
            .to_vec();
        let (mut next, mut seen) = (u32_be(page, at + loc)?, 0);
        while out.len() < total {
            seen += 1;
            if next == 0 || seen > self.pages {
                return Err("broken overflow chain".into());
            }
            let p = self.page(next)?;
            next = u32_be(p, 0)?;
            let c = &p[4..u];
            out.extend_from_slice(&c[..(total - out.len()).min(c.len())]);
        }
        Ok(out)
    }

    fn table(&self, root: u32) -> Result<Vec<Vec<Value>>, String> {
        let (mut rows, mut stack, mut seen) = (Vec::new(), vec![root], 0);
        while let Some(n) = stack.pop() {
            seen += 1;
            if seen > self.pages {
                return Err("table b-tree has a cycle".into());
            }
            let p = self.page(n)?;
            let off = if n == 1 { 100 } else { 0 };
            let kind = *p.get(off).ok_or("empty page")?;
            let hdr = match kind {
                0x0d => 8,
                0x05 => 12,
                other => return Err(format!("page {n} has unexpected type {other}")),
            };
            let mut kids = Vec::new();
            for c in 0..u16_be(p, off + 3)? {
                let at = u16_be(p, off + hdr + 2 * c)?;
                if kind == 0x0d {
                    let (total, at) = varint(p, at)?;
                    let (_, at) = varint(p, at)?;
                    let total = usize::try_from(total).map_err(|e| e.to_string())?;
                    rows.push(record(&self.payload(p, at, total)?)?);
                } else {
                    kids.push(u32_be(p, at)?);
                }
            }
            if kind == 0x05 {
                kids.push(u32_be(p, off + 8)?);
                stack.extend(kids.into_iter().rev());
            }
        }
        Ok(rows)
    }
}

fn varint(b: &[u8], mut at: usize) -> Result<(u64, usize), String> {
    let mut v = 0u64;
    for i in 0..9 {
        let byte = *b.get(at).ok_or("varint runs past its page")?;
        at += 1;
        if i == 8 {
            return Ok(((v << 8) | u64::from(byte), at));
        }
        v = (v << 7) | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Ok((v, at));
        }
    }
    Ok((v, at))
}

fn record(payload: &[u8]) -> Result<Vec<Value>, String> {
    let (hdr, mut at) = varint(payload, 0)?;
    let end = usize::try_from(hdr).map_err(|e| e.to_string())?;
    let mut types = Vec::new();
    while at < end {
        let (s, next) = varint(payload, at)?;
        types.push(s);
        at = next;
    }
    let (mut body, mut vals) = (end, Vec::with_capacity(types.len()));
    for s in types {
        let sz = match s {
            0..=6 => INT_SIZES[s as usize],
            7 => 8,
            8 | 9 => 0,
            12.. => usize::try_from((s - 12) / 2).map_err(|e| e.to_string())?,
            other => return Err(format!("reserved serial type {other}")),
        };
        let b = payload
            .get(body..body + sz)
            .ok_or("record value runs past its payload")?;
        body += sz;
        vals.push(match s {
            0 => Value::Null,
            1..=6 => {
                let init = if b.first().is_some_and(|x| x & 0x80 != 0) {
                    -1i64
                } else {
                    0
                };
                Value::Integer(b.iter().fold(init, |v, &x| (v << 8) | i64::from(x)))
            }
            7 => Value::Real(f64::from_be_bytes(b.try_into().unwrap())),
            8 | 9 => Value::Integer((s - 8) as i64),
            s if s >= 13 && s % 2 == 1 => {
                Value::Text(String::from_utf8(b.to_vec()).map_err(|e| e.to_string())?)
            }
            _ => Value::Blob(b.to_vec()),
        });
    }
    Ok(vals)
}

fn ident(def: &str) -> Option<String> {
    let mut chars = def.chars();
    let close = match chars.next()? {
        '"' => '"',
        '`' => '`',
        '[' => ']',
        _ => {
            return Some(
                def.split(|c: char| c.is_whitespace() || c == '(')
                    .next()?
                    .to_owned(),
            );
        }
    };
    let (mut name, mut rest) = (String::new(), chars.peekable());
    while let Some(c) = rest.next() {
        if c == close {
            if close != ']' && rest.peek() == Some(&close) {
                rest.next();
                name.push(close);
                continue;
            }
            return Some(name);
        }
        name.push(c);
    }
    None
}

fn columns(sql: &str) -> Result<Vec<String>, String> {
    let body = sql
        .find('(')
        .zip(sql.rfind(')'))
        .and_then(|(a, b)| sql.get(a + 1..b))
        .ok_or("table definition has no columns")?;
    let (mut defs, mut depth, mut q, mut start) = (Vec::new(), 0usize, None, 0);
    for (i, c) in body.char_indices() {
        match (q, c) {
            (Some(qc), c) if c == qc || (qc == '[' && c == ']') => q = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`' | '[') => q = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => {
                defs.push(&body[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    defs.push(&body[start..]);
    Ok(defs
        .into_iter()
        .map(str::trim)
        .filter(|d| {
            let head = d
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            !d.is_empty()
                && !["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"].contains(&head.as_str())
        })
        .filter_map(ident)
        .collect())
}

pub(super) fn read_table(
    path: &Path,
    table: &str,
) -> Result<Option<Vec<BTreeMap<String, Value>>>, String> {
    let Some(db) = Db::open(path)? else {
        return Ok(None);
    };
    let schema = db.table(1)?;
    let Some(e) = schema.iter().find(|e| {
        matches!(e.first(), Some(Value::Text(k)) if k == "table")
            && matches!(e.get(1), Some(Value::Text(n)) if n.eq_ignore_ascii_case(table))
    }) else {
        return Ok(None);
    };
    let Some(Value::Integer(root)) = e.get(3) else {
        return Err(format!("table {table} has no root page"));
    };
    let root = u32::try_from(*root).map_err(|e| e.to_string())?;
    let Some(Value::Text(sql)) = e.get(4) else {
        return Err(format!("table {table} has no definition"));
    };
    let names = columns(sql)?;
    Ok(Some(
        db.table(root)?
            .into_iter()
            .map(|v| names.iter().cloned().zip(v).collect())
            .collect(),
    ))
}
