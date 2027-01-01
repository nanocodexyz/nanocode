mod fse;
mod huffman;
mod literals;
mod matcher;
mod sequences;

use std::sync::{Arc, OnceLock};

use crate::{
    block::{BLOCK_HEADER_SIZE, BLOCK_SIZE_MAX, BlockType},
    entropy::bitstream::highbit32,
    error::{Error, Result},
    frame::ZSTD_MAGIC_NUMBER,
};
use huffman::Huffman;
use matcher::{Emitter, Matcher, Strategy};
use sequences::SequenceCoder;

const WINDOW_LOG_MIN: u32 = 10;
const HASH_LOG_MIN: u32 = 6;
const DRAIN_BYTES: usize = 1 << 18;
const TABLE_LOG_MAX: u32 = 32;

pub const LEVELS_SUPPORTED: std::ops::RangeInclusive<i32> = 1..=4;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Parameters {
    window_log: u32,
    chain_log: u32,
    hash_log: u32,
    match_min: u32,
    strategy: Strategy,
}

type LevelTuple = (u32, u32, u32, u32, Strategy);

const LEVELS: [[LevelTuple; 4]; 4] = [
    [
        (19, 13, 14, 7, Strategy::Fast),
        (20, 15, 16, 6, Strategy::Fast),
        (21, 16, 17, 5, Strategy::DoubleFast),
        (21, 16, 16, 4, Strategy::Lazy),
    ],
    [
        (18, 13, 14, 6, Strategy::Fast),
        (18, 14, 14, 5, Strategy::DoubleFast),
        (18, 16, 16, 4, Strategy::DoubleFast),
        (18, 14, 14, 4, Strategy::Lazy),
    ],
    [
        (17, 12, 13, 6, Strategy::Fast),
        (17, 13, 15, 5, Strategy::Fast),
        (17, 15, 16, 5, Strategy::DoubleFast),
        (17, 14, 14, 4, Strategy::Lazy),
    ],
    [
        (14, 14, 15, 5, Strategy::Fast),
        (14, 14, 15, 4, Strategy::Fast),
        (14, 14, 15, 4, Strategy::DoubleFast),
        (15, 15, 15, 4, Strategy::Lazy),
    ],
];

fn choose(
    level: i32,
    content: usize,
    dictionary: usize,
    window_cap: u32,
    table_log: u32,
) -> Result<Parameters> {
    let level = if level == 0 { 3 } else { level };
    if !LEVELS_SUPPORTED.contains(&level) {
        return Err(Error::InvalidParameter(
            "the encoder implements compression levels 1 to 4 and 0 for the default",
        ));
    }
    let total = content + dictionary;
    let class = [256 * 1024, 128 * 1024, 16 * 1024]
        .iter()
        .filter(|&&s| total <= s)
        .count();
    let (wl, cl, hl, mm, strategy) = LEVELS[class][(level - 1) as usize];
    let total_log = if total < 1 << HASH_LOG_MIN {
        HASH_LOG_MIN
    } else {
        highbit32((total - 1) as u32) + 1
    };
    Ok(Parameters {
        window_log: wl.min(total_log).min(window_cap).max(WINDOW_LOG_MIN),
        chain_log: cl.min(total_log).min(table_log - 1).max(HASH_LOG_MIN),
        hash_log: hl.min(total_log + 1).min(table_log).max(HASH_LOG_MIN),
        match_min: mm,
        strategy,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PrimedKey {
    strategy: Strategy,
    hash_log: u32,
    chain_log: u32,
    match_min: u32,
}

struct PrimedTables {
    key: PrimedKey,
    long: Vec<(u16, u16)>,
    short: Vec<(u16, u16)>,
    primed_end: usize,
}

pub struct PreparedDictionary {
    bytes: &'static [u8],
    slots: [OnceLock<Arc<PrimedTables>>; 16],
}

impl PreparedDictionary {
    #[must_use]
    pub fn new(bytes: &'static [u8]) -> Self {
        Self {
            bytes,
            slots: std::array::from_fn(|_| OnceLock::new()),
        }
    }

    fn tables(&self, key: PrimedKey) -> Arc<PrimedTables> {
        for slot in &self.slots {
            if let Some(entry) = slot.get()
                && entry.key == key
            {
                return Arc::clone(entry);
            }
        }
        let mut matcher = Matcher::new(
            key.strategy,
            key.hash_log,
            key.chain_log,
            key.match_min,
            0,
            true,
        );
        let primed_end = self.bytes.len().saturating_sub(8);
        matcher.prime_range(self.bytes, 0, primed_end);
        let (long, short) = matcher.collect_sparse();
        let entry = Arc::new(PrimedTables {
            key,
            long,
            short,
            primed_end,
        });
        for slot in &self.slots {
            if slot.get().is_none() {
                if slot.set(Arc::clone(&entry)).is_ok() {
                    return entry;
                }
                if let Some(stored) = slot.get()
                    && stored.key == key
                {
                    return Arc::clone(stored);
                }
            }
        }
        entry
    }

    pub fn compress(&self, content: &[u8], level: i32) -> Result<Vec<u8>> {
        if self.bytes.is_empty() {
            return compress(content, level);
        }
        let chosen = choose(
            level,
            content.len(),
            self.bytes.len(),
            u32::MAX,
            TABLE_LOG_MAX,
        )?;
        let primed = (content.len() >= 8
            && self.bytes.len() <= usize::from(u16::MAX)
            && chosen.hash_log <= 16
            && chosen.chain_log <= 16)
            .then(|| {
                self.tables(PrimedKey {
                    strategy: chosen.strategy,
                    hash_log: chosen.hash_log,
                    chain_log: chosen.chain_log,
                    match_min: chosen.match_min,
                })
            });
        let mut joined = Vec::with_capacity(self.bytes.len() + content.len());
        joined.extend_from_slice(self.bytes);
        joined.extend_from_slice(content);
        Ok(compress_joined(
            &joined,
            self.bytes.len(),
            chosen,
            primed.as_deref(),
        ))
    }
}

pub fn compress(content: &[u8], level: i32) -> Result<Vec<u8>> {
    let chosen = choose(level, content.len(), 0, u32::MAX, TABLE_LOG_MAX)?;
    Ok(compress_joined(content, 0, chosen, None))
}

pub fn compress_with_dictionary(content: &[u8], dictionary: &[u8], level: i32) -> Result<Vec<u8>> {
    if dictionary.is_empty() {
        return compress(content, level);
    }
    let chosen = choose(
        level,
        content.len(),
        dictionary.len(),
        u32::MAX,
        TABLE_LOG_MAX,
    )?;
    let mut joined = Vec::with_capacity(dictionary.len() + content.len());
    joined.extend_from_slice(dictionary);
    joined.extend_from_slice(content);
    Ok(compress_joined(&joined, dictionary.len(), chosen, None))
}

fn compress_joined(
    data: &[u8],
    dict_len: usize,
    chosen: Parameters,
    primed: Option<&PrimedTables>,
) -> Vec<u8> {
    let content_len = data.len() - dict_len;
    let window = 1usize << chosen.window_log;
    let single_segment = content_len <= window;
    let mut out = Vec::with_capacity(content_len.min(BLOCK_SIZE_MAX) + BLOCK_HEADER_SIZE + 14);
    write_frame_header(
        &mut out,
        content_len as u64,
        chosen.window_log,
        single_segment,
    );
    let distance_max = if single_segment { data.len() } else { window };
    let block_max = if single_segment {
        BLOCK_SIZE_MAX
    } else {
        window.min(BLOCK_SIZE_MAX)
    };
    let mut encoder = Encoder::new(
        chosen,
        distance_max,
        content_len.min(block_max),
        primed.is_some(),
    );
    if let Some(tables) = primed {
        encoder.matcher.apply_sparse(&tables.long, &tables.short);
        encoder
            .matcher
            .prime_range(data, tables.primed_end, dict_len);
    } else {
        encoder.matcher.prime_range(data, 0, dict_len);
    }
    if dict_len == data.len() {
        out.extend_from_slice(&block_header(true, BlockType::Raw, 0));
    } else {
        let mut pos = dict_len;
        while pos < data.len() {
            let end = (pos + block_max).min(data.len());
            encoder.block(&mut out, data, pos, end, end == data.len());
            pos = end;
        }
    }
    out
}

struct WindowStream {
    encoder: Encoder,
    window: usize,
    position: usize,
}

impl WindowStream {
    fn new(chosen: Parameters, position: usize) -> Self {
        let window = 1usize << chosen.window_log;
        Self {
            encoder: Encoder::new(chosen, window, window.min(BLOCK_SIZE_MAX), false),
            window,
            position,
        }
    }

    fn emit(
        &mut self,
        data: &mut Vec<u8>,
        out: &mut Vec<u8>,
        flush_all: bool,
        last: bool,
    ) -> usize {
        let block_max = self.window.min(BLOCK_SIZE_MAX);
        while data.len() - self.position > block_max {
            let end = self.position + block_max;
            self.encoder.block(out, data, self.position, end, false);
            self.position = end;
        }
        if flush_all && self.position < data.len() {
            self.encoder
                .block(out, data, self.position, data.len(), last);
            self.position = data.len();
        }
        if last {
            return 0;
        }
        let keep = self.window + 1;
        if self.position > keep + DRAIN_BYTES {
            let shift = self.position - keep;
            data.drain(..shift);
            self.position -= shift;
            self.encoder.matcher.rebase(shift);
            shift
        } else {
            0
        }
    }
}

pub struct StreamingEncoder {
    level: i32,
    window_log: u32,
    table_log: u32,
    dictionary: usize,
    data: Vec<u8>,
    held: usize,
    streamed: Option<(WindowStream, Vec<u8>, u64)>,
}

impl StreamingEncoder {
    pub fn new(dictionary: &[u8], level: i32) -> Result<Self> {
        Self::windowed(dictionary, level, u32::MAX)
    }

    pub fn windowed(dictionary: &[u8], level: i32, window_log: u32) -> Result<Self> {
        let chosen = choose(level, 1 << 30, dictionary.len(), window_log, TABLE_LOG_MAX)?;
        let window = 1usize << chosen.window_log;
        let mut data = Vec::with_capacity(dictionary.len() + BLOCK_SIZE_MAX);
        data.extend_from_slice(dictionary);
        Ok(Self {
            level,
            window_log,
            table_log: TABLE_LOG_MAX,
            dictionary: dictionary.len(),
            data,
            held: dictionary.len() + window + 1 + DRAIN_BYTES + 2 * BLOCK_SIZE_MAX,
            streamed: None,
        })
    }

    pub fn tables(mut self, table_log: u32) -> Self {
        assert!(table_log > HASH_LOG_MIN);
        self.table_log = table_log;
        self
    }

    pub const fn content_len(&self) -> u64 {
        let buffered = (self.data.len() - self.dictionary) as u64;
        match &self.streamed {
            Some((_, _, drained)) => *drained + buffered,
            None => buffered,
        }
    }

    pub fn write(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            let (now, rest) = bytes.split_at(bytes.len().min(BLOCK_SIZE_MAX));
            bytes = rest;
            if self.data.len() + now.len() > self.data.capacity() {
                let wanted = self.held.max(self.data.len() + now.len());
                self.data.reserve_exact(wanted - self.data.len());
            }
            self.data.extend_from_slice(now);
            if self.streamed.is_none() {
                let content = self.data.len() - self.dictionary;
                let chosen = choose(
                    self.level,
                    1 << 30,
                    self.dictionary,
                    self.window_log,
                    self.table_log,
                )?;
                if content > (1usize << chosen.window_log) && content + self.dictionary > 1 << 20 {
                    let mut out = Vec::with_capacity(14 + BLOCK_SIZE_MAX);
                    write_frame_header(&mut out, u64::from(u32::MAX), chosen.window_log, false);
                    let mut ws = WindowStream::new(chosen, self.dictionary);
                    ws.encoder
                        .matcher
                        .prime_range(&self.data, 0, self.dictionary);
                    self.streamed = Some((ws, out, 0));
                }
            }
            if let Some((ws, out, drained)) = self.streamed.as_mut() {
                *drained += ws.emit(&mut self.data, out, false, false) as u64;
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<u8>> {
        let Some((mut ws, mut out, drained)) = self.streamed.take() else {
            let content = self.data.len() - self.dictionary;
            let chosen = choose(
                self.level,
                content,
                self.dictionary,
                u32::MAX,
                self.table_log,
            )?;
            return Ok(compress_joined(&self.data, self.dictionary, chosen, None));
        };
        ws.emit(&mut self.data, &mut out, true, true);
        let size = u32::try_from(drained + (self.data.len() - self.dictionary) as u64)
            .map_err(|_| Error::InvalidParameter("a streamed frame holds less than 4 GiB"))?;
        out[6..10].copy_from_slice(&size.to_le_bytes());
        Ok(out)
    }
}

pub struct FlushingEncoder {
    stream: WindowStream,
    window_log: u32,
    data: Vec<u8>,
    started: bool,
}

impl FlushingEncoder {
    pub fn new(level: i32, window_log: u32) -> Result<Self> {
        let chosen = choose(level, 1 << 30, 0, window_log, TABLE_LOG_MAX)?;
        let window = 1usize << chosen.window_log;
        Ok(Self {
            stream: WindowStream::new(chosen, 0),
            window_log: chosen.window_log,
            data: Vec::with_capacity(window + BLOCK_SIZE_MAX),
            started: false,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
    }

    pub fn flush(&mut self, out: &mut Vec<u8>) {
        if !self.started {
            out.extend_from_slice(&ZSTD_MAGIC_NUMBER.to_le_bytes());
            out.push(0);
            out.push(((self.window_log - WINDOW_LOG_MIN) << 3) as u8);
            self.started = true;
        }
        self.stream.emit(&mut self.data, out, true, false);
    }
}

fn write_frame_header(out: &mut Vec<u8>, size: u64, window_log: u32, single_segment: bool) {
    out.extend_from_slice(&ZSTD_MAGIC_NUMBER.to_le_bytes());
    let code: u8 = if single_segment && size < 256 {
        0
    } else if (256..=256 + u64::from(u16::MAX)).contains(&size) {
        1
    } else if u32::try_from(size).is_ok() {
        2
    } else {
        3
    };
    out.push((code << 6) | (u8::from(single_segment) << 5));
    if !single_segment {
        out.push(((window_log - WINDOW_LOG_MIN) << 3) as u8);
    }
    match code {
        0 => out.push(size as u8),
        1 => out.extend_from_slice(&((size - 256) as u16).to_le_bytes()),
        2 => out.extend_from_slice(&(size as u32).to_le_bytes()),
        _ => out.extend_from_slice(&size.to_le_bytes()),
    }
}

#[inline]
fn is_rle(raw: &[u8]) -> bool {
    if raw.len() <= 1 || raw[0] != raw[1] {
        return false;
    }
    let first = raw[0];
    let splat = u64::from_ne_bytes([first; 8]);
    let (chunks, rem) = raw.as_chunks::<8>();
    chunks.iter().all(|c| u64::from_ne_bytes(*c) == splat) && rem.iter().all(|&b| b == first)
}

struct Encoder {
    matcher: Matcher,
    emitter: Emitter,
    sequences: SequenceCoder,
    huffman: Huffman,
}

impl Encoder {
    fn new(chosen: Parameters, distance_max: usize, block_max: usize, nonzero_base: bool) -> Self {
        Self {
            matcher: Matcher::new(
                chosen.strategy,
                chosen.hash_log,
                chosen.chain_log,
                chosen.match_min,
                distance_max,
                nonzero_base,
            ),
            emitter: Emitter::new(block_max),
            sequences: SequenceCoder::default(),
            huffman: Huffman::default(),
        }
    }

    fn block(&mut self, out: &mut Vec<u8>, data: &[u8], start: usize, end: usize, last: bool) {
        let raw = &data[start..end];
        if is_rle(raw) {
            out.extend_from_slice(&block_header(last, BlockType::Rle, raw.len()));
            out.push(raw[0]);
            return;
        }
        let repeats = self.emitter.repeats;
        self.emitter.literals.clear();
        self.emitter.sequences.clear();
        self.matcher.block(data, start, end, &mut self.emitter);
        let header_pos = out.len();
        let body_start = header_pos + BLOCK_HEADER_SIZE;
        out.resize(body_start, 0);
        literals::write(out, &self.emitter.literals, &mut self.huffman);
        self.sequences.write(out, &self.emitter.sequences);
        let compressed_len = out.len() - body_start;
        if compressed_len < raw.len() {
            out[header_pos..body_start].copy_from_slice(&block_header(
                last,
                BlockType::Compressed,
                compressed_len,
            ));
            self.sequences.commit();
            self.huffman.commit();
        } else {
            out.truncate(header_pos);
            out.extend_from_slice(&block_header(last, BlockType::Raw, raw.len()));
            out.extend_from_slice(raw);
            self.emitter.repeats = repeats;
        }
    }
}

fn block_header(last: bool, kind: BlockType, size: usize) -> [u8; BLOCK_HEADER_SIZE] {
    assert!(size <= BLOCK_SIZE_MAX);
    let kind = match kind {
        BlockType::Raw => 0,
        BlockType::Rle => 1,
        BlockType::Compressed => 2,
    };
    let bytes = (u32::from(last) | (kind << 1) | ((size as u32) << 3)).to_le_bytes();
    [bytes[0], bytes[1], bytes[2]]
}
