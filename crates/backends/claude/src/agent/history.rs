use super::clearing::{CLEARED, result_tokens, text_result_tokens};
use super::images::message_images;
use crate::durability::ColdBlock;
use crate::durability_rt::{EncodedPayload, Error as DurError};
use crate::sim::{Mutation, mutated};
use crate::{
    ClaudeError, ContentBlock, Encoded, ExternalChunk, Message, MessageDigests, MessageLayout,
    MessageView, OutputConfig, PlannedMessage, RawInput, Role, Splice, ToolResultContent,
    WireMessage, WireStamp,
};
use memchr::memmem::Finder;
use nanocode_sync::{SharedStr, SwapOption};
use nanocode_sys::TipVec;
use nanocode_zstd::{DecoderOptions, FrameHeader, StreamingDecoder};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::{Deref, DerefMut, Range};
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize};
use std::sync::{Arc, LazyLock, OnceLock, Weak};

pub(super) struct HistoryMessage(Arc<Entry>, usize);

impl Clone for HistoryMessage {
    #[inline]
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0), self.1)
    }

    #[inline]
    fn clone_from(&mut self, source: &Self) {
        if !Arc::ptr_eq(&self.0, &source.0) {
            self.0 = Arc::clone(&source.0);
        }
        self.1 = source.1;
    }
}

static HISTORY_LISTS: AtomicU64 = AtomicU64::new(0);

pub(super) fn fresh_list_id() -> u64 {
    HISTORY_LISTS.fetch_add(1, Relaxed)
}

pub(super) struct History {
    messages: Messages,
    stamp: WireStamp,
    mirrors: Option<(WireStamp, usize)>,
}

#[derive(Clone)]
enum Messages {
    Owned(Vec<HistoryMessage>),
    Shared(TipVec<HistoryMessage>),
}

impl Messages {
    fn as_mut_slice(&mut self) -> &mut [HistoryMessage] {
        match self {
            Self::Owned(m) => m,
            Self::Shared(m) => m.as_mut_slice(),
        }
    }

    fn tip(&mut self) -> &mut TipVec<HistoryMessage> {
        if let Self::Owned(m) = self {
            *self = Self::Shared(TipVec::from_vec(std::mem::take(m)));
        }
        let Self::Shared(m) = self else {
            unreachable!()
        };
        m
    }
}

impl History {
    pub(super) const fn wire_stamp(&self) -> WireStamp {
        self.stamp
    }

    pub(super) const fn mirrors(&self) -> Option<(WireStamp, usize)> {
        self.mirrors
    }

    pub(super) fn shares(&self, stamp: WireStamp, len: usize) -> Option<usize> {
        let shared = match self.mirrors {
            _ if stamp == self.stamp => len,
            Some((m, u)) if m == stamp || mutated(Mutation::HistoryMirrorShared) => u.min(len),
            _ => return None,
        };
        Some(shared.min(self.len()))
    }

    pub(super) fn set_stamp(&mut self, stamp: WireStamp) {
        self.stamp = stamp;
        self.mirrors = None;
    }

    pub(super) fn begin_edit_batch(&mut self) {
        self.stamp.prev_edits = self.stamp.edits;
        self.stamp.edit_floor = usize::MAX;
    }

    fn record_edit_at(&mut self, index: usize) {
        if self.stamp.edit_floor == usize::MAX {
            self.stamp.prev_edits = self.stamp.edits;
        }
        self.stamp.edit_floor = self.stamp.edit_floor.min(index);
        self.stamp.edits += 1;
        self.mirrors = None;
    }

    pub(super) fn refill(&mut self, source: &Self) {
        let stale = mutated(Mutation::HistoryMirrorStale);
        let mirrored = mutated(Mutation::HistoryMirrorShared);
        let shared = match (self.mirrors, source.mirrors) {
            (Some((s, u)), _) if s == source.stamp || stale => Some(u),
            (_, Some((s, u))) if s == self.stamp => Some(u),
            (Some((a, u)), Some((b, t))) if a == b || mirrored => Some(u.min(t)),
            _ => None,
        }
        .filter(|&u| u <= self.len() && u <= source.len());

        let same = shared.map(|u| {
            u + self[u..]
                .iter()
                .zip(&source[u..])
                .take_while(|(a, b)| a.same(b))
                .count()
        });
        if same.is_none_or(|n| n < self.len()) {
            self.stamp.edits += 1;
        }
        match (same, &source.messages) {
            (Some(n), _) if stale || mirrored || matches!(source.messages, Messages::Owned(_)) => {
                let tip = self.messages.tip();
                tip.truncate(n);
                for msg in &source[n..] {
                    tip.push_with(msg.clone(), HistoryMessage::same);
                }
            }
            (_, Messages::Shared(m)) => self.messages = Messages::Shared(m.clone()),
            (_, Messages::Owned(m)) => {
                self.messages = Messages::Shared(TipVec::from_vec(m.clone()))
            }
        }
        self.mirrors = Some((source.stamp, source.len()));
        assert_eq!(self.len(), source.len());
        assert_eq!(self.last().map(|l| l.1), source.last().map(|l| l.1));
    }

    pub(super) fn push(&mut self, message: HistoryMessage) {
        self.messages.tip().push_with(message, HistoryMessage::same);
    }

    pub(super) fn pop(&mut self) -> Option<HistoryMessage> {
        let popped = match &mut self.messages {
            Messages::Owned(m) => m.pop(),
            Messages::Shared(m) => m.pop(),
        };
        if popped.is_some() {
            self.stamp.edits += 1;
            let len = self.len();
            if let Some((_, upto)) = &mut self.mirrors {
                *upto = (*upto).min(len);
            }
        }
        popped
    }

    pub(super) fn into_vec(self) -> Vec<HistoryMessage> {
        match self.messages {
            Messages::Owned(m) => m,
            Messages::Shared(m) => m.into_vec(),
        }
    }

    pub(super) fn vec_mut(&mut self) -> &mut Vec<HistoryMessage> {
        self.stamp.edits += 1;
        self.mirrors = None;
        if let Messages::Shared(m) = &mut self.messages {
            self.messages = Messages::Owned(std::mem::take(m).into_vec());
        }
        let Messages::Owned(m) = &mut self.messages else {
            unreachable!()
        };
        m
    }

    pub(super) fn push_before_tail(&mut self, run: usize, message: HistoryMessage) {
        self.push(message);
        if run > 0 {
            let at = self.len() - 1 - run;
            self.messages.as_mut_slice()[at..].rotate_right(1);
            self.record_edit_at(at);
        }
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn replace_at(&mut self, index: usize, message: HistoryMessage) {
        self.messages.as_mut_slice()[index] = message;
        self.record_edit_at(index);
    }

    pub(super) fn edit_in_place_tracked<R>(
        &mut self,
        edit: impl FnOnce(&mut [HistoryMessage], &mut bool) -> (R, usize),
    ) -> R {
        let mut changed = false;
        let (result, floor) = edit(self.messages.as_mut_slice(), &mut changed);
        if changed {
            self.record_edit_at(floor);
        }
        result
    }
}

impl Default for History {
    fn default() -> Self {
        Self::from(Vec::new())
    }
}

impl From<Vec<HistoryMessage>> for History {
    fn from(mut messages: Vec<HistoryMessage>) -> Self {
        let len = messages.len();
        if messages.capacity() > len + (len >> 3) + 1024 {
            messages.shrink_to_fit();
        }
        Self {
            messages: Messages::Shared(TipVec::from_vec(messages)),
            stamp: WireStamp::new(fresh_list_id(), 0),
            mirrors: None,
        }
    }
}

impl From<&[HistoryMessage]> for History {
    fn from(messages: &[HistoryMessage]) -> Self {
        Self::from(messages.to_vec())
    }
}

impl Clone for History {
    fn clone(&self) -> Self {
        Self {
            messages: self.messages.clone(),
            stamp: WireStamp::new(fresh_list_id(), 0),
            mirrors: Some((self.stamp, self.len())),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.refill(source);
    }
}

impl Deref for History {
    type Target = [HistoryMessage];

    fn deref(&self) -> &[HistoryMessage] {
        match &self.messages {
            Messages::Owned(m) => m,
            Messages::Shared(m) => m.as_slice(),
        }
    }
}

impl DerefMut for History {
    fn deref_mut(&mut self) -> &mut [HistoryMessage] {
        self.stamp.edits += 1;
        self.mirrors = None;
        self.messages.as_mut_slice()
    }
}

impl Extend<HistoryMessage> for History {
    fn extend<I: IntoIterator<Item = HistoryMessage>>(&mut self, messages: I) {
        for message in messages {
            self.push(message);
        }
    }
}

impl IntoIterator for History {
    type Item = HistoryMessage;
    type IntoIter = std::vec::IntoIter<HistoryMessage>;

    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

impl FromIterator<HistoryMessage> for History {
    fn from_iter<I: IntoIterator<Item = HistoryMessage>>(messages: I) -> Self {
        Self::from(messages.into_iter().collect::<Vec<_>>())
    }
}

impl<'a> IntoIterator for &'a History {
    type Item = &'a HistoryMessage;
    type IntoIter = std::slice::Iter<'a, HistoryMessage>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl PartialEq for History {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Serialize for History {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (**self).serialize(s)
    }
}

impl<'de> Deserialize<'de> for History {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Vec::deserialize(d).map(Self::from)
    }
}

static WIRE_IDS: AtomicUsize = AtomicUsize::new(0);
static PAGINGS: AtomicU64 = AtomicU64::new(0);
const CLEARED_WIRE: usize = 1 << (usize::BITS - 1);

fn wire_id() -> usize {
    WIRE_IDS.fetch_add(1, Relaxed)
}

const SAME_WIRE_KNOWN: u32 = 1 << 0;
const SAME_WIRE: u32 = 1 << 1;
const COMPANIONS_KNOWN: u32 = 1 << 2;
const COMPANIONS: u32 = 1 << 3;
const STORED: u32 = 1 << 4;
const WIRE_CLEARED: u32 = 1 << 5;
const INDEXED_AT_RECORD: u32 = 1 << 6;
const HOLD_SETTLED: u32 = 1 << 7;
const LAYOUT_PLAIN: u32 = 1 << 8;
const TURN_START_KNOWN: u32 = 1 << 9;
const TURN_START: u32 = 1 << 10;
const COMPACTED_KNOWN: u32 = 1 << 11;
const COMPACTED: u32 = 1 << 12;
const OWNER_ENCODED: u32 = 1 << 13;
const ROLE_SHIFT: u32 = 14;
const ROLE_MASK: u32 = 3 << ROLE_SHIFT;
const IMG_MASK: u32 = 3 << 16;
const IMG_ZERO: u32 = 1 << 16;
const IMG_HOT: u32 = 2 << 16;
const RES_MASK: u32 = 3 << 18;
const RES_EMPTY: u32 = 1 << 18;
const RES_SINGLE: u32 = 2 << 18;
const RES_HOT: u32 = 3 << 18;
const SINGLE_BLOCK_SHIFT: u32 = 20;
const SINGLE_BLOCK_MASK: u32 = 0xfff << SINGLE_BLOCK_SHIFT;
const IMAGES_UNKNOWN: u32 = u32::MAX;

const fn encode_role(role: Role) -> u32 {
    match role {
        Role::User => 0,
        Role::Assistant => 1 << ROLE_SHIFT,
        Role::System => 2 << ROLE_SHIFT,
    }
}

enum Content {
    Wire(SharedStr),
    Zstd(Arc<[u8]>),
    Full(Box<(EncodedPayload, Option<Box<Stored>>)>),
    Paged(Box<(Arc<str>, EncodedPayload)>),
    Stored(Box<Stored>),
}

impl Content {
    fn json(&self) -> Option<&str> {
        match self {
            Self::Wire(s) => Some(s.as_str()),
            Self::Full(f) => f.0.json().ok(),
            Self::Paged(p) => p.1.json().ok(),
            Self::Zstd(_) | Self::Stored(_) => None,
        }
    }

    fn stored(&self) -> Option<&Stored> {
        match self {
            Self::Stored(s) => Some(s),
            _ => None,
        }
    }
}

fn decompress_wire(bytes: &[u8]) -> String {
    crate::sim::record_zstd_decompress();
    let size = match nanocode_zstd::parse_frame_header(bytes) {
        Ok(FrameHeader::Zstandard(h)) => h.content_size,
        _ => None,
    }
    .expect("compressed frame size");
    let mut dec = StreamingDecoder::new(DecoderOptions {
        max_output_size: Some(usize::try_from(size).expect("wire size")),
        single_frame: true,
        ..DecoderOptions::default()
    });
    dec.push(bytes).expect("decompress wire");
    dec.finish().expect("finish wire frame");
    String::from_utf8(dec.take_output()).expect("wire UTF-8")
}

const WORDS: [&str; 14] = [
    super::DEVELOPER_NOTICE_OPEN,
    "image",
    "document",
    "thinking",
    "compaction",
    "tool_",
    "tool_use",
    "server_tool_use",
    "tool_search_tool_result",
    "mcp_tool_",
    "_tool_result",
    "ToolSearch",
    "tool_reference",
    super::COMPACT_CONTINUED,
];

const NOTICE_AT: usize = 0;
const WORDS_KNOWN: u32 = 1 << 16;
const PAGED_MARK: u32 = 1 << 17;
const HAS_OUTPUT_MARK: u32 = 1 << 19;
const ALL_WORDS: u32 = (1 << WORDS.len()) - 1;
const RESIDENT_BITS: u32 =
    (1 << 0) | (1 << 4) | (1 << 7) | (1 << 9) | (1 << 10) | (1 << 11) | (1 << 12) | (1 << 13);

fn word_at(text: &str) -> Option<usize> {
    WORDS.iter().position(|&w| w == text)
}

const fn scan_hash2(a: u8, b: u8) -> usize {
    (((a as usize) << 6) ^ (b as usize)) & 2047
}

const SCAN_SHIFT: [u8; 2048] = {
    let pats: [&[u8; 5]; 8] = [
        b"<syst", b"image", b"docum", b"think", b"compa", b"tool_", b"ToolS", b"This ",
    ];
    let (mut table, mut p) = ([4_u8; 2048], 0);
    while p < 8 {
        let mut j = 0;
        while j < 4 {
            let h = scan_hash2(pats[p][j], pats[p][j + 1]);
            let s = (3 - j) as u8;
            if s < table[h] {
                table[h] = s;
            }
            j += 1;
        }
        p += 1;
    }
    table
};

#[derive(Clone, Copy)]
pub(crate) struct Scan {
    raw: u32,
    escaped: u32,
    resident: bool,
}

impl Scan {
    pub(crate) const fn json_words(self) -> u32 {
        self.escaped | WORDS_KNOWN
    }

    pub(crate) const fn resident(self) -> bool {
        self.resident
    }
}

#[inline(always)]
fn scan_check_at(b: &[u8], i: usize, raw: &mut u32, esc: &mut u32, doc: &mut bool) {
    let at = i - 4;
    let t = &b[at..];
    let mut f = 0_u32;
    match (b[i - 1], b[i]) {
        (b's', b't') if t.starts_with(b"<system-reminder>") => {
            if b.get(at + 17) == Some(&b'\n') {
                *raw |= 1;
            } else if b[at + 17..].starts_with(br"\n") {
                *esc |= 1;
            }
        }
        (b'g', b'e') if *raw & (1 << 1) == 0 && t.starts_with(b"image") => f = 1 << 1,
        (b'u', b'm') if t.starts_with(b"document") => {
            f = 1 << 2;
            if !*doc && at >= 1 && b[at - 1] == b'"' && b.get(at + 8) == Some(&b'"') {
                *doc = true;
            }
        }
        (b'n', b'k') if *raw & (1 << 3) == 0 && t.starts_with(b"thinking") => f = 1 << 3,
        (b'p', b'a') if *raw & (1 << 4) == 0 && t.starts_with(b"compaction") => f = 1 << 4,
        (b'l', b'_') if t.starts_with(b"tool_") => {
            let r = &t[5..];
            f = (1 << 5)
                | if at >= 4 && &b[at - 4..at] == b"mcp_" {
                    1 << 9
                } else {
                    0
                }
                | if r.starts_with(b"use") {
                    (1 << 6)
                        | if at >= 7 && &b[at - 7..at] == b"server_" {
                            1 << 7
                        } else {
                            0
                        }
                } else if r.starts_with(b"search_tool_result") {
                    1 << 8
                } else if r.starts_with(b"reference") {
                    1 << 12
                } else if r.starts_with(b"result") && at >= 1 && b[at - 1] == b'_' {
                    1 << 10
                } else {
                    0
                };
        }
        (b'l', b'S') if *raw & (1 << 11) == 0 && t.starts_with(b"ToolSearch") => f = 1 << 11,
        (b's', b' ')
            if *raw & (1 << 13) == 0 && t.starts_with(super::COMPACT_CONTINUED.as_bytes()) =>
        {
            f = 1 << 13;
        }
        _ => {}
    }
    *raw |= f;
    *esc |= f;
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
const TEDDY_LUTS: ([[u8; 16]; 3], [[u8; 16]; 3]) = {
    let suf: [&[u8; 3]; 8] = [
        b"yst", b"age", b"cum", b"ink", b"mpa", b"ol_", b"olS", b"is ",
    ];
    let (mut lo, mut hi, mut p) = ([[0_u8; 16]; 3], [[0_u8; 16]; 3], 0);
    while p < 8 {
        let mut k = 0;
        while k < 3 {
            let c = suf[p][k];
            lo[k][(c & 0x0f) as usize] |= 1 << p;
            hi[k][(c >> 4) as usize] |= 1 << p;
            k += 1;
        }
        p += 1;
    }
    (lo, hi)
};

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn load_v128(c: &[u8; 16]) -> core::arch::wasm32::v128 {
    core::arch::wasm32::u64x2(
        u64::from_le_bytes(c[..8].try_into().unwrap()),
        u64::from_le_bytes(c[8..].try_into().unwrap()),
    )
}

pub(crate) fn scan(json: &str) -> Scan {
    let bytes = json.as_bytes();
    let (mut raw, mut escaped, mut doc, mut i) = (0_u32, 0_u32, false, 4_usize);

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    if bytes.len() >= 20 {
        use core::arch::wasm32::*;
        let (lo, hi) = (
            TEDDY_LUTS.0.map(|c| load_v128(&c)),
            TEDDY_LUTS.1.map(|c| load_v128(&c)),
        );
        let (m0f, zero) = (u8x16_splat(0x0f), u8x16_splat(0));
        let nib = |v, k| {
            v128_and(
                i8x16_swizzle(lo[k], v128_and(v, m0f)),
                i8x16_swizzle(hi[k], u8x16_shr(v, 4)),
            )
        };
        let mut pb = [0_u8; 16];
        (pb[14], pb[15]) = (bytes[2], bytes[3]);
        let mut prev = load_v128(&pb);
        let (chunks, _) = bytes[4..].as_chunks::<16>();
        for (idx, chunk) in chunks.iter().enumerate() {
            let v2 = load_v128(chunk);
            let v1 = i8x16_shuffle::<15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30>(
                prev, v2,
            );
            let v0 = i8x16_shuffle::<14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29>(
                prev, v2,
            );
            prev = v2;
            let hit12 = v128_and(nib(v1, 1), nib(v2, 2));
            if v128_any_true(hit12) {
                let hit = v128_and(hit12, nib(v0, 0));
                if v128_any_true(hit) {
                    let mut mask = u8x16_bitmask(u8x16_ne(hit, zero));
                    while mask != 0 {
                        let lane = mask.trailing_zeros() as usize;
                        mask &= mask - 1;
                        scan_check_at(bytes, 4 + idx * 16 + lane, &mut raw, &mut escaped, &mut doc);
                    }
                }
            }
        }
        i = 4 + chunks.len() * 16;
    }

    while i < bytes.len() {
        let shift = SCAN_SHIFT[scan_hash2(bytes[i - 1], bytes[i])];
        if shift != 0 {
            i += usize::from(shift);
            continue;
        }
        scan_check_at(bytes, i, &mut raw, &mut escaped, &mut doc);
        i += 1;
    }
    Scan {
        raw,
        escaped,
        resident: (raw & RESIDENT_BITS) != 0 || doc,
    }
}

pub(crate) fn json_words(json: &str) -> u32 {
    scan(json).json_words()
}

pub(super) fn word_bits(words: &[&str]) -> u32 {
    let bits = words
        .iter()
        .fold(0, |b, w| b | (1 << word_at(w).expect("indexed word")));
    assert_ne!(bits, 0);
    bits
}

#[derive(Default)]
pub(super) struct Words {
    ids: Vec<usize>,
    len: usize,
    seen_runs: Vec<(usize, u32)>,
    configured_runs: Vec<usize>,
    stamp: Option<WireStamp>,
}

impl Words {
    pub(super) fn mentioned_history(&mut self, messages: &History) -> u32 {
        let shared = self.stamp.and_then(|s| messages.shares(s, self.len));
        self.mentioned_shared(messages, Some(messages.wire_stamp()), shared)
    }

    pub(super) fn mentioned(&mut self, messages: &[HistoryMessage]) -> u32 {
        self.mentioned_shared(messages, None, None)
    }

    pub(super) fn configured(&mut self, messages: &[HistoryMessage]) -> Option<usize> {
        self.mentioned(messages);
        self.configured_runs.last().copied()
    }

    pub(super) fn configured_history(&mut self, messages: &History) -> Option<usize> {
        self.mentioned_history(messages);
        self.configured_runs.last().copied()
    }

    fn mentioned_shared(
        &mut self,
        messages: &[HistoryMessage],
        stamp: Option<WireStamp>,
        shared: Option<usize>,
    ) -> u32 {
        let known = match shared {
            Some(s) => {
                assert!(s <= self.len && s <= messages.len());
                s
            }
            None => self
                .ids
                .iter()
                .zip(messages)
                .take_while(|(id, m)| **id == m.1)
                .count(),
        };
        self.ids.truncate(known);
        self.seen_runs
            .truncate(self.seen_runs.partition_point(|&(at, _)| at < known));
        self.configured_runs
            .truncate(self.configured_runs.partition_point(|&at| at < known));
        let mut seen = self.seen_runs.last().map_or(0, |&(_, bits)| bits);
        let unread = known > 0 && mutated(Mutation::WordSummaryTailUnread);
        for (at, msg) in messages.iter().enumerate().skip(known) {
            if !unread {
                let next = seen | msg.word_mask();
                if next != seen {
                    seen = next;
                    self.seen_runs.push((at, seen));
                }
            }
            if msg.output_config().is_some() {
                self.configured_runs.push(at);
            }
            if stamp.is_none() {
                self.ids.push(msg.1);
            }
        }
        if stamp.is_some() && !self.ids.is_empty() {
            self.ids = Vec::new();
        }
        (self.len, self.stamp) = (messages.len(), stamp);
        seen
    }
}

#[derive(Default)]
pub(super) struct WireChecks {
    stamp: Option<WireStamp>,
    len: usize,
    pagings: u64,
}

impl WireChecks {
    pub(super) fn known_stamped(&mut self, sent: &History) -> usize {
        let pagings = PAGINGS.load(Acquire);
        if pagings != self.pagings {
            (self.stamp, self.len, self.pagings) = (None, 0, pagings);
        }
        let stamp = sent.wire_stamp();
        self.len = self
            .stamp
            .and_then(|mine| stamp.shares(mine))
            .map_or(0, |upto| self.len.min(upto).min(sent.len()));
        self.len
    }

    pub(super) fn checked_stamped(&mut self, sent: &History, clean: usize) {
        assert!(self.len <= clean);
        self.stamp = Some(sent.wire_stamp());
        self.len = clean;
    }
}

#[derive(Clone)]
pub(crate) struct ColdSlot {
    block: Arc<ColdBlock>,
    slot: u16,
}

impl ColdSlot {
    pub(crate) const fn new(block: Arc<ColdBlock>, slot: u16) -> Self {
        Self { block, slot }
    }
}

#[derive(Clone)]
struct Stored {
    key: OnceLock<Arc<str>>,
    length: OnceLock<u32>,
    digests: OnceLock<Box<MessageDigests>>,
    layout: MessageLayout,
    words: u16,
    turn_start: bool,
    compacted: bool,
    is_paged: bool,
    splices: Arc<[Splice]>,
    cleared: OnceLock<Option<Box<MessageDigests>>>,
    paged: OnceLock<Arc<str>>,
    tool_uses: Arc<[String]>,
    loaded: Option<Arc<str>>,
    cold: Option<ColdSlot>,
}

static UNLOADED: LazyLock<Weak<str>> = LazyLock::new(|| Arc::downgrade(&Arc::from("")));

fn lock_from<T>(value: Option<T>) -> OnceLock<T> {
    value.map_or_else(OnceLock::new, OnceLock::from)
}

fn json_mentions(json: &str, text: &str) -> bool {
    serde_json::to_string(text).map_or(true, |escaped| {
        memchr::memmem::find(json.as_bytes(), &escaped.as_bytes()[1..escaped.len() - 1]).is_some()
    })
}

fn no_companions_json(json: &str) -> bool {
    !json.contains("\"tool_result\"")
        || (!json.contains("\"tool_reference\"")
            && !json.contains("\"is_error\":true")
            && !json.contains("\"is_error\": true"))
}

impl Stored {
    fn length(&self) -> u32 {
        *self.length.get_or_init(|| {
            if let Some(loaded) = &self.loaded {
                u32::try_from(loaded.len()).expect("record fits u32")
            } else if let Some(cold) = &self.cold {
                u32::try_from(cold.block.len_at(cold.slot)).expect("cold record fits u32")
            } else {
                0
            }
        })
    }

    fn digests(&self) -> MessageDigests {
        **self
            .digests
            .get_or_init(|| Box::new(self.with_owner(MessageDigests::of)))
    }

    fn cleared(&self) -> Option<MessageDigests> {
        self.cleared
            .get_or_init(|| {
                (!self.splices.is_empty()).then(|| {
                    Box::new(
                        self.with_owner(|o| MessageDigests::of(&crate::spliced(o, &self.splices))),
                    )
                })
            })
            .as_deref()
            .copied()
    }

    fn key(&self) -> Arc<str> {
        Arc::clone(
            self.key
                .get_or_init(|| Arc::from(format!("b3:{}", self.digests().sent().to_hex()))),
        )
    }

    fn paged_str(&self) -> Option<Arc<str>> {
        self.is_paged.then(|| {
            Arc::clone(self.paged.get_or_init(|| {
                self.with_owner(|o| Arc::<str>::from(crate::spliced(o, &self.splices)))
            }))
        })
    }

    fn resident(&self) -> Option<Arc<str>> {
        self.loaded
            .as_ref()
            .map(Arc::clone)
            .or_else(|| self.cold.as_ref().map(|c| c.block.json_at(c.slot)))
    }

    const fn is_resident(&self) -> bool {
        self.loaded.is_some() || self.cold.is_some()
    }

    fn with_owner<R>(&self, read: impl FnOnce(&str) -> R) -> R {
        match (&self.loaded, &self.cold) {
            (Some(loaded), _) => read(loaded),
            (None, Some(cold)) => cold.block.with_json_at(cold.slot, read),
            (None, None) => read(&self.owner()),
        }
    }

    fn owner(&self) -> Arc<str> {
        let owner = self.resident().expect("stored record loaded");
        assert_eq!(owner.len(), self.length() as usize);
        owner
    }
}

struct ClearedForm {
    written: Arc<str>,
    digests: MessageDigests,
    planned: Option<Box<(EncodedPayload, SharedStr, Arc<[Splice]>)>>,
}

const CLEARED_JSON: &str = "\"[Old tool result content cleared]\"";
const ESCAPED_CHAR_MAX: usize = r"\u0000".len();

#[derive(Deserialize)]
struct RawMsg<'a> {
    #[serde(borrow)]
    content: Vec<RawBlock<'a>>,
}

#[derive(Deserialize)]
struct RawBlock<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(default, borrow)]
    content: Option<&'a RawValue>,
    #[serde(default, borrow)]
    is_error: Option<&'a RawValue>,
    #[serde(default, borrow)]
    tool_use_id: Option<&'a RawValue>,
    #[serde(default, borrow)]
    id: Option<&'a RawValue>,
    #[serde(default, borrow)]
    input: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct TextOnly<'a> {
    #[serde(borrow)]
    text: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct PayloadMeta<'a> {
    role: Role,
    #[serde(borrow)]
    content: &'a RawValue,
    #[serde(default)]
    output_config: Option<OutputConfig>,
}

fn fast_result_tokens(json: &str) -> Option<Box<[(usize, u64)]>> {
    let parsed: RawMsg<'_> = serde_json::from_str(json).ok()?;
    let mut results = Vec::new();
    for (block, item) in parsed.content.into_iter().enumerate() {
        if item.kind != "tool_result" {
            continue;
        }
        let raw = item.content?.get();
        if !raw.starts_with('"') {
            return None;
        }
        let text: Cow<'_, str> = serde_json::from_str(raw).ok()?;
        if let Some(tokens) = text_result_tokens(&text) {
            results.push((block, tokens));
        }
    }
    Some(results.into_boxed_slice())
}

fn result_splices(json: &str, blocks_list: &[usize]) -> Option<Arc<[Splice]>> {
    assert_eq!(
        serde_json::to_string(CLEARED).ok().as_deref(),
        Some(CLEARED_JSON)
    );
    let blocks: RawMsg<'_> = serde_json::from_str(json).ok()?;
    let origin = json.as_ptr().addr();
    let mut splices = Vec::with_capacity(blocks_list.len());
    for &block in blocks_list {
        let content = blocks.content.get(block)?.content?.get();
        let start = content.as_ptr().addr().checked_sub(origin)?;
        let end = start + content.len();
        assert!(end <= json.len());
        splices.push(Splice {
            start: u32::try_from(start).ok()?,
            end: u32::try_from(end).ok()?,
            with: CLEARED_JSON,
        });
    }
    nanocode_sync::sort::insertion_by(&mut splices, |a, b| a.start.cmp(&b.start));
    Some(splices.into())
}

fn intact_results(json: &str) -> Option<Vec<String>> {
    let message: RawMsg<'_> = serde_json::from_str(json).ok()?;
    let mut ids = Vec::new();
    for block in message.content {
        if block.kind != "tool_result" {
            continue;
        }
        let id: String = serde_json::from_str(block.tool_use_id?.get()).ok()?;
        let failed = match block.is_error {
            Some(raw) => serde_json::from_str::<Option<bool>>(raw.get()).ok()? == Some(true),
            None => false,
        };
        if !failed && !cleared_result(block.content?)? {
            ids.push(id);
        }
    }
    Some(ids)
}

fn cleared_result(content: &RawValue) -> Option<bool> {
    let json = content.get();
    if json.starts_with('"') {
        return Some(cleared_text(json));
    }
    if !json.starts_with('[') {
        return None;
    }
    let blocks: Vec<&RawValue> = serde_json::from_str(json).ok()?;
    match blocks.as_slice() {
        [block] if block.get().starts_with('{') => {
            let block: TextOnly<'_> = serde_json::from_str(block.get()).ok()?;
            Some(block.text.is_some_and(|t| cleared_text(t.get())))
        }
        _ => Some(false),
    }
}

fn cleared_text(json: &str) -> bool {
    json.starts_with('"')
        && json.len() <= CLEARED.len() * ESCAPED_CHAR_MAX + 2
        && serde_json::from_str::<Cow<'_, str>>(json).is_ok_and(|text| text == CLEARED)
}

fn collect_results(typed: &Message) -> Box<[(usize, u64)]> {
    typed
        .content
        .iter()
        .enumerate()
        .filter_map(|(block, c)| result_tokens(c).map(|tokens| (block, tokens)))
        .collect()
}

fn ser_raw<S: Serializer>(json: &str, s: S) -> Result<S::Ok, S::Error> {
    serde_json::from_str::<&RawValue>(json)
        .map_err(serde::ser::Error::custom)?
        .serialize(s)
}

struct HotEntry {
    typed: SwapOption<Message>,
    content: SwapOption<Content>,
    cleared: SwapOption<ClearedForm>,
    results: OnceLock<Box<[(usize, u64)]>>,
    images: AtomicU32,
    output: Option<Box<OutputConfig>>,
}

impl HotEntry {
    fn empty() -> Self {
        Self {
            typed: SwapOption::empty(),
            content: SwapOption::empty(),
            cleared: SwapOption::empty(),
            results: OnceLock::new(),
            images: AtomicU32::new(IMAGES_UNKNOWN),
            output: None,
        }
    }
}

struct Entry {
    hot: SwapOption<HotEntry>,
    external_chunk: SwapOption<ExternalChunk>,
    external_start: AtomicU32,
    external_end: AtomicU32,
    flags: AtomicU32,
    marks: AtomicU32,
}

impl Entry {
    fn from_hot(hot: Arc<HotEntry>, flags: u32, marks: u32) -> Self {
        Self {
            hot: SwapOption::new(Some(hot)),
            external_chunk: SwapOption::empty(),
            external_start: AtomicU32::new(0),
            external_end: AtomicU32::new(0),
            flags: AtomicU32::new(flags),
            marks: AtomicU32::new(marks),
        }
    }

    fn from_parts(
        role: Role,
        output: Option<OutputConfig>,
        typed: Option<Arc<Message>>,
        record: Option<EncodedPayload>,
    ) -> Self {
        let output = output.map(Box::new);
        let marks = if output.is_some() { HAS_OUTPUT_MARK } else { 0 };
        let hot = Arc::new(HotEntry {
            typed: SwapOption::new(typed),
            content: SwapOption::new(record.map(|r| Arc::new(Content::Full(Box::new((r, None)))))),
            output,
            ..HotEntry::empty()
        });
        Self::from_hot(hot, encode_role(role), marks)
    }

    fn new(msg: &Message, typed: Option<Arc<Message>>, record: Option<EncodedPayload>) -> Self {
        Self::from_parts(msg.role, msg.output_config.clone(), typed, record)
    }

    fn role(&self) -> Role {
        match (self.flags.load(Relaxed) & ROLE_MASK) >> ROLE_SHIFT {
            0 => Role::User,
            1 => Role::Assistant,
            _ => Role::System,
        }
    }

    fn set_flags_once(&self, mask: u32, bits: u32) {
        let _ = self
            .flags
            .try_update(AcqRel, Acquire, |f| (f & mask == 0).then_some(f | bits));
    }

    fn ensure_hot(&self) -> Arc<HotEntry> {
        if let Some(hot) = self.hot.load_full() {
            return hot;
        }
        let fresh = Arc::new(HotEntry::empty());
        let prev = self.hot.compare_and_swap(&None, Some(Arc::clone(&fresh)));
        prev.as_ref().map(Arc::clone).unwrap_or(fresh)
    }

    fn content(&self) -> Option<Arc<Content>> {
        self.hot.load_full()?.content.load_full()
    }

    fn has_typed(&self) -> bool {
        self.hot
            .load_full()
            .is_some_and(|h| h.typed.load().is_some())
    }

    fn cas_content(&self, current: &Option<Arc<Content>>, next: Option<Arc<Content>>) -> bool {
        let prev = self.ensure_hot().content.compare_and_swap(current, next);
        match (prev.as_ref(), current.as_ref()) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    fn record_results_meta(&self, results: &[(usize, u64)]) {
        let bits = match results {
            [] => RES_EMPTY,
            [(block, _)] if *block < 4096 => RES_SINGLE | ((*block as u32) << SINGLE_BLOCK_SHIFT),
            _ => RES_HOT,
        };
        self.set_flags_once(RES_MASK, bits);
    }

    fn record_images_meta(&self, count: u32) {
        if count == 0 {
            self.set_flags_once(IMG_MASK, IMG_ZERO);
        } else {
            self.ensure_hot().images.store(count, Release);
            self.set_flags_once(IMG_MASK, IMG_HOT);
        }
    }

    fn result_blocks(&self) -> Option<Vec<usize>> {
        let f = self.flags.load(Acquire);
        match f & RES_MASK {
            RES_EMPTY => Some(Vec::new()),
            RES_SINGLE => Some(vec![
                ((f & SINGLE_BLOCK_MASK) >> SINGLE_BLOCK_SHIFT) as usize,
            ]),
            _ => self
                .hot
                .load_full()?
                .results
                .get()
                .map(|r| r.iter().map(|&(b, _)| b).collect()),
        }
    }

    fn try_drop_hot(&self) {
        let f = self.flags.load(Acquire);
        if self.marks.load(Acquire) & HAS_OUTPUT_MARK != 0
            || (f & IMG_MASK) == IMG_HOT
            || (f & RES_MASK) == RES_HOT
        {
            return;
        }
        if let Some(hot) = self.hot.load_full()
            && hot.output.is_none()
            && hot.typed.load().is_none()
            && hot.content.load().is_none()
            && hot.cleared.load().is_none()
        {
            let _ = self.hot.compare_and_swap(&hot, None);
        }
    }

    fn external_json(&self) -> Option<String> {
        let chunk = self.external_chunk.load_full()?;
        let (s, e) = (
            self.external_start.load(Acquire) as usize,
            self.external_end.load(Acquire) as usize,
        );
        Some(chunk.read_range(s..e).expect("external wire chunk"))
    }

    fn with_raw_json<R>(&self, read: impl FnOnce(&str) -> R) -> Option<R> {
        match self.content().as_deref() {
            Some(Content::Stored(s)) => Some(s.with_owner(read)),
            Some(Content::Zstd(b)) => Some(read(&decompress_wire(b))),
            Some(c) => c.json().map(read),
            None => self.external_json().map(|j| read(&j)),
        }
    }

    fn capture_meta(&self, json: &str, typed: Option<&Message>, scan_words: bool) {
        let f = self.flags.load(Acquire);
        let role = self.role();
        let mut add = 0_u32;
        if f & LAYOUT_PLAIN == 0 && MessageLayout::from_json(role, json).is_some() {
            add |= LAYOUT_PLAIN;
        }
        let has_tr = typed.is_none() && json.contains("\"tool_result\"");
        if let Some(t) = typed {
            self.flag(COMPANIONS_KNOWN, COMPANIONS, || {
                super::has_result_companions(t)
            });
            self.flag(TURN_START_KNOWN, TURN_START, || {
                crate::is_user_turn_start(t)
            });
            self.flag(COMPACTED_KNOWN, COMPACTED, || {
                <Message as WireMessage>::compacted(t)
            });
        } else {
            if f & TURN_START_KNOWN == 0 && role == Role::User && !has_tr {
                add |= TURN_START_KNOWN | TURN_START;
            }
            if f & COMPANIONS_KNOWN == 0 && no_companions_json(json) {
                add |= COMPANIONS_KNOWN;
            }
        }
        let computed = if let Some(t) = typed {
            Some(collect_results(t))
        } else if f & RES_MASK != 0 {
            None
        } else if !has_tr {
            Some(Box::default())
        } else {
            fast_result_tokens(json)
        };
        if let Some(res) = computed {
            self.record_results_meta(&res);
            if (self.flags.load(Acquire) & RES_MASK) == RES_HOT {
                let _ = self.ensure_hot().results.set(res);
            }
        }
        if f & IMG_MASK == 0 {
            let imgs = match typed {
                Some(t) => u32::try_from(message_images(t))
                    .ok()
                    .filter(|&n| n != IMAGES_UNKNOWN),
                None => (!json.contains("\"image\"")).then_some(0),
            };
            if let Some(n) = imgs {
                self.record_images_meta(n);
            }
        }
        if scan_words && self.marks.load(Acquire) & WORDS_KNOWN == 0 {
            let words = scan(json).escaped;
            self.marks.fetch_or(words | WORDS_KNOWN, AcqRel);
            if words & (1 << 4) == 0 && f & COMPACTED_KNOWN == 0 {
                add |= COMPACTED_KNOWN;
            }
        }
        if add != 0 {
            self.flags.fetch_or(add, AcqRel);
        }
    }

    fn content_matches(&self, content: &Content, json: &str) -> bool {
        match content {
            Content::Wire(s) => s.as_str() == json,
            Content::Full(f) if f.1.is_none() => f.0.json().ok() == Some(json),
            Content::Stored(s) if s.is_resident() => {
                let same = match &s.loaded {
                    Some(l) => **l == *json,
                    None => self.flags.load(Acquire) & OWNER_ENCODED != 0,
                };
                s.length() as usize == json.len() && same
            }
            _ => false,
        }
    }

    fn install_external(
        &self,
        chunk: Arc<ExternalChunk>,
        start: u32,
        end: u32,
        current: &Option<Arc<Content>>,
    ) {
        self.external_start.store(start, Release);
        self.external_end.store(end, Release);
        self.external_chunk.store(Some(chunk));
        if let Some(hot) = self.hot.load_full() {
            let prev = hot.content.compare_and_swap(current, None);
            let matched = match (prev.as_ref(), current.as_ref()) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            if matched && !mutated(Mutation::WireTypedKept) {
                hot.typed.store(None);
                self.try_drop_hot();
            }
        }
    }

    fn indexed_for(
        &self,
        record: &EncodedPayload,
        typed: &Message,
        require_bulk: bool,
        scanned: impl FnOnce(&str) -> Scan,
        digest: impl Fn(&str) -> Option<MessageDigests>,
    ) -> Option<Stored> {
        let owner = record.shared_json().ok()?;
        let length = u32::try_from(owner.len()).ok()?;
        let bulk = !require_bulk
            || typed.role == Role::Assistant
            || typed
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        if !bulk || message_images(typed) > 0 {
            return None;
        }
        self.flag(COMPANIONS_KNOWN, COMPANIONS, || {
            super::has_result_companions(typed)
        });
        let hot = self.ensure_hot();
        let results = hot.results.get_or_init(|| collect_results(typed));
        self.record_results_meta(results);
        let blocks: Vec<_> = results.iter().map(|&(b, _)| b).collect();
        let splices = result_splices(&owner, &blocks)?;
        assert_eq!(splices.len(), results.len());
        self.record_images_meta(0);
        let (cleared, paged) = if results.is_empty() {
            (None, None)
        } else {
            let written = crate::spliced(&owner, &splices);
            let pages = typed.role == Role::User
                && results.len() == typed.content.len()
                && typed
                    .content
                    .iter()
                    .all(|b| matches!(b, ContentBlock::ToolResult { .. }));
            (Some(digest(&written)), pages.then(|| Arc::from(written)))
        };
        let digests = digest(&owner);
        let key = match &digests {
            None if record.keyed_by_whole_hash() => OnceLock::new(),
            _ => OnceLock::from(Arc::from(record.key())),
        };
        let cleared = lock_from(
            digests
                .as_ref()
                .map(|_| cleared.map(|c| Box::new(c.expect("cleared digests")))),
        );
        Some(Stored {
            key,
            length: OnceLock::from(length),
            digests: lock_from(digests.map(Box::new)),
            layout: <Message as WireMessage>::layout(typed),
            words: u16::try_from(scanned(&owner).raw).expect("words fit u16"),
            turn_start: crate::is_user_turn_start(typed),
            compacted: <Message as WireMessage>::compacted(typed),
            is_paged: paged.is_some(),
            splices,
            cleared,
            paged: lock_from(paged),
            tool_uses: typed
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect(),
            loaded: None,
            cold: None,
        })
    }

    fn words(&self) -> Option<u32> {
        let known = self.marks.load(Acquire);
        if known & WORDS_KNOWN != 0 {
            return Some(known);
        }
        let words = match self.content().as_deref() {
            Some(Content::Stored(s)) => u32::from(s.words),
            Some(Content::Zstd(b)) => scan(&decompress_wire(b)).escaped,
            Some(c) => scan(c.json()?).escaped,
            None => match self.external_json() {
                Some(j) => scan(&j).escaped,
                None => {
                    let typed = self.hot.load_full()?.typed.load_full()?;
                    scan(&serde_json::to_string(&*typed).ok()?).escaped
                }
            },
        };
        self.marks.fetch_or(words | WORDS_KNOWN, AcqRel);
        Some(words)
    }

    fn typed(&self) -> Arc<Message> {
        if let Some(m) = self.hot.load_full().and_then(|h| h.typed.load_full()) {
            return m;
        }
        Arc::new(
            self.with_raw_json(|j| serde_json::from_str(j).expect("message parses"))
                .expect("message holds typed or json"),
        )
    }

    fn stored<R>(&self, read: impl FnOnce(&Stored) -> R) -> Option<R> {
        self.content()?.stored().map(read)
    }

    fn flag(&self, known: u32, set: u32, check: impl FnOnce() -> bool) -> bool {
        let flags = self.flags.load(Acquire);
        if flags & known != 0 {
            return flags & set != 0;
        }
        let value = check();
        self.flags
            .fetch_or(known | if value { set } else { 0 }, AcqRel);
        value
    }

    fn page(&self) {
        let Some(content) = self.content() else {
            return;
        };
        let swap = |paged: Content| {
            if self.cas_content(&Some(Arc::clone(&content)), Some(Arc::new(paged))) {
                self.marks.fetch_or(PAGED_MARK, AcqRel);
                PAGINGS.fetch_add(1, AcqRel);
            }
        };
        if let Some(stored) = content.stored() {
            if let Some(cleared) = stored.paged_str() {
                swap(Content::Paged(Box::new((
                    stored.key(),
                    EncodedPayload::from_json(cleared),
                ))));
            }
            return;
        }
        let key: Arc<str> = match &*content {
            Content::Full(f) => Arc::from(f.0.key()),
            Content::Wire(s) => Arc::from(EncodedPayload::from_slice(s.clone()).key()),
            Content::Zstd(b) => {
                Arc::from(EncodedPayload::from_json(Arc::from(decompress_wire(b))).key())
            }
            Content::Paged(_) | Content::Stored(_) => return,
        };
        if let Some(hot) = self.hot.load_full()
            && let Some(results) = hot.results.get().filter(|r| !r.is_empty())
            && self.role() == Role::User
        {
            let mut cleared = Message::clone(&self.typed());
            if results.len() != cleared.content.len() {
                return;
            }
            for block in &mut cleared.content {
                let ContentBlock::ToolResult { content, .. } = block else {
                    return;
                };
                *content = ToolResultContent::Text(CLEARED.to_owned());
            }
            let json = serde_json::to_string(&cleared).expect("cleared message serializes");
            swap(Content::Paged(Box::new((
                key,
                EncodedPayload::from_json(json.into()),
            ))));
            hot.typed.store(None);
            hot.cleared.store(None);
        }
    }
}

impl Clone for Entry {
    fn clone(&self) -> Self {
        let typed = self.typed();
        Self::new(&typed, Some(Arc::clone(&typed)), None)
    }
}

pub(super) struct MessageMut<'a> {
    entry: &'a mut Entry,
    message: Option<Message>,
}

impl Deref for MessageMut<'_> {
    type Target = Message;

    fn deref(&self) -> &Message {
        self.message.as_ref().expect("message mut")
    }
}

impl DerefMut for MessageMut<'_> {
    fn deref_mut(&mut self) -> &mut Message {
        self.message.as_mut().expect("message mut")
    }
}

impl Drop for MessageMut<'_> {
    fn drop(&mut self) {
        if let Some(message) = self.message.take() {
            *self.entry = Entry::new(&message, None, None);
            self.entry.ensure_hot().typed.store(Some(Arc::new(message)));
        }
    }
}

#[derive(Serialize)]
struct PagedOut<'a> {
    role: Role,
    content: &'a [ContentBlock],
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<&'a OutputConfig>,
    paged: &'a str,
    results: &'a [(usize, u64)],
}

#[derive(Deserialize)]
struct StoredMessage {
    role: Role,
    content: Vec<ContentBlock>,
    #[serde(default)]
    output_config: Option<OutputConfig>,
    #[serde(default)]
    paged: Option<Arc<str>>,
    #[serde(default)]
    results: Option<Box<[(usize, u64)]>>,
}

impl HistoryMessage {
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) && self.1 == other.1
    }

    pub(super) const fn wire(&self) -> u64 {
        self.1 as u64
    }

    pub(super) fn make_mut(&mut self) -> MessageMut<'_> {
        let message = Arc::unwrap_or_clone(self.typed());
        self.1 = wire_id();
        let entry = Arc::make_mut(&mut self.0);
        *entry = Entry::new(&message, None, None);
        MessageMut {
            entry,
            message: Some(message),
        }
    }

    pub(super) fn role(&self) -> Role {
        self.0.role()
    }

    pub(super) const fn has_cleared_bit(&self) -> bool {
        self.1 & CLEARED_WIRE != 0
    }

    pub(super) fn is_cleared(&self) -> bool {
        self.has_cleared_bit() && self.0.marks.load(Acquire) & PAGED_MARK == 0
    }

    pub(super) fn paged_original(&self) -> Option<Arc<str>> {
        if self.0.marks.load(Acquire) & PAGED_MARK == 0 {
            return None;
        }
        match self.0.content().as_deref() {
            Some(Content::Paged(p)) => Some(Arc::clone(&p.0)),
            _ => None,
        }
    }

    pub(super) fn paged_parts(&self) -> Option<(Box<[(usize, u64)]>, Arc<str>)> {
        let Content::Paged(paged) = &*self.0.content()? else {
            return None;
        };
        let results = self.0.hot.load_full()?.results.get()?.clone();
        Some((results, paged.1.shared_json().ok()?))
    }

    pub(super) fn reaches_wire_uncleared(&self) -> bool {
        !self.has_cleared_bit() && self.0.marks.load(Acquire) & PAGED_MARK != 0
    }

    fn typed(&self) -> Arc<Message> {
        let typed = self.0.typed();
        if !self.is_cleared() {
            return typed;
        }
        let mut msg = Message::clone(&typed);
        for block in self.0.result_blocks().unwrap_or_default() {
            if let Some(ContentBlock::ToolResult { content, .. }) = msg.content.get_mut(block) {
                *content = ToolResultContent::Text(CLEARED.to_owned());
            }
        }
        Arc::new(msg)
    }

    pub(super) fn view(&self) -> MessageView<'static> {
        MessageView::Shared(self.typed())
    }

    pub(super) fn intact_results(&self) -> Option<Vec<String>> {
        if self.is_cleared() || self.0.has_typed() {
            return None;
        }
        self.with_json(intact_results).ok().flatten()
    }

    pub(super) fn any_block(&self, check: impl FnMut(&ContentBlock) -> bool) -> bool {
        self.typed().content.iter().any(check)
    }

    pub(super) fn is_effort_update(&self) -> bool {
        self.0.role() == Role::System && self.0.marks.load(Acquire) & HAS_OUTPUT_MARK != 0
    }

    pub(super) fn output_config(&self) -> Option<OutputConfig> {
        if self.0.marks.load(Acquire) & HAS_OUTPUT_MARK == 0 {
            return None;
        }
        self.0.hot.load_full()?.output.as_deref().cloned()
    }

    fn word_mask(&self) -> u32 {
        let words = self.0.words().map_or(ALL_WORDS, |w| w & ALL_WORDS);
        if self.has_cleared_bit() {
            words | (1 << NOTICE_AT)
        } else {
            words
        }
    }

    pub(super) fn mentions(&self, text: &str) -> bool {
        if let Some(at) = word_at(text) {
            if at == NOTICE_AT {
                if mutated(Mutation::StoredNoticesIgnored) && self.is_stored() {
                    return false;
                }
                if self.is_cleared() {
                    return true;
                }
            }
            return self.0.words().is_none_or(|w| w & (1 << at) != 0);
        }
        if let Some(m) = self
            .0
            .stored(|s| s.resident().is_none_or(|o| json_mentions(&o, text)))
        {
            return m;
        }
        if self.is_cleared() || self.0.has_typed() {
            return true;
        }
        self.0
            .content()
            .and_then(|c| c.json().map(|j| json_mentions(j, text)))
            .unwrap_or(true)
    }

    fn settled(message: Message) -> Self {
        match serde_json::to_string(&message) {
            Ok(json) => Self(
                Arc::new(Entry::new(
                    &message,
                    None,
                    Some(EncodedPayload::from_json(json.into())),
                )),
                wire_id(),
            ),
            Err(_) => Self::from(message),
        }
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn loaded(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str::<Message>(json).map(Self::settled)
    }

    fn stored(stored: StoredMessage) -> Result<Self, String> {
        let message = Message {
            role: stored.role,
            content: stored.content,
            output_config: stored.output_config,
        };
        let Some(original) = stored.paged else {
            return Ok(Self::settled(message));
        };
        let results = stored
            .results
            .ok_or("a paged message lists its cleared results")?;
        if !EncodedPayload::is_key(&original) {
            return Err(format!(
                "a paged message names {original:?}, which is not a record key"
            ));
        }
        let json = serde_json::to_string(&message).map_err(|e| e.to_string())?;
        let entry = Entry::new(&message, None, None);
        entry.marks.fetch_or(PAGED_MARK, AcqRel);
        let hot = entry.ensure_hot();
        hot.content.store(Some(Arc::new(Content::Paged(Box::new((
            original,
            EncodedPayload::from_json(json.into()),
        ))))));
        entry.record_results_meta(&results);
        let _ = hot.results.set(results);
        entry.flags.fetch_or(STORED | WIRE_CLEARED, AcqRel);
        Ok(Self(Arc::new(entry), wire_id()))
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn cleared(&self) -> Self {
        Self(Arc::clone(&self.0), self.1 | CLEARED_WIRE)
    }

    fn cleared_form(&self) -> Option<Arc<ClearedForm>> {
        if !self.is_cleared() {
            return None;
        }
        if let Some(form) = self.0.hot.load_full().and_then(|h| h.cleared.load_full()) {
            return Some(form);
        }
        let blocks = self.0.result_blocks()?;
        let build = |json: &str, planned: Option<(EncodedPayload, SharedStr)>| {
            let splices = result_splices(json, &blocks)?;
            let written = crate::spliced(json, &splices);
            Some(Arc::new(ClearedForm {
                digests: MessageDigests::of(&written),
                written: Arc::from(written),
                planned: planned.map(|(r, o)| Box::new((r, o, splices))),
            }))
        };
        let form = match self.0.content().as_deref() {
            None => build(&self.0.external_json()?, None)?,
            Some(Content::Wire(s)) => build(s.as_str(), None)?,
            Some(Content::Zstd(b)) => build(&decompress_wire(b), None)?,
            Some(Content::Full(f)) => {
                let owner = f.0.shared().ok()?;
                build(&owner, Some((f.0.clone(), owner.clone())))?
            }
            Some(Content::Paged(_) | Content::Stored(_)) => return None,
        };
        self.0.ensure_hot().cleared.store(Some(Arc::clone(&form)));
        Some(form)
    }

    pub(super) fn mark_wire_cleared(&self) {
        if !self.has_cleared_bit() {
            return;
        }
        let flags = self.0.flags.fetch_or(WIRE_CLEARED, AcqRel);
        if flags & (STORED | WIRE_CLEARED) == STORED {
            self.0.page();
            return;
        }
        if flags & (STORED | WIRE_CLEARED) != 0 || mutated(Mutation::WireTypedKept) {
            return;
        }
        let Some(content) = self.0.content() else {
            return;
        };
        if nanocode_sync::external_store().is_some()
            && let Some(json) = match &*content {
                Content::Wire(s) => Some(s.as_str()),
                Content::Full(f) if f.1.is_none() => f.0.json().ok(),
                _ => None,
            }
            && let Some(blob) = nanocode_sync::external_put_raw(json.as_bytes())
        {
            let typed = self.0.hot.load_full().and_then(|h| h.typed.load_full());
            self.0.capture_meta(json, typed.as_deref(), true);
            if let Ok(end) = u32::try_from(json.len()) {
                self.0.install_external(
                    Arc::new(ExternalChunk::from_blob(blob)),
                    0,
                    end,
                    &Some(Arc::clone(&content)),
                );
                return;
            }
        }
        if let Content::Wire(slice) = &*content
            && slice.len() >= 128
        {
            let _ = self.cleared_form();
            let compressed = Arc::from(
                nanocode_zstd::compress(slice.as_bytes(), nanocode_gatelog::LEVEL_MIN)
                    .expect("wire compresses"),
            );
            self.0.cas_content(
                &Some(Arc::clone(&content)),
                Some(Arc::new(Content::Zstd(compressed))),
            );
        }
    }

    pub(super) fn image_count(&self, count: impl FnOnce(&Self) -> usize) -> usize {
        if self.is_cleared() {
            return count(self);
        }
        match self.0.flags.load(Acquire) & IMG_MASK {
            IMG_ZERO => return 0,
            IMG_HOT => {
                if let Some(n) = self
                    .0
                    .hot
                    .load_full()
                    .map(|h| h.images.load(Acquire))
                    .filter(|&n| n != IMAGES_UNKNOWN)
                {
                    return n as usize;
                }
            }
            _ => {}
        }
        let images = count(self);
        if let Ok(known) = u32::try_from(images)
            && known != IMAGES_UNKNOWN
        {
            self.0.record_images_meta(known);
        }
        images
    }

    pub(super) fn has_companions(&self, check: impl FnOnce(&Message) -> bool) -> bool {
        if self.is_cleared() {
            return check(&self.typed());
        }
        self.0.flag(COMPANIONS_KNOWN, COMPANIONS, || {
            if !self.0.has_typed()
                && self
                    .0
                    .content()
                    .is_some_and(|c| c.json().is_some_and(no_companions_json))
            {
                return false;
            }
            check(&self.0.typed())
        })
    }

    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) && self.has_cleared_bit() == other.has_cleared_bit()
    }

    pub(super) fn into_message(self) -> Message {
        if self.is_cleared() {
            return Arc::unwrap_or_clone(self.typed());
        }
        match Arc::try_unwrap(self.0) {
            Ok(entry) => Arc::unwrap_or_clone(entry.typed()),
            Err(entry) => Message::clone(&entry.typed()),
        }
    }

    pub(super) fn record(&self) -> serde_json::Result<EncodedPayload> {
        if self.is_cleared() {
            return Ok(EncodedPayload::from_json(
                serde_json::to_string(&*self.typed())?.into(),
            ));
        }
        match self.0.content().as_deref() {
            Some(Content::Wire(s)) => return Ok(EncodedPayload::from_slice(s.clone())),
            Some(Content::Zstd(b)) => {
                return Ok(EncodedPayload::from_json(Arc::from(decompress_wire(b))));
            }
            Some(Content::Full(f)) => return Ok(f.0.clone()),
            Some(Content::Paged(p)) => return Ok(EncodedPayload::from_key(&p.0)),
            Some(Content::Stored(s)) => return Ok(EncodedPayload::from_key(&s.key())),
            None => {
                if let Some(json) = self.0.external_json() {
                    return Ok(EncodedPayload::from_json(Arc::from(json)));
                }
            }
        }
        let rec = EncodedPayload::from_json(serde_json::to_string(&*self.0.typed())?.into());
        let next = Some(Arc::new(Content::Full(Box::new((rec.clone(), None)))));
        if self.0.cas_content(&None, next) {
            Ok(rec)
        } else {
            self.record()
        }
    }

    fn ensure_wire(&self) -> serde_json::Result<Arc<Content>> {
        if let Some(content) = self.0.content() {
            return Ok(content);
        }
        let typed = self.0.typed();
        let json = serde_json::to_string(&*typed)?;
        self.0.capture_meta(&json, Some(&typed), false);
        let wire = Arc::new(Content::Wire(SharedStr::new(Arc::from(json))));
        if self.0.cas_content(&None, Some(Arc::clone(&wire))) {
            if !mutated(Mutation::WireTypedKept)
                && let Some(hot) = self.0.hot.load_full()
            {
                hot.typed.store(None);
            }
            return Ok(wire);
        }
        Ok(self.0.content().expect("wire bytes"))
    }

    pub(super) fn json_len(&self) -> usize {
        if !self.is_cleared()
            && let Some(len) = self.0.stored(Stored::length).filter(|&l| l > 0)
        {
            return len as usize;
        }
        self.with_json(str::len).unwrap_or(0)
    }

    pub(super) fn with_json<R>(&self, read: impl FnOnce(&str) -> R) -> serde_json::Result<R> {
        if self.is_cleared() {
            return Ok(read(&serde_json::to_string(&*self.typed())?));
        }
        if self.0.content().is_none() && self.0.external_chunk.load().is_none() {
            self.ensure_wire()?;
        }
        Ok(self.0.with_raw_json(read).expect("message bytes"))
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn committed(&self) {
        if self.0.content().is_none() {
            return;
        }
        if !mutated(Mutation::WireTypedKept)
            && let Some(hot) = self.0.hot.load_full()
        {
            hot.typed.store(None);
        }
        if !self.has_cleared_bit() && self.0.flags.fetch_or(STORED, AcqRel) & WIRE_CLEARED != 0 {
            self.0.page();
        }
    }

    fn install_indexed(
        &self,
        content: Arc<Content>,
        record: &EncodedPayload,
        pre: Option<Stored>,
        keep_loaded: bool,
    ) -> bool {
        let Ok(owner) = record.shared_json() else {
            return false;
        };
        if scan(&owner).resident {
            return true;
        }
        let Some(mut stored) = pre.or_else(|| {
            if !keep_loaded
                && self.0.flags.load(Acquire) & INDEXED_AT_RECORD != 0
                && !self.0.has_typed()
            {
                #[cfg(not(nanocode_gates_only))]
                crate::sim::reparsed();
            }
            self.0
                .indexed_for(record, &self.0.typed(), true, scan, |j| {
                    Some(MessageDigests::of(j))
                })
        }) else {
            return true;
        };
        if keep_loaded {
            stored.loaded = Some(owner);
        } else {
            assert_eq!(owner.len(), stored.length() as usize);
            assert!(EncodedPayload::is_key(&stored.key()));
        }
        if let Some(hot) = self.0.hot.load_full() {
            hot.cleared.store(None);
        }
        let swapped = self.0.cas_content(
            &Some(content),
            Some(Arc::new(Content::Stored(Box::new(stored)))),
        );
        if keep_loaded
            && swapped
            && let Some(hot) = self.0.hot.load_full()
        {
            hot.typed.store(None);
        }
        swapped
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn index_only(&self) {
        if self.has_cleared_bit() || mutated(Mutation::IndexHoldsPayload) {
            return;
        }
        let Some(content) = self.0.content() else {
            return;
        };
        let (record, pre) = match &*content {
            Content::Full(f) => (f.0.clone(), f.1.as_deref().cloned()),
            Content::Wire(s) => (EncodedPayload::from_slice(s.clone()), None),
            Content::Zstd(b) => (
                EncodedPayload::from_json(Arc::from(decompress_wire(b))),
                None,
            ),
            Content::Paged(_) | Content::Stored(_) => return,
        };
        self.install_indexed(content, &record, pre, false);
    }

    pub(super) fn hold_indexed(&self) -> bool {
        let held = || self.has_cleared_bit() || self.0.flags.load(Acquire) & HOLD_SETTLED != 0;
        if held() {
            return true;
        }
        let settle = match self.0.content() {
            None => self.ensure_wire().is_ok(),
            Some(c) => match &*c {
                Content::Full(f) => {
                    let (record, pre) = (f.0.clone(), f.1.as_deref().cloned());
                    self.install_indexed(Arc::clone(&c), &record, pre, true)
                }
                _ => {
                    if let Some(hot) = self.0.hot.load_full() {
                        hot.typed.store(None);
                    }
                    true
                }
            },
        };
        if settle {
            self.0.flags.fetch_or(HOLD_SETTLED, AcqRel);
        }
        held()
    }

    pub(super) fn stored_tool_uses(&self) -> Option<Arc<[String]>> {
        self.0.stored(|s| Arc::clone(&s.tool_uses))
    }

    pub(super) fn is_stored(&self) -> bool {
        self.0.stored(|_| ()).is_some()
    }

    pub(super) fn is_unloaded(&self) -> bool {
        self.0.stored(|s| !s.is_resident()).unwrap_or(false)
    }

    pub(super) fn unloaded(&self) -> Option<Arc<str>> {
        self.0
            .stored(|s| (!s.is_resident()).then(|| s.key()))
            .flatten()
    }

    pub(super) fn load(&self, owner: Option<Arc<str>>) {
        if let Some(content) = self.0.content()
            && let Some(stored) = content.stored()
            && (owner.is_some() || stored.is_resident())
        {
            match &owner {
                Some(o) => assert_eq!(o.len(), stored.length() as usize),
                None => {
                    stored.digests();
                    stored.cleared();
                    stored.key();
                }
            }
            let loaded = Stored {
                loaded: owner,
                ..stored.clone()
            };
            self.0.cas_content(
                &Some(Arc::clone(&content)),
                Some(Arc::new(Content::Stored(Box::new(loaded)))),
            );
        }
    }

    pub(super) fn user_turn_start(&self) -> bool {
        self.0.stored(|s| s.turn_start).unwrap_or_else(|| {
            self.0.role() == Role::User
                && self.0.flag(TURN_START_KNOWN, TURN_START, || {
                    (!self.0.has_typed()
                        && self.0.content().is_some_and(|c| {
                            c.json().is_some_and(|j| !j.contains("\"tool_result\""))
                        }))
                        || crate::is_user_turn_start(&self.view())
                })
        })
    }

    fn durable_key(&self) -> Option<Arc<str>> {
        self.paged_original()
            .or_else(|| self.record().ok().map(|r| Arc::from(r.key())))
    }

    pub(super) fn recorded(message: Message, record: EncodedPayload) -> Self {
        assert!(record.json().is_ok());
        let typed = Arc::new(message);
        Self(
            Arc::new(Entry::new(&typed, Some(Arc::clone(&typed)), Some(record))),
            wire_id(),
        )
    }

    pub(super) fn plain_chunk(
        &self,
        finder: &Finder<'_>,
        bash: bool,
    ) -> Result<(usize, SharedStr), bool> {
        if self.is_cleared() || self.0.has_typed() {
            return Err(true);
        }
        let Some(content) = self.0.content() else {
            return Err(self
                .0
                .external_json()
                .is_none_or(|j| finder.find(j.as_bytes()).is_some()));
        };
        if let Content::Wire(s) = &*content {
            return Ok((Arc::as_ptr(s.owner()) as *const () as usize, s.clone()));
        }
        if let Some(json) = content.json() {
            return Err(finder.find(json.as_bytes()).is_some());
        }
        Err(match &*content {
            Content::Stored(s) => {
                (s.loaded.is_some()
                    || !bash
                    || s.cold.as_ref().is_none_or(|c| c.block.may_hold_bash()))
                    && s.resident()
                        .is_none_or(|o| finder.find(o.as_bytes()).is_some())
            }
            Content::Zstd(b) => finder.find(decompress_wire(b).as_bytes()).is_some(),
            _ => true,
        })
    }

    pub(super) fn restored(record: EncodedPayload) -> Result<Self, DurError> {
        let (role, output_config) = {
            let json = record.json()?;
            let meta: PayloadMeta<'_> =
                serde_json::from_str(json).map_err(DurError::InvalidPayload)?;
            if !meta.content.get().starts_with('[') || mutated(Mutation::WireTypedKept) {
                let msg =
                    serde_json::from_str::<Message>(json).map_err(DurError::InvalidPayload)?;
                return Ok(Self::recorded(msg, record));
            }
            (meta.role, meta.output_config)
        };
        Ok(Self(
            Arc::new(Entry::from_parts(role, output_config, None, Some(record))),
            wire_id(),
        ))
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn restored_stored(record: EncodedPayload) -> Result<Self, String> {
        let json = record.json().map_err(|e| e.to_string())?;
        if json.contains("\"paged\"") {
            return Self::stored(serde_json::from_str(json).map_err(|e| e.to_string())?);
        }
        let message = Self::restored(record).map_err(|e| e.to_string())?;
        message.committed();
        Ok(message)
    }

    pub(super) fn recorded_view(
        mut message: Message,
        record: EncodedPayload,
        indexed: bool,
    ) -> (Self, MessageView<'static>, Vec<ToolInput>) {
        if mutated(Mutation::WireTypedKept) {
            let recorded = Self::recorded(message, record);
            let view = recorded.view();
            let inputs = tool_inputs(&view);
            return (recorded, view, inputs);
        }
        let mut recorded = recorded_inputs(&record, &message).into_iter();
        assert!(record.json().is_ok());
        let entry = Entry::new(&message, None, Some(record));
        if indexed {
            entry.flags.fetch_or(INDEXED_AT_RECORD, AcqRel);
            if let Some(content) = entry.content()
                && let Content::Full(f) = &*content
                && f.1.is_none()
                && let Some(stored) =
                    entry.indexed_for(&f.0, &message, true, scan, |j| Some(MessageDigests::of(j)))
            {
                let next = Content::Full(Box::new((f.0.clone(), Some(Box::new(stored)))));
                entry.ensure_hot().content.store(Some(Arc::new(next)));
            }
        }
        let mut inputs = Vec::new();
        for block in &mut message.content {
            match block {
                ContentBlock::Thinking {
                    thinking,
                    signature,
                    ..
                } => {
                    let _ = (std::mem::take(thinking), std::mem::take(signature));
                }
                ContentBlock::RedactedThinking { data, .. } => {
                    let _ = std::mem::take(data);
                }
                ContentBlock::ToolUse { input, .. } => inputs.push(ToolInput {
                    value: std::mem::take(input),
                    recorded: recorded.next().flatten(),
                }),
                _ => {}
            }
        }
        assert!(!entry.has_typed());
        (
            Self(Arc::new(entry), wire_id()),
            MessageView::Shared(Arc::new(message)),
            inputs,
        )
    }

    pub(super) fn with_words(self, words: Option<u32>) -> Self {
        if let Some(words) = words {
            assert_ne!(words & WORDS_KNOWN, 0);
            self.0.marks.fetch_or(words, AcqRel);
        }
        self
    }

    pub(super) fn folded(message: Message, record: Option<Arc<str>>) -> Self {
        let Some(json) = record else {
            return Self::from(message);
        };
        assert!(json.starts_with('{'));
        let typed = Arc::new(message);
        Self(
            Arc::new(Entry::new(
                &typed,
                Some(Arc::clone(&typed)),
                Some(EncodedPayload::from_json(json)),
            )),
            wire_id(),
        )
    }

    pub(super) fn unpacked(json: Arc<str>, words: u32, index: &[u8]) -> Option<Self> {
        Self::unpacked_from(Some(json), None, Some(words), index)
    }

    pub(super) fn unpacked_cold(cold: ColdSlot, words: Option<u32>, index: &[u8]) -> Option<Self> {
        Self::unpacked_from(None, Some(cold), words, index)
    }

    fn unpacked_from(
        json: Option<Arc<str>>,
        cold: Option<ColdSlot>,
        words: Option<u32>,
        index: &[u8],
    ) -> Option<Self> {
        if words.is_some_and(|w| w & WORDS_KNOWN == 0) {
            return None;
        }
        let known_len = match (&json, &cold) {
            (Some(j), _) => Some(u32::try_from(j.len()).ok()?),
            (None, Some(_)) => None,
            (None, None) => return None,
        };
        let mut r = IndexReader(index);
        let role = match r.array::<1>()? {
            [0] => Role::User,
            [1] => Role::Assistant,
            _ => return None,
        };
        let key = if r.flag()? {
            Some(Arc::from(r.text().filter(|k| EncodedPayload::is_key(k))?))
        } else {
            None
        };
        let layout = MessageLayout::unpacked(r.array()?)?;
        let stored_words = u16::from_le_bytes(r.array()?);
        let (turn_start, compacted, companions, is_paged) =
            (r.flag()?, r.flag()?, r.flag()?, r.flag()?);
        let mut prev = 0_u32;
        let splices = r.read_vec(8, |r| {
            let (start, end) = (r.u32()?, r.u32()?);
            if start > end || known_len.is_some_and(|l| end > l) || prev > start {
                return None;
            }
            prev = end;
            Some(Splice {
                start,
                end,
                with: CLEARED_JSON,
            })
        })?;
        let results = r.read_vec(12, |r| {
            Some((
                usize::try_from(r.u32()?).ok()?,
                u64::from_le_bytes(r.array()?),
            ))
        })?;
        let tool_uses = r.read_vec(4, |r| Some(r.text()?.to_owned()))?;
        if !r.0.is_empty() || splices.len() != results.len() || (is_paged && results.is_empty()) {
            return None;
        }
        let stored = Stored {
            key: lock_from(key),
            length: lock_from(known_len),
            digests: OnceLock::new(),
            layout,
            words: stored_words,
            turn_start,
            compacted,
            is_paged,
            splices: if splices.is_empty() {
                Arc::clone(&NO_SPLICES)
            } else {
                splices.into()
            },
            cleared: OnceLock::new(),
            paged: OnceLock::new(),
            tool_uses: if tool_uses.is_empty() {
                Arc::clone(&NO_TOOL_USES)
            } else {
                tool_uses.into()
            },
            loaded: json,
            cold,
        };
        let flags = encode_role(role)
            | IMG_ZERO
            | COMPANIONS_KNOWN
            | HOLD_SETTLED
            | if companions { COMPANIONS } else { 0 };
        let typed = if mutated(Mutation::WireTypedKept) {
            SwapOption::new(
                serde_json::from_str::<Message>(&stored.resident().unwrap_or_default())
                    .ok()
                    .map(Arc::new),
            )
        } else {
            SwapOption::empty()
        };
        let hot = Arc::new(HotEntry {
            typed,
            content: SwapOption::new(Some(Arc::new(Content::Stored(Box::new(stored))))),
            results: OnceLock::from(results.into_boxed_slice()),
            images: AtomicU32::new(0),
            ..HotEntry::empty()
        });
        let entry = Entry::from_hot(
            Arc::clone(&hot),
            flags,
            words.unwrap_or(u32::from(stored_words) | WORDS_KNOWN),
        );
        if let Some(res) = hot.results.get() {
            entry.record_results_meta(res);
        }
        Some(Self(Arc::new(entry), wire_id()))
    }

    fn subscription_or_same<'a>(
        &self,
        json: &str,
        same_encoded: impl FnOnce() -> Result<Encoded<'a>, ClaudeError>,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<Encoded<'a>, ClaudeError> {
        let mut wire = None;
        let same = self.0.flag(SAME_WIRE_KNOWN, SAME_WIRE, || {
            let encoded = encode(&self.0.typed());
            let same = encoded.as_deref().is_ok_and(|e| e == json);
            wire = Some(encoded);
            same
        });
        if same {
            return same_encoded();
        }
        match wire {
            Some(wire) => wire.map(Encoded::Owned),
            None => crate::subscription_wire::encode_record(json).map(Encoded::Owned),
        }
    }
}

pub(super) struct ToolInput {
    pub(super) value: RawInput,
    pub(super) recorded: Option<SharedStr>,
}

pub(super) fn tool_inputs(view: &MessageView<'_>) -> Vec<ToolInput> {
    view.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { input, .. } => Some(ToolInput {
                value: input.clone(),
                recorded: None,
            }),
            _ => None,
        })
        .collect()
}

const SHARED_INPUT_RECORD: usize = 64 * 1024;

pub(super) fn shed_inputs(json: &str, message: &mut Message) -> bool {
    if json.len() < SHARED_INPUT_RECORD {
        return false;
    }
    let mut shed = false;
    for block in &mut message.content {
        if let ContentBlock::ToolUse { input, .. } = block {
            let _ = std::mem::take(input);
            shed = true;
        }
    }
    shed
}

pub(super) fn restore_inputs(
    record: &EncodedPayload,
    message: &mut Message,
) -> Result<(), serde_json::Error> {
    use serde::de::Error as _;
    let recorded = recorded_inputs(record, message);
    let mut whole: Option<Message> = None;
    let uses = message.content.iter_mut().filter_map(|b| match b {
        ContentBlock::ToolUse { input, .. } => Some(input),
        _ => None,
    });
    for (index, (input, recorded)) in uses.zip(recorded).enumerate() {
        if let Some(recorded) = recorded {
            *input = RawInput::shared(recorded)?;
            continue;
        }
        let whole = match &mut whole {
            Some(w) => w,
            None => {
                let json = record
                    .json()
                    .map_err(|e| serde_json::Error::custom(e.to_string()))?;
                whole.insert(serde_json::from_str(json)?)
            }
        };
        let parsed = whole
            .content
            .iter_mut()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { input, .. } => Some(input),
                _ => None,
            })
            .nth(index)
            .ok_or_else(|| {
                serde_json::Error::custom("a recorded message holds each of its tool uses")
            })?;
        *input = std::mem::take(parsed);
    }
    Ok(())
}

fn recorded_inputs(record: &EncodedPayload, message: &Message) -> Vec<Option<SharedStr>> {
    let uses = message
        .content
        .iter()
        .filter(|b| matches!(b, ContentBlock::ToolUse { .. }))
        .count();
    let extract = || -> Option<Vec<Option<SharedStr>>> {
        let shared = record
            .shared()
            .ok()
            .filter(|s| uses > 0 && s.len() >= SHARED_INPUT_RECORD)?;
        let json = shared.as_str();
        let parsed: RawMsg<'_> = serde_json::from_str(json).ok()?;
        (parsed.content.len() == message.content.len()).then(|| {
            let (base, offset) = (json.as_ptr() as usize, shared.range().start);
            message
                .content
                .iter()
                .zip(&parsed.content)
                .filter_map(|(block, parsed)| {
                    let ContentBlock::ToolUse { id, .. } = block else {
                        return None;
                    };
                    let same = parsed.kind == "tool_use"
                        && parsed
                            .id
                            .and_then(|r| serde_json::from_str::<Cow<'_, str>>(r.get()).ok())
                            .as_deref()
                            == Some(id.as_str());
                    Some(parsed.input.filter(|_| same).and_then(|input| {
                        let s = input.get();
                        let start = offset + (s.as_ptr() as usize - base);
                        SharedStr::slice(Arc::clone(shared.owner()), start..start + s.len())
                    }))
                })
                .collect()
        })
    };
    extract().unwrap_or_else(|| vec![None; uses])
}

impl From<Message> for HistoryMessage {
    fn from(message: Message) -> Self {
        let typed = Arc::new(message);
        Self(
            Arc::new(Entry::new(&typed, Some(Arc::clone(&typed)), None)),
            wire_id(),
        )
    }
}

impl PartialEq for HistoryMessage {
    fn eq(&self, other: &Self) -> bool {
        if self.ptr_eq(other) {
            return true;
        }
        if self.is_stored() || other.is_stored() {
            return self.has_cleared_bit() == other.has_cleared_bit()
                && self.durable_key().is_some()
                && self.durable_key() == other.durable_key();
        }
        if self.is_cleared() || other.is_cleared() {
            return *self.typed() == *other.typed();
        }
        if (self.0.marks.load(Acquire) | other.0.marks.load(Acquire)) & PAGED_MARK != 0 {
            return self.durable_key().is_some() && self.durable_key() == other.durable_key();
        }
        if let (Some(l), Some(r)) = (self.0.content(), other.0.content())
            && let (Some(l), Some(r)) = (l.json(), r.json())
        {
            return l == r;
        }
        *self.typed() == *other.typed()
    }
}

impl Serialize for HistoryMessage {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.is_cleared() {
            return self.typed().serialize(s);
        }
        match self.0.content().as_deref() {
            Some(Content::Wire(w)) => ser_raw(w.as_str(), s),
            Some(Content::Zstd(b)) => ser_raw(&decompress_wire(b), s),
            Some(Content::Stored(st)) => st.with_owner(|j| ser_raw(j, s)),
            Some(Content::Full(f)) => match f.0.json() {
                Ok(j) => ser_raw(j, s),
                Err(_) => self.typed().serialize(s),
            },
            Some(Content::Paged(p)) => {
                let typed = self.0.typed();
                let hot = self.0.hot.load_full();
                PagedOut {
                    role: typed.role,
                    content: &typed.content,
                    output_config: typed.output_config.as_ref(),
                    paged: &p.0,
                    results: hot
                        .as_deref()
                        .and_then(|h| h.results.get())
                        .map_or(&[][..], |r| &r[..]),
                }
                .serialize(s)
            }
            None => match self.0.external_json() {
                Some(j) => ser_raw(&j, s),
                None => self.typed().serialize(s),
            },
        }
    }
}

impl<'de> Deserialize<'de> for HistoryMessage {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::stored(StoredMessage::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

impl WireMessage for HistoryMessage {
    fn message(&self) -> MessageView<'_> {
        self.view()
    }

    #[inline]
    fn wire_id(&self) -> Option<u64> {
        Some(self.1 as u64)
    }

    fn append_cold_run(
        messages: &[Self],
        at: usize,
        out: &mut String,
        ranges: &mut Vec<Range<usize>>,
    ) -> usize {
        let cold_slot = |m: &Self| -> Option<(Arc<ColdBlock>, u16)> {
            if m.is_cleared() || m.0.has_typed() {
                return None;
            }
            let c = m.0.content()?;
            let st = c.stored().filter(|s| s.loaded.is_none())?;
            let cold = st.cold.as_ref()?;
            Some((Arc::clone(&cold.block), cold.slot))
        };
        let Some((block, first)) = messages.get(at).and_then(cold_slot) else {
            return 0;
        };
        let mut count = 1;
        while let Some((nb, ns)) = messages.get(at + count).and_then(cold_slot)
            && Arc::ptr_eq(&block, &nb)
            && usize::from(ns) == usize::from(first) + count
        {
            count += 1;
        }
        if count > 1 {
            block.append_slots_to(first, count, out, ranges);
            count
        } else {
            0
        }
    }

    fn layout(&self) -> MessageLayout {
        if !self.is_cleared() && self.0.flags.load(Acquire) & LAYOUT_PLAIN != 0 {
            return MessageLayout::plain_eligible();
        }
        if let Some(layout) = self.0.stored(|s| s.layout) {
            return layout;
        }
        if !self.is_cleared()
            && !self.0.has_typed()
            && let Some(layout) = self
                .0
                .content()
                .and_then(|c| MessageLayout::from_json(self.0.role(), c.json()?))
        {
            self.0.flags.fetch_or(LAYOUT_PLAIN, AcqRel);
            return layout;
        }
        <Message as WireMessage>::layout(&self.typed())
    }

    fn digests(
        &self,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<MessageDigests, ClaudeError> {
        let cleared = self.is_cleared();
        if let Some(digests) = self.0.stored(|s| {
            if cleared {
                s.cleared().expect("cleared stored digests")
            } else {
                s.digests()
            }
        }) {
            return Ok(digests);
        }
        if let Some(form) = self.cleared_form() {
            return Ok(form.digests);
        }
        Ok(MessageDigests::of(&self.encoded(false, encode)?))
    }

    fn compacted(&self) -> bool {
        self.0.stored(|s| s.compacted).unwrap_or_else(|| {
            self.0.flag(COMPACTED_KNOWN, COMPACTED, || {
                self.mentions("compaction") && <Message as WireMessage>::compacted(&self.typed())
            })
        })
    }

    fn planned(&self) -> Option<PlannedMessage> {
        let cleared = self.is_cleared();
        if let Some(planned) = self.0.stored(|s| {
            let (key, len) = (s.key(), s.length());
            let splices = if cleared {
                Arc::clone(&s.splices)
            } else {
                Arc::from([])
            };
            match s.resident() {
                Some(owner) => PlannedMessage::held(key, owner, len, splices),
                None => PlannedMessage::cached(key, Weak::clone(&UNLOADED), len, splices),
            }
        }) {
            return Some(planned);
        }
        let form = self.cleared_form()?;
        let (record, owner, splices) = form.planned.as_deref()?;
        let len = u32::try_from(owner.len()).ok()?;
        let owner = owner
            .clone()
            .into_whole()
            .unwrap_or_else(|s| Arc::from(s.as_str()));
        Some(PlannedMessage::held(
            Arc::from(record.key()),
            owner,
            len,
            Arc::clone(splices),
        ))
    }

    fn shared_wire(&self) -> Option<SharedStr> {
        if self.is_cleared() {
            return None;
        }
        match self.0.content().as_deref()? {
            Content::Wire(s) => Some(s.clone()),
            Content::Full(f) => f.0.shared().ok(),
            _ => None,
        }
    }

    fn external_wire(&self) -> Option<(Arc<ExternalChunk>, Range<usize>)> {
        if self.is_cleared() || self.0.content().is_some() {
            return None;
        }
        let chunk = self.0.external_chunk.load_full()?;
        let (s, e) = (
            self.0.external_start.load(Acquire) as usize,
            self.0.external_end.load(Acquire) as usize,
        );
        Some((chunk, s..e))
    }

    fn adopt_wire(&self, slice: SharedStr) {
        if self.has_cleared_bit() {
            return;
        }
        let Some(current) = self.0.content() else {
            return;
        };
        match &*current {
            Content::Wire(ex) => {
                if Arc::ptr_eq(ex.owner(), slice.owner()) && ex.range() == slice.range() {
                    return;
                }
                debug_assert_eq!(ex.as_str(), slice.as_str());
            }
            other if self.0.content_matches(other, slice.as_str()) => {
                if matches!(other, Content::Full(_))
                    && let Some(typed) = self.0.hot.load_full().and_then(|h| h.typed.load_full())
                {
                    self.0.capture_meta(slice.as_str(), Some(&typed), false);
                }
            }
            _ => return,
        }
        if self
            .0
            .cas_content(&Some(current), Some(Arc::new(Content::Wire(slice))))
            && !mutated(Mutation::WireTypedKept)
            && let Some(hot) = self.0.hot.load_full()
        {
            hot.typed.store(None);
        }
    }

    fn adopt_wire_external(&self, chunk: Arc<ExternalChunk>, range: Range<usize>, json: &str) {
        if self.has_cleared_bit() {
            if !mutated(Mutation::WireTypedKept) {
                if let Some(hot) = self.0.hot.load_full() {
                    hot.cleared.store(None);
                    hot.typed.store(None);
                }
                self.0.try_drop_hot();
            }
            return;
        }
        let (Ok(start), Ok(end)) = (u32::try_from(range.start), u32::try_from(range.end)) else {
            return;
        };
        if let Some(ex) = self.0.external_chunk.load_full()
            && ex.id() == chunk.id()
            && self.0.external_start.load(Acquire) == start
            && self.0.external_end.load(Acquire) == end
        {
            self.0.try_drop_hot();
            return;
        }
        let current = self.0.content();
        if current
            .as_deref()
            .is_some_and(|c| !self.0.content_matches(c, json))
        {
            return;
        }
        let typed = self.0.hot.load_full().and_then(|h| h.typed.load_full());
        self.0.capture_meta(json, typed.as_deref(), true);
        self.0.install_external(chunk, start, end, &current);
    }

    fn encoded<'a>(
        &'a self,
        subscription: bool,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<Encoded<'a>, ClaudeError> {
        assert!(!self.reaches_wire_uncleared());
        if self.is_cleared() {
            if !subscription {
                if let Some(form) = self.cleared_form() {
                    return Ok(Encoded::Shared(Arc::clone(&form.written)));
                }
                if let Some(c) = self.0.content()
                    && let Some(st) = c.stored().filter(|s| s.is_resident())
                {
                    return Ok(match st.paged_str() {
                        Some(p) => Encoded::Shared(p),
                        None => Encoded::Owned(st.with_owner(|o| crate::spliced(o, &st.splices))),
                    });
                }
            }
            let typed = self.typed();
            return if subscription {
                encode(&typed).map(Encoded::Owned)
            } else {
                Ok(Encoded::Owned(serde_json::to_string(&*typed)?))
            };
        }
        let owned = |json: String| {
            if subscription {
                crate::subscription_wire::encode_record(&json).map(Encoded::Owned)
            } else {
                Ok(Encoded::Owned(json))
            }
        };
        if self.0.content().is_none()
            && let Some(json) = self.0.external_json()
        {
            return owned(json);
        }
        let content = self.ensure_wire()?;
        match &*content {
            Content::Stored(st) if !subscription => {
                self.0.flags.fetch_or(OWNER_ENCODED, AcqRel);
                Ok(Encoded::Shared(st.owner()))
            }
            Content::Stored(_) => {
                self.0.flags.fetch_and(!OWNER_ENCODED, AcqRel);
                encode(&self.0.typed()).map(Encoded::Owned)
            }
            Content::Wire(s) if !subscription => Ok(Encoded::Slice(s.clone())),
            Content::Wire(s) => {
                self.subscription_or_same(s.as_str(), || Ok(Encoded::Slice(s.clone())), encode)
            }
            Content::Zstd(b) => owned(decompress_wire(b)),
            Content::Full(f) => {
                let shared = || {
                    f.0.shared_json()
                        .map(Encoded::Shared)
                        .map_err(|e| ClaudeError::Protocol(e.to_string()))
                };
                if !subscription {
                    return shared();
                }
                let json = f.0.json().expect("message bytes");
                self.subscription_or_same(json, shared, encode)
            }
            Content::Paged(p) => {
                if !subscription {
                    p.1.shared_json()
                        .map(Encoded::Shared)
                        .map_err(|e| ClaudeError::Protocol(e.to_string()))
                } else {
                    encode(&self.0.typed()).map(Encoded::Owned)
                }
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct CodeRound(Arc<(EncodedPayload, usize)>);

impl CodeRound {
    #[cfg(not(nanocode_gates_only))]
    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn record(&self) -> serde_json::Result<EncodedPayload> {
        Ok(self.0.0.clone())
    }

    pub(super) fn bytes(&self) -> usize {
        self.0.1
    }

    fn json(&self) -> &str {
        self.0.0.json().expect("code round bytes")
    }
}

impl From<serde_json::Value> for CodeRound {
    fn from(value: serde_json::Value) -> Self {
        let json = serde_json::to_string(&value).expect("JSON value serializes");
        Self(Arc::new((
            EncodedPayload::from_json(json.into()),
            super::bounded_json_len(&value, usize::MAX),
        )))
    }
}

impl PartialEq for CodeRound {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.json() == other.json()
    }
}

impl Serialize for CodeRound {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        ser_raw(self.json(), s)
    }
}

impl<'de> Deserialize<'de> for CodeRound {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        serde_json::Value::deserialize(d).map(Self::from)
    }
}

#[cfg(not(nanocode_gates_only))]
static ADMITTED_EPOCH: AtomicU64 = AtomicU64::new(1);

fn admitted_hash(id: &str) -> u64 {
    id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn narrow(value: usize, what: &str) -> u32 {
    u32::try_from(value).unwrap_or_else(|_| panic!("admitted tool ids hold {value} {what}"))
}

struct AdmittedRun {
    text: Box<str>,
    ends: Box<[u32]>,
    index: Box<[(u64, u32)]>,
}

impl AdmittedRun {
    fn one(id: &str) -> Self {
        Self {
            text: id.into(),
            ends: Box::new([narrow(id.len(), "bytes")]),
            index: Box::new([(admitted_hash(id), 0)]),
        }
    }

    const fn len(&self) -> usize {
        self.ends.len()
    }

    fn id(&self, at: usize) -> &str {
        let start = at.checked_sub(1).map_or(0, |b| self.ends[b] as usize);
        &self.text[start..self.ends[at] as usize]
    }

    fn find(&self, id: &str, hash: u64) -> Option<usize> {
        let from = self.index.partition_point(|&(h, _)| h < hash);
        self.index[from..]
            .iter()
            .take_while(|&&(h, _)| h == hash)
            .map(|&(_, slot)| slot as usize)
            .find(|&slot| self.id(slot) == id)
    }

    fn joined(a: &Self, b: &Self) -> Self {
        let (off, shift) = (narrow(a.text.len(), "bytes"), narrow(a.len(), "ids"));
        let ends = a
            .ends
            .iter()
            .copied()
            .chain(
                b.ends
                    .iter()
                    .map(|e| e.checked_add(off).expect("id bytes fit u32")),
            )
            .collect();
        let mut index: Vec<_> = a
            .index
            .iter()
            .copied()
            .chain(b.index.iter().map(|&(h, s)| (h, s + shift)))
            .collect();
        index.sort_unstable();
        Self {
            text: [&*a.text, &*b.text].concat().into(),
            ends,
            index: index.into_boxed_slice(),
        }
    }
}

pub(super) struct AdmittedIds {
    runs: Vec<Arc<AdmittedRun>>,
    len: usize,
    #[cfg(not(nanocode_gates_only))]
    epoch: u64,
}

impl Default for AdmittedIds {
    fn default() -> Self {
        Self::new_with(Vec::new(), 0)
    }
}

impl Clone for AdmittedIds {
    fn clone(&self) -> Self {
        Self::new_with(self.runs.clone(), self.len)
    }
}

impl PartialEq for AdmittedIds {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.ids_from(0).all(|id| other.contains(id))
    }
}

impl AdmittedIds {
    fn new_with(runs: Vec<Arc<AdmittedRun>>, len: usize) -> Self {
        Self {
            runs,
            len,
            #[cfg(not(nanocode_gates_only))]
            epoch: ADMITTED_EPOCH.fetch_add(1, Relaxed),
        }
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.position(id).is_some()
    }

    pub(super) fn position(&self, id: &str) -> Option<usize> {
        let hash = admitted_hash(id);
        let mut first = 0;
        for run in &self.runs {
            if let Some(at) = run.find(id, hash) {
                return Some(first + at);
            }
            first += run.len();
        }
        None
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) const fn len(&self) -> usize {
        self.len
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) const fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn listed(&self, messages: &[HistoryMessage]) -> Self {
        let listed: HashSet<_> = messages.iter().flat_map(tool_use_ids).collect();
        let mut kept = Self::default();
        for id in self.ids_from(0).filter(|id| listed.contains(*id)) {
            kept.insert(id);
        }
        kept
    }

    fn ids_from(&self, from: usize) -> impl Iterator<Item = &str> {
        let mut first = 0;
        self.runs.iter().flat_map(move |run| {
            let start = first;
            first += run.len();
            (from.saturating_sub(start).min(run.len())..run.len()).map(|at| run.id(at))
        })
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn before(&self, end: usize) -> impl Iterator<Item = &str> {
        assert!(end <= self.len);
        self.ids_from(0).take(end)
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn since(&self, seen: usize) -> impl Iterator<Item = &str> {
        self.ids_from(seen)
    }

    pub(super) fn insert(&mut self, id: &str) {
        if self.contains(id) {
            return;
        }
        self.runs.push(Arc::new(AdmittedRun::one(id)));
        self.len += 1;
        while let [.., older, newer] = self.runs.as_slice()
            && older.len() == newer.len()
            && !mutated(Mutation::AdmittedRunsUnjoined)
        {
            let joined = AdmittedRun::joined(older, newer);
            self.runs.truncate(self.runs.len() - 2);
            self.runs.push(Arc::new(joined));
        }
    }
}

impl Extend<String> for AdmittedIds {
    fn extend<I: IntoIterator<Item = String>>(&mut self, ids: I) {
        for id in ids {
            self.insert(&id);
        }
    }
}

impl Extend<Arc<str>> for AdmittedIds {
    fn extend<I: IntoIterator<Item = Arc<str>>>(&mut self, ids: I) {
        for id in ids {
            self.insert(&id);
        }
    }
}

impl IntoIterator for AdmittedIds {
    type Item = Arc<str>;
    type IntoIter = std::vec::IntoIter<Arc<str>>;

    fn into_iter(self) -> Self::IntoIter {
        self.ids_from(0)
            .map(Arc::from)
            .collect::<Vec<_>>()
            .into_iter()
    }
}

impl Serialize for AdmittedIds {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.ids_from(0))
    }
}

impl<'de> Deserialize<'de> for AdmittedIds {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut ids = Self::default();
        ids.extend(Vec::<String>::deserialize(d)?);
        Ok(ids)
    }
}

pub(super) fn tool_use_ids(message: &HistoryMessage) -> Vec<String> {
    if message.role() != Role::Assistant || !message.mentions("tool_use") {
        return Vec::new();
    }
    if let Some(ids) = message.stored_tool_uses() {
        return ids.to_vec();
    }
    message
        .view()
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn media_placeholders(messages: &mut [HistoryMessage]) {
    let tag = |k: &str| match k {
        "image" => Some("[image]"),
        "document" => Some("[document]"),
        _ => None,
    };
    for msg in messages {
        let has = (msg.mentions("image") || msg.mentions("document"))
            && msg.any_block(|b| match b {
                ContentBlock::Image { .. } | ContentBlock::Document { .. } => true,
                ContentBlock::ToolResult {
                    content: ToolResultContent::Blocks(bs),
                    ..
                } => bs
                    .iter()
                    .any(|b| b["type"].as_str().and_then(tag).is_some()),
                _ => false,
            });
        if !has {
            continue;
        }
        for b in &mut msg.make_mut().content {
            match b {
                ContentBlock::Image { .. } => *b = ContentBlock::text("[image]"),
                ContentBlock::Document { .. } => *b = ContentBlock::text("[document]"),
                ContentBlock::ToolResult {
                    content: ToolResultContent::Blocks(bs),
                    ..
                } => {
                    for item in bs {
                        if let Some(text) = item["type"].as_str().and_then(tag) {
                            *item = serde_json::json!({"type": "text", "text": text});
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn is_thinking(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
    )
}

fn is_mid_turn_synthetic_user(message: &HistoryMessage) -> bool {
    let view = message.view();
    !view.content.is_empty()
        && view.content.iter().all(|b| match b {
            ContentBlock::Text { text, .. } => {
                (text.starts_with(super::DEVELOPER_NOTICE_OPEN)
                    && text.ends_with(super::DEVELOPER_NOTICE_CLOSE))
                    || [
                        super::REFUSAL_CONTINUATION,
                        super::OUTPUT_LIMIT_CONTINUATION,
                        super::THINKING_ONLY_OUTPUT_LIMIT_CONTINUATION,
                    ]
                    .contains(&text.as_str())
            }
            _ => false,
        })
}

pub(super) fn strip_closed_thinking(messages: &mut History) {
    let old = |m: &HistoryMessage| {
        m.role() == Role::User && m.any_block(|b| !matches!(b, ContentBlock::ToolResult { .. }))
    };
    let open = if mutated(Mutation::TurnThinkingStrippedByMidTurnUser) {
        messages.iter().rposition(old)
    } else {
        messages
            .iter()
            .rposition(|m| m.user_turn_start() && !is_mid_turn_synthetic_user(m))
            .or_else(|| messages.iter().rposition(HistoryMessage::user_turn_start))
            .or_else(|| messages.iter().rposition(old))
    };
    if let Some(open) = open {
        strip_thinking_before(messages, open);
    }
}

pub(super) fn strip_thinking(messages: &mut History) {
    strip_thinking_before(messages, messages.len());
}

fn holds_thinking(m: &HistoryMessage) -> bool {
    m.mentions("thinking") && m.any_block(is_thinking)
}

fn strip_thinking_before(messages: &mut History, end: usize) {
    if !messages[..end]
        .iter()
        .any(|m| holds_thinking(m) || (m.view().content.is_empty() && !m.is_effort_update()))
    {
        return;
    }
    let msgs = messages.vec_mut();
    let mut current = msgs.split_off(end);
    msgs.retain_mut(|m| {
        if holds_thinking(m) {
            m.make_mut().content.retain(|b| !is_thinking(b));
        }
        !m.view().content.is_empty() || m.is_effort_update()
    });
    msgs.append(&mut current);
}

struct IndexReader<'a>(&'a [u8]);

static NO_SPLICES: LazyLock<Arc<[Splice]>> = LazyLock::new(|| Arc::from([]));
static NO_TOOL_USES: LazyLock<Arc<[String]>> = LazyLock::new(|| Arc::from([]));

impl<'a> IndexReader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    fn flag(&mut self) -> Option<bool> {
        match self.array::<1>()? {
            [0] => Some(false),
            [1] => Some(true),
            _ => None,
        }
    }

    fn text(&mut self) -> Option<&'a str> {
        let len = usize::try_from(self.u32()?).ok()?;
        std::str::from_utf8(self.take(len)?).ok()
    }

    fn read_vec<T>(
        &mut self,
        width: usize,
        mut f: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<Vec<T>> {
        let n = self.u32()?;
        let mut out = Vec::with_capacity(usize::try_from(n).ok()?.min(self.0.len() / width));
        for _ in 0..n {
            out.push(f(self)?);
        }
        Some(out)
    }
}

fn put_u32(out: &mut Vec<u8>, value: usize) -> Option<()> {
    out.extend_from_slice(&u32::try_from(value).ok()?.to_le_bytes());
    Some(())
}

fn put_text(out: &mut Vec<u8>, text: &str) -> Option<()> {
    put_u32(out, text.len())?;
    out.extend_from_slice(text.as_bytes());
    Some(())
}

pub(crate) fn packed_index(json: &Arc<str>, message: &Message, scanned: Scan) -> Option<Vec<u8>> {
    if message.output_config.is_some() || scanned.resident {
        return None;
    }
    let role = match message.role {
        Role::User => 0,
        Role::Assistant => 1,
        Role::System => return None,
    };
    let entry = Entry::new(message, None, None);
    let record = EncodedPayload::from_json(Arc::clone(json));
    let stored = entry.indexed_for(&record, message, false, |_| scanned, |_| None)?;
    let layout = stored.layout.packed()?;
    let hot = entry.hot.load_full()?;
    let results = hot.results.get()?;
    let flags = entry.flags.load(Acquire);
    assert_eq!(flags & IMG_MASK, IMG_ZERO);
    assert_ne!(flags & COMPANIONS_KNOWN, 0);
    assert_eq!(stored.splices.is_empty(), results.is_empty());
    let derived = record.keyed_by_whole_hash();
    let mut index = vec![role, u8::from(!derived)];
    if !derived {
        put_text(&mut index, &stored.key())?;
    }
    index.extend_from_slice(&layout);
    index.extend_from_slice(&stored.words.to_le_bytes());
    index.extend_from_slice(&[
        u8::from(stored.turn_start),
        u8::from(stored.compacted),
        u8::from(flags & COMPANIONS != 0),
        u8::from(stored.is_paged),
    ]);
    put_u32(&mut index, stored.splices.len())?;
    for sp in stored.splices.iter() {
        assert_eq!(sp.with, CLEARED_JSON);
        index.extend_from_slice(&sp.start.to_le_bytes());
        index.extend_from_slice(&sp.end.to_le_bytes());
    }
    put_u32(&mut index, results.len())?;
    for &(block, tokens) in results.iter() {
        put_u32(&mut index, block)?;
        index.extend_from_slice(&tokens.to_le_bytes());
    }
    put_u32(&mut index, stored.tool_uses.len())?;
    for id in stored.tool_uses.iter() {
        put_text(&mut index, id)?;
    }
    Some(index)
}
