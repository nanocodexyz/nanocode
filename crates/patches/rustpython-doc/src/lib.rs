#![no_std]
#![allow(long_running_const_eval)]

#[derive(Clone, Copy, Debug)]
pub struct DocRef {
    pub offset: u32,
    pub len: u32,
}

const INDEX_BLOB: &[u8] = include_bytes!("index.bin");

pub static BLOB: &[u8] = include_bytes!("docs.bin");

const ENTRY_COUNT: usize = read_u32(INDEX_BLOB, 0) as usize;
const KEY_BYTES_LEN: usize = read_u32(INDEX_BLOB, 4) as usize;
const DOC_COUNT: usize = read_u16(INDEX_BLOB, 8) as usize;
const DICT_COUNT: usize = INDEX_BLOB[10] as usize;
const DOC_LENS_OFFSET: usize = 11;
const DICT_OFFSET: usize = DOC_LENS_OFFSET + DOC_COUNT * 2;

const fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

const fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

const fn parse_dict() -> ([(u16, usize, usize); 128], usize) {
    let mut dict = [(0u16, 0usize, 0usize); 128];
    let mut pos = DICT_OFFSET;
    let mut i = 0;
    while i < DICT_COUNT {
        let doc_id = read_u16(INDEX_BLOB, pos);
        let suf_len = INDEX_BLOB[pos + 2] as usize;
        pos += 3;
        dict[i] = (doc_id, pos, suf_len);
        pos += suf_len;
        i += 1;
    }
    (dict, pos)
}

const fn decode_key_bytes() -> [u8; KEY_BYTES_LEN] {
    let (dict, mut pos) = parse_dict();
    let mut out = [0u8; KEY_BYTES_LEN];
    let mut write_pos = 0;
    let mut prev_start = 0;
    let mut i = 0;
    while i < ENTRY_COUNT {
        let prefix_len = INDEX_BLOB[pos] as usize;
        let tag = INDEX_BLOB[pos + 1];
        pos += 2;
        let (suf_off, suf_len) = if tag & 0x80 != 0 {
            let entry = dict[(tag & 0x7f) as usize];
            (entry.1, entry.2)
        } else {
            let suf_len = tag as usize;
            let suf_off = pos + 2;
            pos = suf_off + suf_len;
            (suf_off, suf_len)
        };
        let key_start = write_pos;
        let mut j = 0;
        while j < prefix_len {
            out[write_pos] = out[prev_start + j];
            write_pos += 1;
            j += 1;
        }
        let mut k = 0;
        while k < suf_len {
            out[write_pos] = INDEX_BLOB[suf_off + k];
            write_pos += 1;
            k += 1;
        }
        prev_start = key_start;
        i += 1;
    }
    assert!(write_pos == KEY_BYTES_LEN);
    out
}

const fn decode_doc_refs() -> [DocRef; DOC_COUNT + 1] {
    let mut refs = [DocRef { offset: 0, len: 0 }; DOC_COUNT + 1];
    let mut offset = 0u32;
    let mut i = 0;
    while i < DOC_COUNT {
        let len = read_u16(INDEX_BLOB, DOC_LENS_OFFSET + i * 2) as u32;
        refs[i + 1] = DocRef { offset, len };
        offset += len;
        i += 1;
    }
    refs
}

const fn decode_entries(
    key_bytes: &'static [u8; KEY_BYTES_LEN],
) -> [(&'static str, DocRef); ENTRY_COUNT] {
    let (dict, mut pos) = parse_dict();
    let doc_refs = decode_doc_refs();
    let all_keys = match core::str::from_utf8(key_bytes) {
        Ok(s) => s,
        Err(_) => panic!("invalid utf-8 in index.bin"),
    };
    let mut out = [("", DocRef { offset: 0, len: 0 }); ENTRY_COUNT];
    let mut rest = all_keys;
    let mut i = 0;
    while i < ENTRY_COUNT {
        let prefix_len = INDEX_BLOB[pos] as usize;
        let tag = INDEX_BLOB[pos + 1];
        pos += 2;
        let (doc_id, suf_len) = if tag & 0x80 != 0 {
            let entry = dict[(tag & 0x7f) as usize];
            (entry.0 as usize, entry.2)
        } else {
            let suf_len = tag as usize;
            let doc_id = read_u16(INDEX_BLOB, pos) as usize;
            pos += 2 + suf_len;
            (doc_id, suf_len)
        };
        let (key, next) = rest.split_at(prefix_len + suf_len);
        out[i] = (key, doc_refs[doc_id]);
        rest = next;
        i += 1;
    }
    assert!(rest.is_empty());
    out
}

static KEY_BYTES: [u8; KEY_BYTES_LEN] = decode_key_bytes();

static DB_ENTRIES: [(&'static str, DocRef); ENTRY_COUNT] = decode_entries(&KEY_BYTES);

pub static DB: &[(&str, DocRef)] = &DB_ENTRIES;

const fn cmp_bytes(left: &[u8], right: &[u8]) -> i8 {
    let n = if left.len() < right.len() {
        left.len()
    } else {
        right.len()
    };
    let mut i = 0;
    while i < n {
        if left[i] != right[i] {
            return if left[i] < right[i] { -1 } else { 1 };
        }
        i += 1;
    }
    if left.len() == right.len() {
        0
    } else if left.len() < right.len() {
        -1
    } else {
        1
    }
}

const fn composed_len(
    prefix: &[u8],
    module: &[u8],
    class: &[u8],
    attr: &[u8],
    has_attr: bool,
) -> usize {
    let mut n = prefix.len() + module.len() + 1 + class.len();
    if has_attr {
        n += 1 + attr.len();
    }
    n
}

const fn composed_byte(
    index: usize,
    prefix: &[u8],
    module: &[u8],
    class: &[u8],
    attr: &[u8],
) -> u8 {
    let mut index = index;
    if index < prefix.len() {
        return prefix[index];
    }
    index -= prefix.len();
    if index < module.len() {
        return module[index];
    }
    index -= module.len();
    if index == 0 {
        return b'.';
    }
    index -= 1;
    if index < class.len() {
        return class[index];
    }
    index -= class.len();
    if index == 0 {
        return b'.';
    }
    attr[index - 1]
}

const fn cmp_composed(
    key: &[u8],
    prefix: &[u8],
    module: &[u8],
    class: &[u8],
    attr: &[u8],
    has_attr: bool,
) -> i8 {
    let query_len = composed_len(prefix, module, class, attr, has_attr);
    let n = if key.len() < query_len {
        key.len()
    } else {
        query_len
    };
    let mut i = 0;
    while i < n {
        let query = composed_byte(i, prefix, module, class, attr);
        if key[i] != query {
            return if key[i] < query { -1 } else { 1 };
        }
        i += 1;
    }
    if key.len() == query_len {
        0
    } else if key.len() < query_len {
        -1
    } else {
        1
    }
}

const fn find_composed(
    prefix: &[u8],
    module: &[u8],
    class: &[u8],
    attr: &[u8],
    has_attr: bool,
) -> Option<DocRef> {
    let mut lo = 0;
    let mut hi = DB.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let ord = cmp_composed(DB[mid].0.as_bytes(), prefix, module, class, attr, has_attr);
        if ord == 0 {
            return Some(DB[mid].1);
        } else if ord < 0 {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

const fn eq(left: &str, right: &str) -> bool {
    cmp_bytes(left.as_bytes(), right.as_bytes()) == 0
}

const fn starts_with_underscore(module: &str) -> bool {
    let bytes = module.as_bytes();
    !bytes.is_empty() && bytes[0] == b'_'
}

const fn strip_underscore(module: &str) -> Option<&str> {
    let bytes = module.as_bytes();
    if bytes.len() <= 1 || bytes[0] != b'_' {
        return None;
    }
    match core::str::from_utf8(bytes.split_at(1).1) {
        Ok(rest) => Some(rest),
        Err(_) => None,
    }
}

const fn nonempty(doc: Option<DocRef>) -> Option<DocRef> {
    match doc {
        Some(doc) if doc.len != 0 => Some(doc),
        _ => None,
    }
}

const fn find_named(
    prefix: &[u8],
    module: &str,
    class: &str,
    attr: Option<&str>,
) -> Option<DocRef> {
    match attr {
        Some(attr) => find_composed(
            prefix,
            module.as_bytes(),
            class.as_bytes(),
            attr.as_bytes(),
            true,
        ),
        None => find_composed(prefix, module.as_bytes(), class.as_bytes(), b"", false),
    }
}

#[must_use]
pub const fn get(key: &str) -> Option<DocRef> {
    let key = key.as_bytes();
    let mut lo = 0;
    let mut hi = DB.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let ord = cmp_bytes(DB[mid].0.as_bytes(), key);
        if ord == 0 {
            return Some(DB[mid].1);
        } else if ord < 0 {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

#[must_use]
pub const fn get_attr(module: &str, class: &str, attr: &str) -> Option<DocRef> {
    find_composed(
        b"",
        module.as_bytes(),
        class.as_bytes(),
        attr.as_bytes(),
        true,
    )
}

#[must_use]
pub const fn get_qualified(
    module: &str,
    class: &str,
    attr: Option<&str>,
    allow_builtins: bool,
) -> Option<DocRef> {
    if let Some(doc) = nonempty(find_named(b"", module, class, attr)) {
        return Some(doc);
    }
    if eq(module, "os")
        && let Some(doc) = nonempty(find_named(b"", "posix", class, attr))
    {
        return Some(doc);
    }
    if (eq(module, "os") || eq(module, "posix"))
        && let Some(doc) = nonempty(find_named(b"", "nt", class, attr))
    {
        return Some(doc);
    }
    if eq(module, "nt")
        && let Some(doc) = nonempty(find_named(b"", "posix", class, attr))
    {
        return Some(doc);
    }
    if let Some(stripped) = strip_underscore(module)
        && let Some(doc) = nonempty(find_named(b"", stripped, class, attr))
    {
        return Some(doc);
    }
    if !module.is_empty()
        && !starts_with_underscore(module)
        && let Some(doc) = nonempty(find_named(b"_", module, class, attr))
    {
        return Some(doc);
    }
    if allow_builtins && !eq(module, "builtins") && !starts_with_underscore(module) {
        return nonempty(find_named(b"", "builtins", class, attr));
    }
    None
}

#[must_use]
pub const fn class_attr_doc(module: Option<&str>, class: &str, attr: &str) -> Option<DocRef> {
    let module = match module {
        Some(module) => module,
        None => "builtins",
    };
    get_qualified(module, class, Some(attr), true)
}
