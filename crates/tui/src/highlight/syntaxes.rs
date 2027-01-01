use super::grammar::{ClearAmount, Context, List, MatchPattern, Operation, Pattern, Scope, Syntax};
use std::sync::OnceLock;

const MAGIC: &[u8; 4] = b"NCSX";
const VERSION: u8 = 1;

const VARUINT_PAYLOAD_MASK: u8 = 0x7F;
const VARUINT_CONTINUATION: u8 = 0x80;
const VARUINT_PAYLOAD_BITS: u32 = 7;

const ATOMS_PER_HALF: usize = 4;
const ATOM_BITS: u32 = 16;
const ATOMS_PER_SCOPE: usize = 8;

const PATTERN_INCLUDE_BIT: u32 = 1;

const CONTEXT_USES_BACKREFS: u8 = 1 << 0;
const CONTEXT_META_SCOPE: u8 = 1 << 1;
const CONTEXT_META_CONTENT_SCOPE: u8 = 1 << 2;
const CONTEXT_PROTOTYPE: u8 = 1 << 3;
const CONTEXT_PATTERNS: u8 = 1 << 4;
const CONTEXT_CLEAR_SHIFT: u8 = 5;
const CONTEXT_CLEAR_MASK: u8 = 0b11;
const CLEAR_NONE: u8 = 0;
const CLEAR_ALL: u8 = 1;
const CLEAR_TOP_N: u8 = 2;

const MATCH_HAS_CAPTURES: u8 = 1 << 0;
const MATCH_SCOPE: u8 = 1 << 1;
const MATCH_CAPTURES: u8 = 1 << 2;
const MATCH_WITH_PROTOTYPE: u8 = 1 << 3;
const MATCH_OP_SHIFT: u8 = 4;
const MATCH_OP_MASK: u8 = 0b11;
const OP_NONE: u8 = 0;
const OP_POP: u8 = 1;
const OP_PUSH: u8 = 2;
const OP_SET: u8 = 3;

static DATA: &[u8] = include_bytes!("syntaxes.bin");
static TABLES: OnceLock<Tables> = OnceLock::new();

struct Tables {
    atoms: Box<[&'static str]>,
    scopes: Box<[Scope]>,
    regexes: Box<[&'static str]>,
    extension_lists: Box<[&'static str]>,
    syntaxes: Box<[Syntax]>,
    scope_lists: Box<[u16]>,
    context_lists: Box<[u32]>,
    pattern_lists: Box<[Pattern]>,
    capture_lists: Box<[(usize, List<u16>)]>,
    contexts: Box<[Context]>,
    matches: Box<[MatchPattern]>,
}

fn tables() -> &'static Tables {
    TABLES.get_or_init(decode)
}

pub(super) fn atoms() -> &'static [&'static str] {
    &tables().atoms
}

pub(super) fn scopes() -> &'static [Scope] {
    &tables().scopes
}

pub(super) fn regexes() -> &'static [&'static str] {
    &tables().regexes
}

pub(super) fn extension_lists() -> &'static [&'static str] {
    &tables().extension_lists
}

pub(super) fn syntaxes() -> &'static [Syntax] {
    &tables().syntaxes
}

pub(super) fn contexts() -> &'static [Context] {
    &tables().contexts
}

pub(super) fn matches() -> &'static [MatchPattern] {
    &tables().matches
}

pub(super) fn scope_lists() -> &'static [u16] {
    &tables().scope_lists
}

pub(super) fn context_lists() -> &'static [u32] {
    &tables().context_lists
}

pub(super) fn pattern_lists() -> &'static [Pattern] {
    &tables().pattern_lists
}

pub(super) fn capture_lists() -> &'static [(usize, List<u16>)] {
    &tables().capture_lists
}

struct Reader {
    bytes: &'static [u8],
    pos: usize,
}

impl Reader {
    const fn new(bytes: &'static [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    const fn is_empty(&self) -> bool {
        self.pos == self.bytes.len()
    }

    fn read_bytes(&mut self, len: usize) -> &'static [u8] {
        let end = self
            .pos
            .checked_add(len)
            .expect("embedded syntax slice overflows usize");
        assert!(end <= self.bytes.len(), "embedded syntax data is truncated");
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        slice
    }

    fn read_u8(&mut self) -> u8 {
        self.read_bytes(1)[0]
    }

    fn read_u16(&mut self) -> u16 {
        let bytes: [u8; 2] = self
            .read_bytes(2)
            .try_into()
            .expect("two bytes convert into u16");
        u16::from_le_bytes(bytes)
    }

    fn read_varuint(&mut self) -> u32 {
        let mut value = 0_u32;
        let mut shift = 0_u32;
        loop {
            let byte = self.read_u8();
            let payload = u32::from(byte & VARUINT_PAYLOAD_MASK);
            assert!(
                shift < u32::BITS && payload <= (u32::MAX >> shift),
                "embedded syntax varuint overflows u32"
            );
            value |= payload << shift;
            if byte & VARUINT_CONTINUATION == 0 {
                return value;
            }
            shift += VARUINT_PAYLOAD_BITS;
        }
    }

    fn read_count(&mut self) -> usize {
        usize::try_from(self.read_varuint()).expect("embedded syntax count fits usize")
    }

    fn read_str(&mut self) -> &'static str {
        let len = self.read_count();
        std::str::from_utf8(self.read_bytes(len)).expect("embedded syntax string is valid UTF-8")
    }

    fn read_list<T>(&mut self) -> List<T> {
        let start = self.read_varuint();
        let len = self.read_varuint();
        List::new(start, len)
    }

    fn read_table<T>(&mut self, mut decode_item: impl FnMut(&mut Self) -> T) -> Box<[T]> {
        let count = self.read_count();
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            items.push(decode_item(self));
        }
        items.into_boxed_slice()
    }

    fn read_scope(&mut self) -> Scope {
        let count = usize::from(self.read_u8());
        assert!(count <= ATOMS_PER_SCOPE, "scope atom count exceeds eight");
        let mut a = 0_u64;
        let mut b = 0_u64;
        for index in 0..count {
            let atom = u64::from(self.read_varuint());
            if index < ATOMS_PER_HALF {
                a |= atom << ((ATOMS_PER_HALF - 1 - index) as u32 * ATOM_BITS);
            } else {
                b |= atom << ((2 * ATOMS_PER_HALF - 1 - index) as u32 * ATOM_BITS);
            }
        }
        Scope::new(a, b)
    }

    fn read_pattern(&mut self) -> Pattern {
        let encoded = self.read_varuint();
        let index = encoded >> 1;
        if encoded & PATTERN_INCLUDE_BIT == 0 {
            Pattern::Match(index)
        } else {
            Pattern::Include(index)
        }
    }

    fn read_context(&mut self) -> Context {
        let flags = self.read_u8();
        let meta_scope = if flags & CONTEXT_META_SCOPE != 0 {
            self.read_list()
        } else {
            List::EMPTY
        };
        let meta_content_scope = if flags & CONTEXT_META_CONTENT_SCOPE != 0 {
            self.read_list()
        } else {
            List::EMPTY
        };
        let clear_scopes = match (flags >> CONTEXT_CLEAR_SHIFT) & CONTEXT_CLEAR_MASK {
            CLEAR_NONE => None,
            CLEAR_ALL => Some(ClearAmount::All),
            CLEAR_TOP_N => Some(ClearAmount::TopN(self.read_varuint())),
            tag => panic!("unknown embedded clear_scopes tag {tag}"),
        };
        let prototype = (flags & CONTEXT_PROTOTYPE != 0).then(|| self.read_varuint());
        let patterns = if flags & CONTEXT_PATTERNS != 0 {
            self.read_list()
        } else {
            List::EMPTY
        };
        Context {
            meta_scope,
            meta_content_scope,
            clear_scopes,
            prototype,
            uses_backrefs: flags & CONTEXT_USES_BACKREFS != 0,
            patterns,
        }
    }

    fn read_match(&mut self) -> MatchPattern {
        let flags = self.read_u8();
        let regex = self.read_varuint();
        let scope = if flags & MATCH_SCOPE != 0 {
            self.read_list()
        } else {
            List::EMPTY
        };
        let captures = if flags & MATCH_CAPTURES != 0 {
            self.read_list()
        } else {
            List::EMPTY
        };
        let operation = match (flags >> MATCH_OP_SHIFT) & MATCH_OP_MASK {
            OP_NONE => Operation::None,
            OP_POP => Operation::Pop,
            OP_PUSH => Operation::Push(self.read_list()),
            OP_SET => Operation::Set(self.read_list()),
            tag => panic!("unknown embedded operation tag {tag}"),
        };
        let with_prototype = (flags & MATCH_WITH_PROTOTYPE != 0).then(|| self.read_varuint());
        MatchPattern {
            has_captures: flags & MATCH_HAS_CAPTURES != 0,
            regex,
            scope,
            captures,
            operation,
            with_prototype,
        }
    }
}

fn decode() -> Tables {
    let mut reader = Reader::new(DATA);
    assert_eq!(
        reader.read_bytes(MAGIC.len()),
        MAGIC,
        "embedded syntax magic header mismatch"
    );
    assert_eq!(
        reader.read_u8(),
        VERSION,
        "embedded syntax version mismatch"
    );

    let atoms = reader.read_table(Reader::read_str);
    let scopes = reader.read_table(Reader::read_scope);
    let regexes = reader.read_table(Reader::read_str);
    let extension_lists = reader.read_table(Reader::read_str);
    let mut ext_offset = 0_u32;
    let syntaxes = reader.read_table(|reader| {
        let name = reader.read_str();
        let ext_len = reader.read_varuint();
        let file_extensions = List::new(ext_offset, ext_len);
        ext_offset = ext_offset
            .checked_add(ext_len)
            .expect("embedded syntax extension count overflows u32");
        let start = reader.read_varuint();
        Syntax {
            name,
            file_extensions,
            start,
        }
    });
    assert_eq!(
        ext_offset as usize,
        extension_lists.len(),
        "embedded syntax extension table length mismatch"
    );
    let scope_lists = reader.read_table(Reader::read_u16);
    let context_lists = reader.read_table(Reader::read_varuint);
    let pattern_lists = reader.read_table(Reader::read_pattern);
    let capture_lists = reader.read_table(|reader| (reader.read_count(), reader.read_list()));
    let contexts = reader.read_table(Reader::read_context);
    let matches = reader.read_table(Reader::read_match);

    assert!(reader.is_empty(), "embedded syntax data has trailing bytes");

    Tables {
        atoms,
        scopes,
        regexes,
        extension_lists,
        syntaxes,
        scope_lists,
        context_lists,
        pattern_lists,
        capture_lists,
        contexts,
        matches,
    }
}
