use std::borrow::Cow;
use std::fmt;

use nanocode_digest::{BLAKE3_OUTPUT_BYTES, blake3, xxh64};

use crate::dictionary::{self, Codec, Dictionary, LEVEL_MAX, Level};
use crate::formats::{BASE_VERSION, VERSION};
use crate::sim::{self, Mutation};

pub const VARINT_MAX: usize = 10;
pub const CHECK_BYTES: usize = 8;
pub const HASH_BYTES: usize = BLAKE3_OUTPUT_BYTES;
pub const ID_BYTES: usize = 16;
const GATE_FIXED: usize = 2;
const GATE_VARINTS: usize = 6;
pub const GATE_ENVELOPE_MAX: usize = GATE_FIXED + GATE_VARINTS * VARINT_MAX + CHECK_BYTES;
pub const ENTRY_HEADER_MAX: usize = 1 + VARINT_MAX;
pub const CHUNK_ENVELOPE: usize = HASH_BYTES + VARINT_MAX;
const SESSION_KEY_BYTES: usize = 8;
const KIND_BITS: u8 = 0b11;
const COMPRESSED: u8 = 1 << 2;
const CHUNKED: u8 = 1 << 3;
const FRAMED: u8 = 1 << 4;
const FLAGS_KNOWN: u8 = KIND_BITS | COMPRESSED | CHUNKED | FRAMED;
pub const FRAME_HASH: Hash = [0; HASH_BYTES];
const TEMPLATE_MARK: u8 = 0x00;
const VARINT_PAYLOAD_BITS: u32 = 7;
const VARINT_MORE: u8 = 1 << VARINT_PAYLOAD_BITS;
const VARINT_LOW: u64 = (1 << VARINT_PAYLOAD_BITS) - 1;
const SNAPSHOT_WINDOW_LOG: u32 = 20;
const SNAPSHOT_TABLE_LOG: u32 = 15;
const SNAPSHOT_READ_CHUNK: usize = 16 * 1024;
const KEPT_READ_BUFFER: usize = 64 * 1024;
const PROBE_LEVELS: [i32; 3] = [3, 1, 2];

pub type Hash = [u8; HASH_BYTES];
pub type ClientId = [u8; ID_BYTES];

macro_rules! tags {
    ($name:ident { $($variant:ident),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            #[must_use]
            pub const fn byte(self) -> u8 {
                self as u8
            }

            #[must_use]
            pub fn from_byte(byte: u8) -> Option<Self> {
                Self::ALL.get(usize::from(byte)).copied()
            }
        }
    };
}

tags!(Kind {
    Effect,
    Reply,
    Compaction,
    AtRisk
});
tags!(InputClass {
    Prompt,
    Steer,
    Edit,
    Harness,
    AgentMessage
});
tags!(Status {
    Ok,
    Error,
    Unknown,
    NotRun
});
tags!(ValueKind {
    Time,
    Id,
    Route,
    ContextNotice,
    TurnCost
});
tags!(Outcome {
    Completed,
    Failed,
    Cancelled,
    Interrupted
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChunkRef {
    pub hash: Hash,
    pub len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Inline(Vec<u8>),
    Chunks {
        total: u64,
        chunks: Vec<ChunkRef>,
    },
    Same {
        seq: u64,
        entry: u64,
    },
    Workspace {
        manifest: Hash,
        path: String,
        hash: Hash,
        len: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Text(String),
    ToolUse {
        id: String,
        tool: u64,
        input: Vec<u8>,
    },
    Thinking {
        text: String,
        signature: Vec<u8>,
    },
    Redacted(Vec<u8>),
    Native(Vec<u8>),
    Retrieve(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Input {
        class: InputClass,
        id: ClientId,
        content: Content,
    },
    Output {
        call: u64,
        blocks: Vec<Block>,
    },
    Result {
        call: u64,
        block: u64,
        status: Status,
        content: Content,
    },
    Template(Hash),
    Value {
        what: ValueKind,
        bytes: Vec<u8>,
    },
    Summary(Content),
    Seen(Vec<(u64, ClientId)>),
    Close(Outcome),
    Tools(Vec<String>),
}

const INPUT: u8 = 0x01;
const OUTPUT: u8 = 0x02;
const RESULT: u8 = 0x03;
const TEMPLATE: u8 = 0x04;
const VALUE: u8 = 0x05;
const SUMMARY: u8 = 0x06;
const SEEN: u8 = 0x07;
const CLOSE: u8 = 0x08;
const TOOLS: u8 = 0x09;

const TEXT: u8 = 0x01;
const TOOL_USE: u8 = 0x02;
const THINKING: u8 = 0x03;
const REDACTED: u8 = 0x04;
const NATIVE: u8 = 0x05;
const RETRIEVE: u8 = 0x06;

const INLINE: u8 = 0x00;
const CHUNKS: u8 = 0x01;
const SAME: u8 = 0x02;
const WORKSPACE: u8 = 0x03;

impl Content {
    #[must_use]
    pub const fn payload_len(&self) -> usize {
        match self {
            Self::Inline(bytes) => bytes.len(),
            Self::Chunks { chunks, .. } => chunks.len() * HASH_BYTES,
            Self::Same { .. } => 0,
            Self::Workspace { path, .. } => 2 * HASH_BYTES + path.len(),
        }
    }

    #[must_use]
    pub const fn bytes_len(&self) -> Option<u64> {
        match self {
            Self::Inline(bytes) => Some(bytes.len() as u64),
            Self::Chunks { total, .. } => Some(*total),
            Self::Workspace { len, .. } => Some(*len),
            Self::Same { .. } => None,
        }
    }
}

impl Block {
    #[must_use]
    pub const fn payload_len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::ToolUse { id, input, .. } => id.len() + input.len(),
            Self::Thinking { text, signature } => text.len() + signature.len(),
            Self::Redacted(bytes) | Self::Native(bytes) | Self::Retrieve(bytes) => bytes.len(),
        }
    }
}

impl Entry {
    #[must_use]
    pub fn payload_len(&self) -> usize {
        match self {
            Self::Input { content, .. } => ID_BYTES + content.payload_len(),
            Self::Output { blocks, .. } => blocks.iter().map(Block::payload_len).sum(),
            Self::Result { content, .. } | Self::Summary(content) => content.payload_len(),
            Self::Template(_) => HASH_BYTES,
            Self::Value { bytes, .. } => bytes.len(),
            Self::Seen(ids) => ids.iter().map(|(turn, _)| var_len(*turn) + ID_BYTES).sum(),
            Self::Close(_) => 0,
            Self::Tools(names) => names.iter().map(String::len).sum(),
        }
    }

    #[must_use]
    pub const fn content(&self) -> Option<&Content> {
        match self {
            Self::Input { content, .. } | Self::Result { content, .. } | Self::Summary(content) => {
                Some(content)
            }
            _ => None,
        }
    }

    pub(crate) const fn content_mut(&mut self) -> Option<&mut Content> {
        match self {
            Self::Input { content, .. } | Self::Result { content, .. } | Self::Summary(content) => {
                Some(content)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub epoch: u64,
    pub seq: u64,
    pub turn: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkRow {
    pub hash: Hash,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Encoded {
    pub header: Header,
    pub bytes: Vec<u8>,
    pub chunks: Vec<ChunkRow>,
    pub opened: Vec<ChunkRow>,
    pub plain: usize,
    pub plain_bytes: Option<(u8, Vec<u8>)>,
}

impl Encoded {
    #[must_use]
    pub fn plain_chunks(&self) -> &[ChunkRow] {
        if self.opened.is_empty() {
            &self.chunks
        } else {
            &self.opened
        }
    }

    #[must_use]
    pub fn into_plain_chunks(self) -> Vec<ChunkRow> {
        if self.opened.is_empty() {
            self.chunks
        } else {
            self.opened
        }
    }

    #[must_use]
    pub fn compressed(&self) -> Option<u64> {
        parse_envelope_header(&mut Reader::new(&self.bytes), true)
            .filter(|h| h.flags & FRAMED == 0)
            .map(|h| h.dictionary)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub header: Header,
    pub entries: Vec<Entry>,
    pub compressed: Option<u64>,
    pub chunked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireError {
    Truncated,
    Version(u8),
    Flags(u8),
    Tag { what: &'static str, byte: u8 },
    Utf8,
    Trailing(usize),
    Checksum { stored: u64, computed: u64 },
    Dictionary(u64),
    Length { declared: u64, actual: u64 },
    Codec(String),
    ChunkHash,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("gate record is truncated"),
            Self::Version(v) => write!(
                f,
                "gate record version {v} is not {BASE_VERSION} or {VERSION}"
            ),
            Self::Flags(flags) => write!(f, "gate record flags {flags:#04x} are unknown"),
            Self::Tag { what, byte } => write!(f, "unknown {what} tag {byte:#04x}"),
            Self::Utf8 => f.write_str("gate text is not UTF-8"),
            Self::Trailing(bytes) => write!(f, "{bytes} bytes follow the gate record"),
            Self::Checksum { stored, computed } => {
                write!(f, "gate check {stored:#018x} is not {computed:#018x}")
            }
            Self::Dictionary(id) => write!(f, "gate dictionary {id} is not shipped"),
            Self::Length { declared, actual } => {
                write!(f, "gate length {actual} is not the declared {declared}")
            }
            Self::Codec(error) => write!(f, "gate body does not decompress: {error}"),
            Self::ChunkHash => f.write_str("chunk row body does not match its hash"),
        }
    }
}

impl std::error::Error for WireError {}

#[must_use]
pub fn session_key(session: &str) -> u64 {
    let hash = blake3(session.as_bytes());
    u64::from_le_bytes(
        hash.as_bytes()[..SESSION_KEY_BYTES]
            .try_into()
            .expect("8 bytes"),
    )
}

pub fn put_var(out: &mut Vec<u8>, mut value: u64) {
    while value > VARINT_LOW {
        out.push((value & VARINT_LOW) as u8 | VARINT_MORE);
        value >>= VARINT_PAYLOAD_BITS;
    }
    out.push(value as u8);
}

#[must_use]
pub const fn var_len(mut value: u64) -> usize {
    let mut len = 1;
    while value > VARINT_LOW {
        value >>= VARINT_PAYLOAD_BITS;
        len += 1;
    }
    len
}

pub(crate) fn take_var(bytes: &[u8], at: &mut usize) -> Option<u64> {
    read_var("varint", || {
        let byte = *bytes.get(*at).ok_or(WireError::Truncated)?;
        *at += 1;
        Ok(byte)
    })
    .ok()
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_var(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn put_content(out: &mut Vec<u8>, content: &Content) {
    match content {
        Content::Inline(bytes) => {
            out.push(INLINE);
            put_bytes(out, bytes);
        }
        Content::Chunks { total, chunks } => {
            out.push(CHUNKS);
            put_var(out, *total);
            put_var(out, chunks.len() as u64);
            for chunk in chunks {
                out.extend_from_slice(&chunk.hash);
                put_var(out, chunk.len);
            }
        }
        Content::Same { seq, entry } => {
            out.push(SAME);
            put_var(out, *seq);
            put_var(out, *entry);
        }
        Content::Workspace {
            manifest,
            path,
            hash,
            len,
        } => {
            out.push(WORKSPACE);
            out.extend_from_slice(manifest);
            put_bytes(out, path.as_bytes());
            out.extend_from_slice(hash);
            put_var(out, *len);
        }
    }
}

fn put_block(out: &mut Vec<u8>, block: &Block) {
    match block {
        Block::Text(text) => {
            out.push(TEXT);
            put_bytes(out, text.as_bytes());
        }
        Block::ToolUse { id, tool, input } => {
            out.push(TOOL_USE);
            put_bytes(out, id.as_bytes());
            put_var(out, *tool);
            put_bytes(out, input);
        }
        Block::Thinking { text, signature } => {
            out.push(THINKING);
            put_bytes(out, text.as_bytes());
            put_bytes(out, signature);
        }
        Block::Redacted(bytes) | Block::Native(bytes) | Block::Retrieve(bytes) => {
            out.push(match block {
                Block::Redacted(_) => REDACTED,
                Block::Native(_) => NATIVE,
                _ => RETRIEVE,
            });
            put_bytes(out, bytes);
        }
    }
}

fn put_payload(out: &mut Vec<u8>, entry: &Entry) -> u8 {
    match entry {
        Entry::Input { class, id, content } => {
            out.push(class.byte());
            out.extend_from_slice(id);
            put_content(out, content);
            INPUT
        }
        Entry::Output { call, blocks } => {
            put_var(out, *call);
            put_var(out, blocks.len() as u64);
            for block in blocks {
                put_block(out, block);
            }
            OUTPUT
        }
        Entry::Result {
            call,
            block,
            status,
            content,
        } => {
            put_var(out, *call);
            put_var(out, *block);
            out.push(status.byte());
            put_content(out, content);
            RESULT
        }
        Entry::Template(digest) => {
            out.extend_from_slice(digest);
            TEMPLATE
        }
        Entry::Value { what, bytes } => {
            out.push(what.byte());
            put_bytes(out, bytes);
            VALUE
        }
        Entry::Summary(content) => {
            put_content(out, content);
            SUMMARY
        }
        Entry::Seen(ids) => {
            put_var(out, ids.len() as u64);
            for (turn, id) in ids {
                put_var(out, *turn);
                out.extend_from_slice(id);
            }
            SEEN
        }
        Entry::Close(outcome) => {
            out.push(outcome.byte());
            CLOSE
        }
        Entry::Tools(names) => {
            put_var(out, names.len() as u64);
            for name in names {
                put_bytes(out, name.as_bytes());
            }
            TOOLS
        }
    }
}

pub fn put_entry(out: &mut Vec<u8>, scratch: &mut Vec<u8>, entry: &Entry) {
    scratch.clear();
    let kind = put_payload(scratch, entry);
    out.push(kind);
    put_bytes(out, scratch);
}

#[must_use]
pub fn entries_body(entries: &[Entry]) -> Vec<u8> {
    let total = entries
        .iter()
        .map(|entry| ENTRY_HEADER_MAX + entry.payload_len())
        .sum();
    let mut body = Vec::with_capacity(total);
    let mut scratch = Vec::new();
    for entry in entries {
        put_entry(&mut body, &mut scratch, entry);
    }
    body
}

fn write_envelope(
    session_key: u64,
    version: u8,
    flags: u8,
    epoch: u64,
    seq: u64,
    turn: u64,
    dictionary: Option<u64>,
    plain_len: usize,
    body: &[u8],
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(GATE_ENVELOPE_MAX + body.len());
    bytes.push(version);
    bytes.push(flags);
    put_var(&mut bytes, epoch);
    put_var(&mut bytes, seq);
    put_var(&mut bytes, turn);
    if let Some(id) = dictionary {
        put_var(&mut bytes, id);
    }
    put_var(&mut bytes, plain_len as u64);
    put_var(&mut bytes, body.len() as u64);
    bytes.extend_from_slice(body);
    bytes.extend_from_slice(&xxh64(&bytes, session_key).to_le_bytes());
    bytes
}

pub fn encode(
    session_key: u64,
    header: Header,
    entries: &[Entry],
    chunks: Vec<ChunkRow>,
    codec: Codec,
) -> Result<Encoded, WireError> {
    let plain = entries_body(entries);
    let plain_len = plain.len();
    let mut flags = header.kind.byte();
    if !chunks.is_empty() {
        flags |= CHUNKED;
    }
    let (body, dictionary, kept_plain) = match codec {
        Codec::Plain => (plain, None, None),
        Codec::Zstd { level, dictionary } => {
            let frame = dictionary::compress(&plain, dictionary, level)?;
            if chunks.is_empty() && frame.len() + var_len(dictionary.id()) >= plain_len {
                (plain, None, None)
            } else {
                flags |= COMPRESSED;
                (
                    frame,
                    Some(dictionary.id()),
                    Some((level.get() as u8, plain)),
                )
            }
        }
    };
    let (chunks, opened) = match codec {
        Codec::Zstd { level, dictionary } if !chunks.is_empty() => {
            flags |= FRAMED;
            (vec![frame_chunks(&chunks, dictionary, level)?], chunks)
        }
        _ => (chunks, Vec::new()),
    };
    let version = if entries.iter().any(|entry| matches!(entry, Entry::Tools(_))) {
        VERSION
    } else {
        BASE_VERSION
    };
    let bytes = write_envelope(
        session_key,
        version,
        flags,
        header.epoch,
        header.seq,
        header.turn,
        dictionary,
        plain_len,
        &body,
    );
    Ok(Encoded {
        header,
        bytes,
        chunks,
        opened,
        plain: plain_len,
        plain_bytes: kept_plain,
    })
}

pub(crate) fn read_var(
    what: &'static str,
    mut next: impl FnMut() -> Result<u8, WireError>,
) -> Result<u64, WireError> {
    let mut value = 0_u64;
    for index in 0..VARINT_MAX {
        let byte = next()?;
        value |= (u64::from(byte) & VARINT_LOW) << (index as u32 * VARINT_PAYLOAD_BITS);
        if byte & VARINT_MORE == 0 {
            return Ok(value);
        }
    }
    Err(WireError::Tag {
        what,
        byte: VARINT_MORE,
    })
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn u8(&mut self) -> Result<u8, WireError> {
        let byte = *self.bytes.get(self.at).ok_or(WireError::Truncated)?;
        self.at += 1;
        Ok(byte)
    }

    fn var(&mut self) -> Result<u64, WireError> {
        read_var("varint", || self.u8())
    }

    fn take(&mut self, len: u64) -> Result<&'a [u8], WireError> {
        let len = usize::try_from(len).map_err(|_| WireError::Truncated)?;
        let end = self.at.checked_add(len).ok_or(WireError::Truncated)?;
        let bytes = self.bytes.get(self.at..end).ok_or(WireError::Truncated)?;
        self.at = end;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let mut array = [0; N];
        array.copy_from_slice(self.take(N as u64)?);
        Ok(array)
    }

    fn bytes(&mut self) -> Result<&'a [u8], WireError> {
        let len = self.var()?;
        self.take(len)
    }

    fn text(&mut self) -> Result<String, WireError> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| WireError::Utf8)
    }

    fn tag<T>(&mut self, what: &'static str, parse: fn(u8) -> Option<T>) -> Result<T, WireError> {
        let byte = self.u8()?;
        parse(byte).ok_or(WireError::Tag { what, byte })
    }

    const fn rest(&self) -> usize {
        self.bytes.len() - self.at
    }

    const fn done(&self) -> Result<(), WireError> {
        match self.rest() {
            0 => Ok(()),
            rest => Err(WireError::Trailing(rest)),
        }
    }
}

fn content(reader: &mut Reader<'_>) -> Result<Content, WireError> {
    match reader.u8()? {
        INLINE => Ok(Content::Inline(reader.bytes()?.to_vec())),
        CHUNKS => {
            let total = reader.var()?;
            let count = reader.var()?;
            let mut chunks = Vec::new();
            for _ in 0..count {
                chunks.push(ChunkRef {
                    hash: reader.array()?,
                    len: reader.var()?,
                });
            }
            let sum: u64 = chunks.iter().map(|chunk| chunk.len).sum();
            if sum != total {
                return Err(WireError::Length {
                    declared: total,
                    actual: sum,
                });
            }
            Ok(Content::Chunks { total, chunks })
        }
        SAME => Ok(Content::Same {
            seq: reader.var()?,
            entry: reader.var()?,
        }),
        WORKSPACE => Ok(Content::Workspace {
            manifest: reader.array()?,
            path: reader.text()?,
            hash: reader.array()?,
            len: reader.var()?,
        }),
        byte => Err(WireError::Tag {
            what: "content",
            byte,
        }),
    }
}

fn block(reader: &mut Reader<'_>) -> Result<Block, WireError> {
    match reader.u8()? {
        TEXT => Ok(Block::Text(reader.text()?)),
        TOOL_USE => Ok(Block::ToolUse {
            id: reader.text()?,
            tool: reader.var()?,
            input: reader.bytes()?.to_vec(),
        }),
        THINKING => Ok(Block::Thinking {
            text: reader.text()?,
            signature: reader.bytes()?.to_vec(),
        }),
        REDACTED => Ok(Block::Redacted(reader.bytes()?.to_vec())),
        NATIVE => Ok(Block::Native(reader.bytes()?.to_vec())),
        RETRIEVE => Ok(Block::Retrieve(reader.bytes()?.to_vec())),
        byte => Err(WireError::Tag {
            what: "block",
            byte,
        }),
    }
}

fn entry(kind: u8, reader: &mut Reader<'_>) -> Result<Entry, WireError> {
    let entry = match kind {
        INPUT => Entry::Input {
            class: reader.tag("input class", InputClass::from_byte)?,
            id: reader.array()?,
            content: content(reader)?,
        },
        OUTPUT => {
            let call = reader.var()?;
            let count = reader.var()?;
            let mut blocks = Vec::with_capacity(usize::try_from(count).unwrap_or(0).min(64));
            for _ in 0..count {
                blocks.push(block(reader)?);
            }
            Entry::Output { call, blocks }
        }
        RESULT => Entry::Result {
            call: reader.var()?,
            block: reader.var()?,
            status: reader.tag("status", Status::from_byte)?,
            content: content(reader)?,
        },
        TEMPLATE => Entry::Template(reader.array()?),
        VALUE => Entry::Value {
            what: reader.tag("value", ValueKind::from_byte)?,
            bytes: reader.bytes()?.to_vec(),
        },
        SUMMARY => Entry::Summary(content(reader)?),
        SEEN => {
            let count = reader.var()?;
            let mut ids = Vec::new();
            for _ in 0..count {
                ids.push((reader.var()?, reader.array()?));
            }
            Entry::Seen(ids)
        }
        CLOSE => Entry::Close(reader.tag("outcome", Outcome::from_byte)?),
        TOOLS => {
            let count = reader.var()?;
            let mut names = Vec::new();
            for _ in 0..count {
                names.push(reader.text()?);
            }
            Entry::Tools(names)
        }
        byte => {
            return Err(WireError::Tag {
                what: "entry",
                byte,
            });
        }
    };
    reader.done()?;
    Ok(entry)
}

pub fn decode_entries(body: &[u8]) -> Result<Vec<Entry>, WireError> {
    let mut reader = Reader::new(body);
    let mut entries = Vec::with_capacity(4);
    while reader.rest() > 0 {
        let kind = reader.u8()?;
        entries.push(entry(kind, &mut Reader::new(reader.bytes()?))?);
    }
    Ok(entries)
}

pub(crate) fn id_slots(body: &[u8], mut each: impl FnMut(usize)) -> Result<(), WireError> {
    let mut reader = Reader::new(body);
    while reader.rest() > 0 {
        let kind = reader.u8()?;
        let len = reader.var()?;
        let start = reader.at;
        let payload = reader.take(len)?;
        match kind {
            INPUT if payload.len() > ID_BYTES => each(start + 1),
            INPUT => return Err(WireError::Truncated),
            SEEN => {
                let mut ids = Reader::new(payload);
                for _ in 0..ids.var()? {
                    ids.var()?;
                    ids.take(ID_BYTES as u64)?;
                    each(start + ids.at - ID_BYTES);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_header(version: u8, flags: u8) -> Result<Kind, WireError> {
    if (version != BASE_VERSION && version != VERSION)
        || sim::mutated(Mutation::GateVersionForgotten)
    {
        return Err(WireError::Version(version));
    }
    if flags & !FLAGS_KNOWN != 0 {
        return Err(WireError::Flags(flags));
    }
    Kind::from_byte(flags & KIND_BITS).ok_or(WireError::Flags(flags))
}

fn check_version_entries(version: u8, entries: &[Entry]) -> Result<(), WireError> {
    if version == BASE_VERSION && entries.iter().any(|entry| matches!(entry, Entry::Tools(_))) {
        return Err(WireError::Tag {
            what: "entry",
            byte: TOOLS,
        });
    }
    Ok(())
}

pub fn decode(session_key: u64, bytes: &[u8]) -> Result<Decoded, WireError> {
    let mut reader = Reader::new(bytes);
    let version = reader.u8()?;
    let flags = reader.u8()?;
    let kind = validate_header(version, flags)?;
    let (epoch, seq, turn) = (reader.var()?, reader.var()?, reader.var()?);
    let compressed = (flags & COMPRESSED != 0)
        .then(|| reader.var())
        .transpose()?;
    let plain_len = reader.var()?;
    let body_len = reader.var()?;
    let whole = body_len.saturating_add(CHECK_BYTES as u64);
    let torn = sim::mutated(Mutation::TornAccepted) && (reader.rest() as u64) < whole;
    let body = reader.take(if torn {
        body_len.min(reader.rest() as u64)
    } else {
        body_len
    })?;
    if !torn && !sim::mutated(Mutation::ChecksumSkipped) {
        let computed = xxh64(&bytes[..reader.at], session_key);
        let stored = u64::from_le_bytes(reader.array()?);
        if stored != computed {
            return Err(WireError::Checksum { stored, computed });
        }
        reader.done()?;
    }
    let plain: Cow<'_, [u8]> = match compressed {
        None => Cow::Borrowed(body),
        Some(id) => {
            let dictionary = dictionary::shipped(id).ok_or(WireError::Dictionary(id))?;
            let decoded = dictionary::decompress(body, dictionary, Some(plain_len));
            Cow::Owned(if torn {
                decoded.unwrap_or_default()
            } else {
                decoded?
            })
        }
    };
    if plain.len() as u64 != plain_len && !torn {
        return Err(WireError::Length {
            declared: plain_len,
            actual: plain.len() as u64,
        });
    }
    let entries = if torn {
        decode_entries(&plain).unwrap_or_default()
    } else {
        decode_entries(&plain)?
    };
    check_version_entries(version, &entries)?;
    Ok(Decoded {
        header: Header {
            kind,
            epoch,
            seq,
            turn,
        },
        entries,
        compressed: compressed.filter(|_| flags & FRAMED == 0),
        chunked: flags & CHUNKED != 0,
    })
}

pub struct SnapshotWriter {
    sink: SnapshotSink,
    written: u64,
}

enum SnapshotSink {
    Plain(Vec<u8>),
    Zstd {
        encoder: nanocode_zstd::StreamingEncoder,
        dictionary: Dictionary,
    },
}

impl SnapshotWriter {
    fn opened(codec: Codec, plain: Vec<u8>) -> Result<Self, WireError> {
        let sink = match codec {
            Codec::Plain => SnapshotSink::Plain(plain),
            Codec::Zstd { level, dictionary } => {
                let tight = Level::new(LEVEL_MAX).unwrap_or(level);
                let encoder = nanocode_zstd::StreamingEncoder::windowed(
                    dictionary.bytes(),
                    tight.get(),
                    SNAPSHOT_WINDOW_LOG,
                )
                .map_err(|error| WireError::Codec(error.to_string()))?
                .tables(SNAPSHOT_TABLE_LOG);
                SnapshotSink::Zstd {
                    encoder,
                    dictionary,
                }
            }
        };
        Ok(Self { sink, written: 0 })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        self.written += bytes.len() as u64;
        match &mut self.sink {
            SnapshotSink::Plain(body) => {
                body.extend_from_slice(bytes);
                Ok(())
            }
            SnapshotSink::Zstd { encoder, .. } => encoder
                .write(bytes)
                .map_err(|error| WireError::Codec(error.to_string())),
        }
    }

    pub const fn written(&self) -> u64 {
        self.written
    }
}

pub fn seal_stream_with<E: From<WireError>>(
    codec: Codec,
    mut produce: impl FnMut(&mut SnapshotWriter) -> Result<(), E>,
) -> Result<(Option<u64>, Vec<u8>), E> {
    let mut writer = SnapshotWriter::opened(codec, Vec::new())?;
    produce(&mut writer)?;
    let written = writer.written;
    match writer.sink {
        SnapshotSink::Plain(body) => Ok((None, body)),
        SnapshotSink::Zstd {
            encoder,
            dictionary,
        } => {
            let frame = encoder
                .finish()
                .map_err(|error| WireError::Codec(error.to_string()))?;
            if (frame.len() as u64) < written {
                return Ok((Some(dictionary.id()), frame));
            }
            drop(frame);
            let mut plain = SnapshotWriter::opened(Codec::Plain, Vec::new())?;
            produce(&mut plain)?;
            assert_eq!(
                plain.written, written,
                "a snapshot stream writes the same bytes each time"
            );
            let SnapshotSink::Plain(body) = plain.sink else {
                unreachable!("a plain writer keeps its body")
            };
            Ok((None, body))
        }
    }
}

pub struct SnapshotReader<'a> {
    source: SnapshotSource<'a>,
    len: u64,
    read: u64,
}

enum SnapshotSource<'a> {
    Plain(&'a [u8]),
    Zstd {
        frame: &'a [u8],
        at: usize,
        finished: bool,
        decoder: Box<nanocode_zstd::StreamingDecoder>,
    },
}

impl<'a> SnapshotReader<'a> {
    pub fn frame(payload: &'a [u8], dictionary: Option<u64>) -> Result<Self, WireError> {
        let Some(id) = dictionary else {
            return Ok(Self {
                source: SnapshotSource::Plain(payload),
                len: payload.len() as u64,
                read: 0,
            });
        };
        let dictionary = dictionary::shipped(id).ok_or(WireError::Dictionary(id))?;
        let len = match nanocode_zstd::parse_frame_header(payload) {
            Ok(nanocode_zstd::FrameHeader::Zstandard(header)) => header.content_size,
            Ok(_) => None,
            Err(error) => return Err(WireError::Codec(error.to_string())),
        }
        .ok_or(WireError::Truncated)?;
        Ok(Self {
            source: SnapshotSource::Zstd {
                frame: payload,
                at: 0,
                finished: false,
                decoder: Box::new(dictionary::streaming(dictionary, len)?),
            },
            len,
            read: 0,
        })
    }

    #[must_use]
    pub const fn len(&self) -> u64 {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub const fn remaining(&self) -> u64 {
        self.len - self.read
    }

    pub fn read_exact(&mut self, out: &mut [u8]) -> Result<(), WireError> {
        if (out.len() as u64) > self.remaining() {
            return Err(WireError::Truncated);
        }
        match &mut self.source {
            SnapshotSource::Plain(payload) => {
                let at = usize::try_from(self.read).map_err(|_| WireError::Truncated)?;
                out.copy_from_slice(&payload[at..at + out.len()]);
            }
            SnapshotSource::Zstd {
                frame,
                at,
                finished,
                decoder,
            } => {
                let failed = |error: nanocode_zstd::Error| WireError::Codec(error.to_string());
                let mut filled = 0;
                while filled < out.len() {
                    let read = decoder.read(&mut out[filled..]);
                    filled += read;
                    if read > 0 {
                        continue;
                    }
                    if *at < frame.len() {
                        let end = (*at + decoder.input_wanted()).min(frame.len());
                        decoder.push(&frame[*at..end]).map_err(failed)?;
                        *at = end;
                    } else if !*finished {
                        decoder.finish().map_err(failed)?;
                        *finished = true;
                    } else {
                        return Err(WireError::Truncated);
                    }
                }
            }
        }
        self.read += out.len() as u64;
        Ok(())
    }

    pub fn read_vec(&mut self, len: u64) -> Result<Vec<u8>, WireError> {
        if len > self.remaining() {
            return Err(WireError::Truncated);
        }
        let mut out = vec![0; usize::try_from(len).map_err(|_| WireError::Truncated)?];
        self.read_exact(&mut out)?;
        Ok(out)
    }

    pub fn read_u8(&mut self) -> Result<u8, WireError> {
        let mut byte = [0; 1];
        self.read_exact(&mut byte)?;
        Ok(byte[0])
    }

    pub fn read_u64(&mut self) -> Result<u64, WireError> {
        let mut word = [0; 8];
        self.read_exact(&mut word)?;
        Ok(u64::from_le_bytes(word))
    }

    pub fn skip(&mut self, len: u64) -> Result<(), WireError> {
        if len > self.remaining() {
            return Err(WireError::Truncated);
        }
        if let SnapshotSource::Plain(_) = self.source {
            self.read += len;
            return Ok(());
        }
        self.each(len, |_| Ok(()))
    }

    pub fn each(
        &mut self,
        mut len: u64,
        mut chunk: impl FnMut(&[u8]) -> Result<(), WireError>,
    ) -> Result<(), WireError> {
        if len > self.remaining() {
            return Err(WireError::Truncated);
        }
        let mut scratch =
            vec![0; (SNAPSHOT_READ_CHUNK * 4).min(usize::try_from(len).unwrap_or(usize::MAX))];
        while len > 0 {
            let now = scratch
                .len()
                .min(usize::try_from(len).unwrap_or(usize::MAX));
            self.read_exact(&mut scratch[..now])?;
            chunk(&scratch[..now])?;
            len -= now as u64;
        }
        Ok(())
    }
}

pub fn seal_template(body: &[u8], level: Level) -> Result<Option<Vec<u8>>, WireError> {
    let dictionary = Dictionary::TEMPLATE_V1;
    let mut sealed = vec![TEMPLATE_MARK, crate::formats::TEMPLATE_VERSION];
    put_var(&mut sealed, dictionary.id());
    let frame = dictionary::compress(body, dictionary, level)?;
    sealed.extend_from_slice(&frame);
    assert!(
        sealed.len() > frame.len(),
        "a sealed template holds its header"
    );
    Ok((body.first() == Some(&TEMPLATE_MARK) || sealed.len() < body.len()).then_some(sealed))
}

pub fn open_template(digest: &Hash, stored: Vec<u8>) -> Result<Vec<u8>, WireError> {
    if stored.first() != Some(&TEMPLATE_MARK) || sim::mutated(Mutation::TemplateMarkIgnored) {
        return Ok(stored);
    }
    let mut reader = Reader::new(&stored);
    assert_eq!(
        reader.u8()?,
        TEMPLATE_MARK,
        "a sealed template starts with its mark"
    );
    let version = reader.u8()?;
    if version != crate::formats::TEMPLATE_VERSION {
        return Err(WireError::Version(version));
    }
    let id = reader.var()?;
    let dictionary = dictionary::shipped(id).ok_or(WireError::Dictionary(id))?;
    let frame = reader.take(reader.rest() as u64)?;
    let body = dictionary::decompress(frame, dictionary, None)?;
    if *blake3(&body).as_bytes() != *digest {
        return Err(WireError::ChunkHash);
    }
    Ok(body)
}

pub fn put_kept_header(out: &mut Vec<u8>, indexed: Option<&[String]>) {
    match indexed {
        None => out.push(0),
        Some(names) => {
            out.push(1);
            put_var(out, names.len() as u64);
            for name in names {
                put_bytes(out, name.as_bytes());
            }
        }
    }
}

pub fn put_kept_gate<'a>(
    out: &mut Vec<u8>,
    body: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    header: &Header,
    compressed: Option<u64>,
    entries: impl IntoIterator<Item = &'a Entry>,
) {
    body.clear();
    for entry in entries {
        put_entry(body, scratch, entry);
    }
    put_kept_gate_body(out, header, compressed, body);
}

pub fn put_kept_gate_body(
    out: &mut Vec<u8>,
    header: &Header,
    compressed: Option<u64>,
    body: &[u8],
) {
    out.push(header.kind.byte());
    put_var(out, header.epoch);
    put_var(out, header.seq);
    put_var(out, header.turn);
    match compressed {
        None => out.push(0),
        Some(id) => {
            out.push(1);
            put_var(out, id);
        }
    }
    put_bytes(out, body);
}

pub fn put_kept(
    out: &mut Vec<u8>,
    indexed: Option<&[String]>,
    gates: &[(Header, Option<u64>, Vec<&Entry>)],
) {
    put_kept_header(out, indexed);
    let (mut body, mut scratch) = (Vec::new(), Vec::new());
    for (header, compressed, entries) in gates {
        put_kept_gate(
            out,
            &mut body,
            &mut scratch,
            header,
            *compressed,
            entries.iter().copied(),
        );
    }
}

trait KeptRead {
    fn u8(&mut self) -> Result<u8, WireError>;
    fn take(&mut self, len: u64) -> Result<Cow<'_, [u8]>, WireError>;
    fn rest(&self) -> u64;

    fn var(&mut self) -> Result<u64, WireError> {
        read_var("varint", || self.u8())
    }

    fn bytes(&mut self) -> Result<Cow<'_, [u8]>, WireError> {
        let len = self.var()?;
        self.take(len)
    }

    fn text(&mut self) -> Result<String, WireError> {
        String::from_utf8(self.bytes()?.into_owned()).map_err(|_| WireError::Utf8)
    }

    fn tag<T>(&mut self, what: &'static str, parse: fn(u8) -> Option<T>) -> Result<T, WireError> {
        let byte = self.u8()?;
        parse(byte).ok_or(WireError::Tag { what, byte })
    }
}

impl KeptRead for Reader<'_> {
    fn u8(&mut self) -> Result<u8, WireError> {
        Reader::u8(self)
    }

    fn take(&mut self, len: u64) -> Result<Cow<'_, [u8]>, WireError> {
        Reader::take(self, len).map(Cow::Borrowed)
    }

    fn rest(&self) -> u64 {
        Reader::rest(self) as u64
    }
}

struct BufferedSnapshot<'r, 'a> {
    reader: &'r mut SnapshotReader<'a>,
    buffer: Vec<u8>,
    at: usize,
}

impl BufferedSnapshot<'_, '_> {
    fn fill(&mut self, count: usize) -> Result<bool, WireError> {
        if self.buffer.len() - self.at >= count {
            return Ok(true);
        }
        if count > KEPT_READ_BUFFER {
            return Ok(false);
        }
        self.buffer.drain(..self.at);
        self.at = 0;
        let held = self.buffer.len();
        let wanted = (KEPT_READ_BUFFER - held)
            .min(usize::try_from(self.reader.remaining()).unwrap_or(usize::MAX));
        if held + wanted < count {
            return Err(WireError::Truncated);
        }
        self.buffer.resize(held + wanted, 0);
        self.reader.read_exact(&mut self.buffer[held..])?;
        Ok(true)
    }
}

impl KeptRead for BufferedSnapshot<'_, '_> {
    fn u8(&mut self) -> Result<u8, WireError> {
        self.fill(1)?;
        let byte = self.buffer[self.at];
        self.at += 1;
        Ok(byte)
    }

    fn take(&mut self, len: u64) -> Result<Cow<'_, [u8]>, WireError> {
        let count = usize::try_from(len).map_err(|_| WireError::Truncated)?;
        if self.fill(count)? {
            let taken = &self.buffer[self.at..self.at + count];
            self.at += count;
            return Ok(Cow::Borrowed(taken));
        }
        let mut taken = Vec::with_capacity(count);
        taken.extend_from_slice(&self.buffer[self.at..]);
        self.at = self.buffer.len();
        let rest = count - taken.len();
        if (rest as u64) > self.reader.remaining() {
            return Err(WireError::Truncated);
        }
        let held = taken.len();
        taken.resize(held + rest, 0);
        self.reader.read_exact(&mut taken[held..])?;
        Ok(Cow::Owned(taken))
    }

    fn rest(&self) -> u64 {
        (self.buffer.len() - self.at) as u64 + self.reader.remaining()
    }
}

pub fn kept_gates_each<E: From<WireError>>(
    bytes: &[u8],
    on_gate: impl FnMut(Decoded) -> Result<(), E>,
) -> Result<Option<Vec<String>>, E> {
    kept_gates_read(&mut Reader::new(bytes), on_gate)
}

pub fn kept_gates_streamed<E: From<WireError>>(
    reader: &mut SnapshotReader<'_>,
    on_gate: impl FnMut(Decoded) -> Result<(), E>,
) -> Result<Option<Vec<String>>, E> {
    kept_gates_read(
        &mut BufferedSnapshot {
            reader,
            buffer: Vec::with_capacity(KEPT_READ_BUFFER),
            at: 0,
        },
        on_gate,
    )
}

fn kept_gates_read<E: From<WireError>>(
    reader: &mut impl KeptRead,
    mut on_gate: impl FnMut(Decoded) -> Result<(), E>,
) -> Result<Option<Vec<String>>, E> {
    let indexed = match reader.u8()? {
        0 => None,
        1 => {
            let count = reader.var()?;
            let mut names = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
            for _ in 0..count {
                names.push(reader.text()?);
            }
            Some(names)
        }
        byte => {
            return Err(WireError::Tag {
                what: "kept table",
                byte,
            }
            .into());
        }
    };
    while reader.rest() > 0 {
        let kind = reader.tag("kept gate", Kind::from_byte)?;
        let (epoch, seq, turn) = (reader.var()?, reader.var()?, reader.var()?);
        let compressed = match reader.u8()? {
            0 => None,
            1 => Some(reader.var()?),
            byte => {
                return Err(WireError::Tag {
                    what: "kept codec",
                    byte,
                }
                .into());
            }
        };
        let entries = decode_entries(&reader.bytes()?)?;
        on_gate(Decoded {
            header: Header {
                kind,
                epoch,
                seq,
                turn,
            },
            entries,
            compressed,
            chunked: false,
        })?;
    }
    Ok(indexed)
}

pub fn kept_gates(bytes: &[u8]) -> Result<(Option<Vec<String>>, Vec<Decoded>), WireError> {
    let mut gates = Vec::new();
    let indexed = kept_gates_each(bytes, |decoded| -> Result<(), WireError> {
        gates.push(decoded);
        Ok(())
    })?;
    Ok((indexed, gates))
}

#[must_use]
pub fn pack_chunks(rows: &[ChunkRow]) -> Vec<u8> {
    let mut packed = Vec::with_capacity(
        rows.iter()
            .map(|row| HASH_BYTES + var_len(row.body.len() as u64) + row.body.len())
            .sum(),
    );
    for row in rows {
        packed.extend_from_slice(&row.hash);
        put_bytes(&mut packed, &row.body);
    }
    packed
}

pub fn unpack_chunks(packed: &[u8]) -> Result<Vec<(Hash, &[u8])>, WireError> {
    let mut reader = Reader::new(packed);
    let mut rows = Vec::new();
    while reader.rest() > 0 {
        rows.push((reader.array::<HASH_BYTES>()?, reader.bytes()?));
    }
    Ok(rows)
}

fn frame_chunks(
    rows: &[ChunkRow],
    dictionary: Dictionary,
    level: Level,
) -> Result<ChunkRow, WireError> {
    let mut plain = Vec::with_capacity(rows.iter().map(|row| row.body.len()).sum());
    for row in rows {
        plain.extend_from_slice(&row.body);
    }
    let frame = dictionary::compress(&plain, dictionary, level)?;
    let mut body = Vec::with_capacity(
        var_len(dictionary.id())
            + var_len(rows.len() as u64)
            + rows.len() * CHUNK_ENVELOPE
            + frame.len(),
    );
    put_var(&mut body, dictionary.id());
    put_var(&mut body, rows.len() as u64);
    for row in rows {
        body.extend_from_slice(&row.hash);
        put_var(&mut body, row.body.len() as u64);
    }
    body.extend_from_slice(&frame);
    Ok(ChunkRow {
        hash: FRAME_HASH,
        body,
    })
}

pub enum GateChunks<'a> {
    Rows(Vec<(Hash, &'a [u8])>),
    Framed {
        plain: Vec<u8>,
        chunks: Vec<(Hash, usize, usize)>,
    },
}

impl<'a> GateChunks<'a> {
    pub fn open(rows: Vec<(Hash, &'a [u8])>) -> Result<Self, WireError> {
        match rows.as_slice() {
            [(hash, body)] if *hash == FRAME_HASH => Self::framed(body),
            _ => Ok(Self::Rows(rows)),
        }
    }

    pub fn framed(body: &[u8]) -> Result<Self, WireError> {
        let mut reader = Reader::new(body);
        let id = reader.var()?;
        let dictionary = dictionary::shipped(id).ok_or(WireError::Dictionary(id))?;
        let count = usize::try_from(reader.var()?).map_err(|_| WireError::Truncated)?;
        let mut chunks = Vec::with_capacity(count.min(reader.rest() / (HASH_BYTES + 1)));
        let mut total = 0_usize;
        for _ in 0..count {
            let hash = reader.array::<HASH_BYTES>()?;
            let len = usize::try_from(reader.var()?).map_err(|_| WireError::Truncated)?;
            let end = total.checked_add(len).ok_or(WireError::Truncated)?;
            chunks.push((hash, total, end));
            total = end;
        }
        let plain = dictionary::decompress(&body[reader.at..], dictionary, Some(total as u64))?;
        if plain.len() != total {
            return Err(WireError::Length {
                declared: total as u64,
                actual: plain.len() as u64,
            });
        }
        Ok(Self::Framed { plain, chunks })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Rows(rows) => rows.len(),
            Self::Framed { chunks, .. } => chunks.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn get(&self, ord: usize) -> Option<(Hash, &[u8])> {
        match self {
            Self::Rows(rows) => rows.get(ord).map(|(h, b)| (*h, *b)),
            Self::Framed { plain, chunks } => chunks.get(ord).map(|(h, s, e)| (*h, &plain[*s..*e])),
        }
    }

    #[must_use]
    pub fn into_owned_chunks(self) -> Vec<(Hash, Vec<u8>)> {
        match self {
            Self::Rows(rows) => rows.into_iter().map(|(h, b)| (h, b.to_vec())).collect(),
            Self::Framed { plain, chunks } => {
                if chunks.len() == 1 && chunks[0].1 == 0 && chunks[0].2 == plain.len() {
                    return vec![(chunks[0].0, plain)];
                }
                chunks
                    .into_iter()
                    .map(|(h, s, e)| (h, plain[s..e].to_vec()))
                    .collect()
            }
        }
    }
}

fn open_chunk(
    hash: &Hash,
    body: Cow<'_, [u8]>,
    compressed: Option<u64>,
) -> Result<Vec<u8>, WireError> {
    let body = match compressed {
        None => body.into_owned(),
        Some(id) => {
            let dictionary = dictionary::shipped(id).ok_or(WireError::Dictionary(id))?;
            dictionary::decompress(&body, dictionary, None)?
        }
    };
    if *blake3(&body).as_bytes() != *hash {
        return Err(WireError::ChunkHash);
    }
    Ok(body)
}

pub fn chunk_body(row: &ChunkRow, compressed: Option<u64>) -> Result<Vec<u8>, WireError> {
    open_chunk(&row.hash, Cow::Borrowed(&row.body), compressed)
}

pub fn into_chunk_body(row: ChunkRow, compressed: Option<u64>) -> Result<Vec<u8>, WireError> {
    open_chunk(&row.hash, Cow::Owned(row.body), compressed)
}

pub(crate) struct UnwrappedGate {
    pub version: u8,
    pub flags: u8,
    pub level: u8,
    pub epoch: u64,
    pub seq: u64,
    pub turn: u64,
    pub dictionary: u64,
    pub plain: Vec<u8>,
}

pub(crate) fn decode_plain(
    version: u8,
    flags: u8,
    epoch: u64,
    seq: u64,
    turn: u64,
    dictionary: u64,
    plain: &[u8],
) -> Result<Decoded, WireError> {
    let kind = validate_header(version, flags)?;
    let entries = decode_entries(plain)?;
    check_version_entries(version, &entries)?;
    Ok(Decoded {
        header: Header {
            kind,
            epoch,
            seq,
            turn,
        },
        entries,
        compressed: (flags & COMPRESSED != 0 && flags & FRAMED == 0).then_some(dictionary),
        chunked: flags & CHUNKED != 0,
    })
}

pub(crate) fn flags_kind(flags: u8) -> Option<Kind> {
    Kind::from_byte(flags & KIND_BITS)
}

struct EnvelopeHeader {
    version: u8,
    flags: u8,
    epoch: u64,
    seq: u64,
    turn: u64,
    dictionary: u64,
    plain_len: u64,
}

fn parse_envelope_header(
    reader: &mut Reader<'_>,
    expect_compressed: bool,
) -> Option<EnvelopeHeader> {
    let version = reader.u8().ok()?;
    if version != BASE_VERSION && version != VERSION {
        return None;
    }
    let flags = reader.u8().ok()?;
    if flags & !FLAGS_KNOWN != 0 || (flags & COMPRESSED != 0) != expect_compressed {
        return None;
    }
    let _kind = Kind::from_byte(flags & KIND_BITS)?;
    let (epoch, seq, turn) = (reader.var().ok()?, reader.var().ok()?, reader.var().ok()?);
    let dictionary = if expect_compressed {
        reader.var().ok()?
    } else {
        0
    };
    let plain_len = reader.var().ok()?;
    Some(EnvelopeHeader {
        version,
        flags,
        epoch,
        seq,
        turn,
        dictionary,
        plain_len,
    })
}

fn parse_verified_envelope<'a>(
    session_key: u64,
    bytes: &'a [u8],
    expect_compressed: bool,
) -> Option<(EnvelopeHeader, &'a [u8])> {
    let mut reader = Reader::new(bytes);
    let header = parse_envelope_header(&mut reader, expect_compressed)?;
    let body_len = reader.var().ok()?;
    let body = reader.take(body_len).ok()?;
    let computed = xxh64(&bytes[..reader.at], session_key);
    let stored = u64::from_le_bytes(reader.array().ok()?);
    (stored == computed && reader.done().is_ok()).then_some((header, body))
}

pub(crate) fn unwrap_plain_gate(session_key: u64, bytes: &[u8]) -> Option<UnwrappedGate> {
    let (h, body) = parse_verified_envelope(session_key, bytes, false)?;
    if h.plain_len != body.len() as u64 {
        return None;
    }
    let gate = UnwrappedGate {
        version: h.version,
        flags: h.flags,
        level: 0,
        epoch: h.epoch,
        seq: h.seq,
        turn: h.turn,
        dictionary: 0,
        plain: body.to_vec(),
    };
    (rewrap_plain_gate(session_key, &gate) == bytes).then_some(gate)
}

pub(crate) fn rewrap_plain_gate(session_key: u64, u: &UnwrappedGate) -> Vec<u8> {
    write_envelope(
        session_key,
        u.version,
        u.flags,
        u.epoch,
        u.seq,
        u.turn,
        None,
        u.plain.len(),
        &u.plain,
    )
}

pub(crate) fn record_plain(session_key: u64, bytes: &[u8]) -> Option<Vec<u8>> {
    compressed_plain(session_key, bytes)
        .or_else(|| unwrap_plain_gate(session_key, bytes).map(|gate| gate.plain))
}

pub(crate) fn compressed_plain(session_key: u64, bytes: &[u8]) -> Option<Vec<u8>> {
    let (h, body) = parse_verified_envelope(session_key, bytes, true)?;
    let dictionary = dictionary::shipped(h.dictionary)?;
    dictionary::decompress(body, dictionary, Some(h.plain_len)).ok()
}

pub(crate) fn unwrap_compressed_gate_known(
    bytes: &[u8],
    level: u8,
    plain: &[u8],
) -> Option<UnwrappedGate> {
    let h = parse_envelope_header(&mut Reader::new(bytes), true)?;
    (plain.len() as u64 == h.plain_len).then(|| UnwrappedGate {
        version: h.version,
        flags: h.flags,
        level,
        epoch: h.epoch,
        seq: h.seq,
        turn: h.turn,
        dictionary: h.dictionary,
        plain: plain.to_vec(),
    })
}

pub(crate) fn unwrap_compressed_gate(session_key: u64, bytes: &[u8]) -> Option<UnwrappedGate> {
    let (h, body) = parse_verified_envelope(session_key, bytes, true)?;
    let dictionary = dictionary::shipped(h.dictionary)?;
    let plain = dictionary::decompress(body, dictionary, Some(h.plain_len)).ok()?;
    if plain.len() as u64 != h.plain_len {
        return None;
    }
    let level = PROBE_LEVELS.into_iter().find(|&level| {
        Level::new(level)
            .and_then(|level| dictionary::compress(&plain, dictionary, level).ok())
            .is_some_and(|rebuilt| rebuilt == body)
    })?;
    Some(UnwrappedGate {
        version: h.version,
        flags: h.flags,
        level: level as u8,
        epoch: h.epoch,
        seq: h.seq,
        turn: h.turn,
        dictionary: h.dictionary,
        plain,
    })
}

pub(crate) fn rewrap_compressed_gate(
    session_key: u64,
    u: &UnwrappedGate,
) -> Result<Vec<u8>, WireError> {
    let dictionary =
        dictionary::shipped(u.dictionary).ok_or(WireError::Dictionary(u.dictionary))?;
    let level = Level::new(i32::from(u.level)).ok_or(WireError::Tag {
        what: "zstd level",
        byte: u.level,
    })?;
    let frame = dictionary::compress(&u.plain, dictionary, level)?;
    Ok(write_envelope(
        session_key,
        u.version,
        u.flags,
        u.epoch,
        u.seq,
        u.turn,
        Some(u.dictionary),
        u.plain.len(),
        &frame,
    ))
}

pub(crate) fn unwrap_chunks(
    packed: &[u8],
    dictionary: Dictionary,
    level: Level,
) -> Option<Vec<(Hash, Vec<u8>)>> {
    let rows = unpack_chunks(packed).ok()?;
    let mut plain_rows = Vec::with_capacity(rows.len());
    for (digest, body) in rows {
        let plain = dictionary::decompress(body, dictionary, None).ok()?;
        if *blake3(&plain).as_bytes() != digest
            || dictionary::compress(&plain, dictionary, level)
                .ok()
                .as_deref()
                != Some(body)
        {
            return None;
        }
        plain_rows.push((digest, plain));
    }
    Some(plain_rows)
}

pub(crate) fn rewrap_chunks(
    plain_rows: &[(Hash, &[u8])],
    dictionary: Dictionary,
    level: Level,
) -> Result<Vec<u8>, WireError> {
    let rows = plain_rows
        .iter()
        .map(|(digest, plain)| {
            Ok(ChunkRow {
                hash: *digest,
                body: dictionary::compress(plain, dictionary, level)?,
            })
        })
        .collect::<Result<Vec<_>, WireError>>()?;
    Ok(pack_chunks(&rows))
}
